//! Incremental ingestion of the wired Afterfact sources into the derived store.

use crate::event::{Event, Source, redacted_tool_summary};
use crate::gaps::{self, GapCode, GapNote};
use crate::recap::RecapRoots;
use crate::sources::{
    DiscoveryResult, agy, beads, claude_code, codex, harness_deck, pi, undertake,
};
use crate::store::Store;
use rusqlite::{Connection, OptionalExtension, params};
use serde::de::DeserializeOwned;
use std::fs;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

/// Error returned when incremental ingestion cannot read or update the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestError {
    message: String,
}

impl IngestError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for IngestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for IngestError {}

/// Summary of one incremental ingestion pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IngestReport {
    /// Number of discovered source files considered by this pass.
    pub files_scanned: usize,
    /// Number of event rows written by this pass.
    pub events_written: usize,
    /// Number of coverage-gap rows written by this pass.
    pub gaps_written: usize,
    /// Number of files whose complete derived rows were replayed.
    pub files_replayed: usize,
    /// Number of files whose suffix was appended from the stored cursor.
    pub files_appended: usize,
}

/// Ingest every wired source into an open derived store.
pub fn run(roots: &RecapRoots, store: &mut Store) -> Result<IngestReport, IngestError> {
    let observed_at = observed_at();
    clear_unscoped_gaps(store)?;
    let mut report = IngestReport::default();
    ingest_source(
        store,
        roots.claude_code.as_path(),
        Source::ClaudeCode,
        claude_code::discover_transcript_files_with_gaps,
        parse_claude_code,
        &observed_at,
        &mut report,
    )?;
    ingest_source(
        store,
        roots.codex.as_path(),
        Source::Codex,
        codex::discover_rollout_files_with_gaps,
        parse_codex,
        &observed_at,
        &mut report,
    )?;
    ingest_source(
        store,
        roots.pi_sessions.as_path(),
        Source::PiSession,
        pi::discover_session_files_with_gaps,
        parse_pi_session,
        &observed_at,
        &mut report,
    )?;
    ingest_source(
        store,
        roots.pi_observability.as_path(),
        Source::PiObservability,
        pi::discover_observability_files_with_gaps,
        parse_pi_observability,
        &observed_at,
        &mut report,
    )?;
    ingest_source(
        store,
        roots.agy.as_path(),
        Source::Agy,
        agy::discover_log_files_with_gaps,
        parse_agy,
        &observed_at,
        &mut report,
    )?;
    ingest_source(
        store,
        roots.harness_deck.as_path(),
        Source::HarnessDeck,
        harness_deck::discover_report_files_with_gaps,
        parse_harness_deck,
        &observed_at,
        &mut report,
    )?;
    ingest_source(
        store,
        roots.beads.as_path(),
        Source::Beads,
        beads::discover_interactions_files_with_gaps,
        parse_beads,
        &observed_at,
        &mut report,
    )?;
    ingest_undertake(store, roots.undertake.as_path(), &mut report)?;
    Ok(report)
}

fn ingest_undertake(
    store: &mut Store,
    root: &Path,
    report: &mut IngestReport,
) -> Result<(), IngestError> {
    if !root.is_dir() {
        return Ok(());
    }
    let run_dirs = undertake::discover_run_dirs(root)
        .map_err(|error| IngestError::new(format!("discover Undertake runs: {error}")))?;
    for run_dir in run_dirs {
        report.files_scanned += 1;
        let run_report = undertake::ingest_run(&run_dir, store)
            .map_err(|error| IngestError::new(format!("ingest Undertake run: {error}")))?;
        report.gaps_written += run_report.gaps_written;
    }
    Ok(())
}

/// Alias for [`run`] for callers that use the operation name rather than the
/// recap-oriented runner name.
pub fn ingest(roots: &RecapRoots, store: &mut Store) -> Result<IngestReport, IngestError> {
    run(roots, store)
}

#[derive(Debug, Clone)]
struct ParsedSource {
    events: Vec<Event>,
    gaps: Vec<(String, u64, String)>,
    checkpoint: String,
}

#[derive(Debug, Clone)]
struct ExistingFile {
    id: i64,
    fingerprint: String,
    size_bytes: u64,
    cursor: u64,
    parser_checkpoint: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Unchanged,
    Append { cursor: u64, line: u64 },
    Replay,
}

fn ingest_source(
    store: &mut Store,
    root: &Path,
    source: Source,
    discover: fn(&Path) -> io::Result<DiscoveryResult>,
    parse: fn(&str, &str, u64, &str) -> ParsedSource,
    observed_at: &str,
    report: &mut IngestReport,
) -> Result<(), IngestError> {
    if !root.is_dir() {
        insert_gap(
            store,
            None,
            &gaps::missing_source_root(Some(source), root),
            observed_at,
        )?;
        return Ok(());
    }
    let discovery = match discover(root) {
        Ok(discovery) => discovery,
        Err(err) => {
            insert_gap(
                store,
                None,
                &gaps::parse_failure(
                    source,
                    &root.display().to_string(),
                    0,
                    &format!("source root unreadable: {err}"),
                ),
                observed_at,
            )?;
            return Ok(());
        }
    };
    for discovery_gap in discovery.gaps {
        insert_gap(
            store,
            None,
            &gaps::parse_failure(
                source,
                &discovery_gap.path.display().to_string(),
                0,
                &discovery_gap.reason,
            ),
            observed_at,
        )?;
    }
    for path in discovery.files {
        report.files_scanned += 1;
        ingest_file(store, source, &path, parse, observed_at, report)?;
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn ingest_file(
    store: &mut Store,
    source: Source,
    path: &Path,
    parse: fn(&str, &str, u64, &str) -> ParsedSource,
    observed_at: &str,
    report: &mut IngestReport,
) -> Result<(), IngestError> {
    let display_path = path.display().to_string();
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            persist_unreadable(store, source, &display_path, &err, observed_at)?;
            return Ok(());
        }
    };
    let fingerprint = hash_bytes(&bytes);
    let mtime = fs::metadata(path)
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(unix_millis);
    let existing = existing_file(store.connection_mut(), &display_path)?;
    let mut change = existing.as_ref().map_or(Change::Replay, |file| {
        change_for(file, &bytes, &fingerprint)
    });
    if is_stateful_source(source)
        && matches!(change, Change::Append { .. })
        && existing.as_ref().is_some_and(|file| {
            file.parser_checkpoint.is_empty()
                || !checkpoint_decodes(source, &file.parser_checkpoint)
        })
    {
        change = Change::Replay;
    }
    if source == Source::HarnessDeck && matches!(change, Change::Append { .. }) {
        change = Change::Replay;
    }
    if change == Change::Unchanged {
        update_source_metadata(
            store.connection_mut(),
            existing.as_ref().expect("unchanged source").id,
            &fingerprint,
            bytes.len() as u64,
            mtime,
            existing.as_ref().expect("unchanged source").cursor,
            observed_at,
            "indexed",
        )?;
        return Ok(());
    }

    let (parse_bytes, replay_line, checkpoint) = match change {
        Change::Append { cursor, line } => {
            let cursor = usize::try_from(cursor).map_err(|_| {
                IngestError::new(format!("stored cursor is too large for {display_path}"))
            })?;
            (
                &bytes[cursor..],
                line,
                existing
                    .as_ref()
                    .expect("appended source")
                    .parser_checkpoint
                    .as_str(),
            )
        }
        Change::Replay => (bytes.as_slice(), 1, ""),
        Change::Unchanged => unreachable!(),
    };
    let contents = String::from_utf8_lossy(parse_bytes);
    let mut parsed = parse(&display_path, &contents, replay_line, checkpoint);
    if !matches!(
        source,
        Source::ClaudeCode
            | Source::Codex
            | Source::PiSession
            | Source::PiObservability
            | Source::Agy
    ) && replay_line > 1
    {
        shift_raw_lines(&mut parsed, replay_line.saturating_sub(1));
    }
    for line in invalid_utf8_lines(parse_bytes, replay_line) {
        parsed
            .gaps
            .retain(|(gap_path, gap_line, _)| gap_path != &display_path || *gap_line != line);
        parsed.gaps.push((
            display_path.clone(),
            line,
            "invalid UTF-8 in source record".to_string(),
        ));
        parsed
            .events
            .retain(|event| event.raw_ref.path != display_path || event.raw_ref.line != line);
    }
    let cursor = complete_record_cursor(&bytes);
    if cursor < bytes.len() as u64 {
        let (checkpoint_bytes, checkpoint_line, checkpoint_state) = match change {
            Change::Append {
                cursor: previous, ..
            } => {
                let previous = usize::try_from(previous).map_err(|_| {
                    IngestError::new(format!("stored cursor is too large for {display_path}"))
                })?;
                let cursor = usize::try_from(cursor).map_err(|_| {
                    IngestError::new(format!("record cursor is too large for {display_path}"))
                })?;
                (&bytes[previous..cursor], replay_line, checkpoint)
            }
            Change::Replay => (
                &bytes[..usize::try_from(cursor).map_err(|_| {
                    IngestError::new(format!("record cursor is too large for {display_path}"))
                })?],
                1,
                "",
            ),
            Change::Unchanged => unreachable!(),
        };
        let checkpoint_contents = String::from_utf8_lossy(checkpoint_bytes);
        parsed.checkpoint = parse(
            &display_path,
            &checkpoint_contents,
            checkpoint_line,
            checkpoint_state,
        )
        .checkpoint;
    }
    let (events_written, gaps_written) = persist_file(
        store.connection_mut(),
        source,
        &display_path,
        existing,
        &fingerprint,
        bytes.len() as u64,
        cursor,
        mtime,
        change,
        replay_line,
        &parsed,
        observed_at,
    )?;
    report.events_written += events_written;
    report.gaps_written += gaps_written;
    match change {
        Change::Append { .. } => report.files_appended += 1,
        Change::Replay => report.files_replayed += 1,
        Change::Unchanged => {}
    }
    Ok(())
}

fn change_for(existing: &ExistingFile, bytes: &[u8], fingerprint: &str) -> Change {
    let size = bytes.len() as u64;
    if size == existing.size_bytes && existing.fingerprint == fingerprint {
        return Change::Unchanged;
    }
    if size >= existing.size_bytes
        && existing.cursor <= size
        && usize::try_from(existing.size_bytes)
            .ok()
            .and_then(|end| bytes.get(..end))
            .is_some_and(|prefix| hash_bytes(prefix) == existing.fingerprint)
    {
        return Change::Append {
            cursor: existing.cursor,
            line: line_at_offset(bytes, existing.cursor),
        };
    }
    Change::Replay
}

fn line_at_offset(bytes: &[u8], offset: u64) -> u64 {
    let end = usize::try_from(offset)
        .unwrap_or(bytes.len())
        .min(bytes.len());
    let before = &bytes[..end];
    let line = before
        .iter()
        .fold(1u64, |count, byte| count + u64::from(*byte == b'\n'));
    if before.last() == Some(&b'\n') {
        line
    } else {
        line.saturating_sub(1).max(1)
    }
}

fn complete_record_cursor(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .and_then(|position| u64::try_from(position.saturating_add(1)).ok())
        .unwrap_or_default()
}

fn invalid_utf8_lines(bytes: &[u8], first_line: u64) -> Vec<u64> {
    let mut lines = Vec::new();
    let mut line = first_line;
    for record in bytes.split_inclusive(|byte| *byte == b'\n') {
        let body = record.strip_suffix(b"\n").unwrap_or(record);
        if std::str::from_utf8(body).is_err() {
            lines.push(line);
        }
        line = line.saturating_add(1);
    }
    lines
}

fn existing_file(conn: &Connection, path: &str) -> Result<Option<ExistingFile>, IngestError> {
    conn.query_row(
        "SELECT id, fingerprint, size_bytes, cursor, parser_checkpoint FROM source_files WHERE path = ?1",
        [path],
        |row| {
            Ok(ExistingFile {
                id: row.get(0)?,
                fingerprint: row.get(1)?,
                size_bytes: u64::try_from(row.get::<_, i64>(2)?.max(0)).unwrap_or_default(),
                cursor: u64::try_from(row.get::<_, i64>(3)?.max(0)).unwrap_or_default(),
                parser_checkpoint: row.get(4)?,
            })
        },
    )
    .optional()
    .map_err(|err| IngestError::new(format!("read source state {path}: {err}")))
}

#[allow(clippy::too_many_arguments)]
fn persist_file(
    conn: &mut Connection,
    source: Source,
    path: &str,
    existing: Option<ExistingFile>,
    fingerprint: &str,
    size_bytes: u64,
    cursor: u64,
    mtime: Option<i64>,
    change: Change,
    replay_line: u64,
    parsed: &ParsedSource,
    observed_at: &str,
) -> Result<(usize, usize), IngestError> {
    let transaction = conn
        .transaction()
        .map_err(|err| IngestError::new(format!("begin ingest transaction for {path}: {err}")))?;
    let source_id = if let Some(existing) = existing {
        existing.id
    } else {
        transaction.execute(
            "INSERT INTO source_files (source, path, fingerprint, size_bytes, mtime_unix_ms, cursor, parser_checkpoint, status, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, 0, '', 'pending', ?6)",
            params![source_label(source), path, fingerprint, checked_i64(size_bytes), mtime, observed_at],
        ).map_err(|err| IngestError::new(format!("insert source state {path}: {err}")))?;
        transaction.last_insert_rowid()
    };
    match change {
        Change::Replay => {
            transaction
                .execute("DELETE FROM events WHERE source_file_id = ?1", [source_id])
                .map_err(|err| IngestError::new(format!("replay events for {path}: {err}")))?;
            transaction
                .execute(
                    "DELETE FROM coverage_gaps WHERE source_file_id = ?1",
                    [source_id],
                )
                .map_err(|err| IngestError::new(format!("replay gaps for {path}: {err}")))?;
        }
        Change::Append { .. } => {
            transaction
                .execute(
                    "DELETE FROM events WHERE source_file_id = ?1 AND raw_line >= ?2",
                    params![source_id, checked_line(replay_line)],
                )
                .map_err(|err| {
                    IngestError::new(format!("replace appended events for {path}: {err}"))
                })?;
            transaction
                .execute(
                    "DELETE FROM coverage_gaps WHERE source_file_id = ?1 AND raw_line >= ?2",
                    params![source_id, checked_line(replay_line)],
                )
                .map_err(|err| {
                    IngestError::new(format!("replace appended gaps for {path}: {err}"))
                })?;
        }
        Change::Unchanged => unreachable!(),
    }
    let mut events_written = 0;
    for event in &parsed.events {
        events_written += usize::from(insert_event(&transaction, source_id, event, fingerprint)?);
    }
    let mut gaps_written = 0;
    for (gap_path, line, reason) in &parsed.gaps {
        let note = gaps::from_record_gap(source, gap_path, *line, reason);
        gaps_written += usize::from(insert_gap_in_transaction(
            &transaction,
            Some(source_id),
            &note,
            observed_at,
        )?);
    }
    transaction.execute(
        "UPDATE source_files SET source = ?1, fingerprint = ?2, size_bytes = ?3, mtime_unix_ms = ?4, cursor = ?5, parser_checkpoint = ?6, status = 'indexed', updated_at = ?7 WHERE id = ?8",
        params![source_label(source), fingerprint, checked_i64(size_bytes), mtime, checked_i64(cursor), parsed.checkpoint, observed_at, source_id],
    ).map_err(|err| IngestError::new(format!("update source state {path}: {err}")))?;
    transaction
        .commit()
        .map_err(|err| IngestError::new(format!("commit ingest transaction for {path}: {err}")))?;
    Ok((events_written, gaps_written))
}

fn persist_unreadable(
    store: &mut Store,
    source: Source,
    path: &str,
    error: &io::Error,
    observed_at: &str,
) -> Result<(), IngestError> {
    let existing = existing_file(store.connection_mut(), path)?;
    let transaction = store.connection_mut().transaction().map_err(|err| {
        IngestError::new(format!("begin unreadable-file transaction {path}: {err}"))
    })?;
    let source_id = if let Some(file) = existing {
        file.id
    } else {
        transaction.execute(
            "INSERT INTO source_files (source, path, fingerprint, size_bytes, mtime_unix_ms, cursor, status, updated_at) VALUES (?1, ?2, 'unreadable', 0, NULL, 0, 'unreadable', ?3)",
            params![source_label(source), path, observed_at],
        ).map_err(|err| IngestError::new(format!("insert unreadable source {path}: {err}")))?;
        transaction.last_insert_rowid()
    };
    transaction
        .execute("DELETE FROM events WHERE source_file_id = ?1", [source_id])
        .map_err(|err| IngestError::new(format!("clear unreadable events {path}: {err}")))?;
    transaction
        .execute(
            "DELETE FROM coverage_gaps WHERE source_file_id = ?1",
            [source_id],
        )
        .map_err(|err| IngestError::new(format!("clear unreadable gaps {path}: {err}")))?;
    let note = gaps::parse_failure(source, path, 0, &format!("unreadable file: {error}"));
    insert_gap_in_transaction(&transaction, Some(source_id), &note, observed_at)?;
    transaction.execute(
        "UPDATE source_files SET source = ?1, fingerprint = 'unreadable', size_bytes = 0, mtime_unix_ms = NULL, cursor = 0, status = 'unreadable', updated_at = ?2 WHERE id = ?3",
        params![source_label(source), observed_at, source_id],
    ).map_err(|err| IngestError::new(format!("update unreadable source {path}: {err}")))?;
    transaction.commit().map_err(|err| {
        IngestError::new(format!("commit unreadable-file transaction {path}: {err}"))
    })
}

#[allow(clippy::too_many_arguments)]
fn update_source_metadata(
    conn: &Connection,
    id: i64,
    fingerprint: &str,
    size_bytes: u64,
    mtime: Option<i64>,
    cursor: u64,
    observed_at: &str,
    status: &str,
) -> Result<(), IngestError> {
    conn.execute(
        "UPDATE source_files SET fingerprint = ?1, size_bytes = ?2, mtime_unix_ms = ?3, cursor = ?4, status = ?5, updated_at = ?6 WHERE id = ?7",
        params![fingerprint, checked_i64(size_bytes), mtime, checked_i64(cursor), status, observed_at, id],
    ).map_err(|err| IngestError::new(format!("update unchanged source {id}: {err}")))?;
    Ok(())
}

fn insert_event(
    transaction: &rusqlite::Transaction<'_>,
    source_id: i64,
    event: &Event,
    source_hash: &str,
) -> Result<bool, IngestError> {
    let id = event_id(event);
    let redacted_summary = redacted_tool_summary(event.kind, &event.tool.input_summary);
    let kind = serde_json::to_string(&event.kind)
        .map_err(|err| IngestError::new(format!("serialize event kind: {err}")))?;
    let changed = transaction.execute(
        "INSERT OR IGNORE INTO events (id, source_file_id, ts, source, kind, session_id, parent_ref, agent_model, agent_provider, agent_harness, agent_tier, repo_cwd, git_branch, git_commit, tool_name, tool_summary_redacted, input_tokens, output_tokens, cost_usd, raw_path, raw_line, source_hash) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
        params![
            id,
            source_id,
            event.ts,
            source_label(event.source),
            kind.trim_matches('"'),
            event.session_id,
            event.parent_ref,
            event.agent.model,
            event.agent.provider,
            event.agent.harness,
            event.agent.tier,
            event.repo.cwd,
            event.repo.git_branch,
            event.repo.git_commit,
            event.tool.name,
            redacted_summary,
            checked_i64(event.usage.input_tokens),
            checked_i64(event.usage.output_tokens),
            event.usage.cost_usd,
            event.raw_ref.path,
            checked_line(event.raw_ref.line),
            source_hash,
        ],
    ).map_err(|err| IngestError::new(format!("insert event {id}: {err}")))?;
    Ok(changed > 0)
}

fn insert_gap(
    store: &mut Store,
    source_id: Option<i64>,
    note: &GapNote,
    observed_at: &str,
) -> Result<(), IngestError> {
    let transaction = store
        .connection_mut()
        .transaction()
        .map_err(|err| IngestError::new(format!("begin gap transaction: {err}")))?;
    insert_gap_in_transaction(&transaction, source_id, note, observed_at)?;
    transaction
        .commit()
        .map_err(|err| IngestError::new(format!("commit gap transaction: {err}")))
}

fn insert_gap_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    source_id: Option<i64>,
    note: &GapNote,
    observed_at: &str,
) -> Result<bool, IngestError> {
    let raw_path = note.raw_ref.as_ref().map(|raw| raw.path.as_str());
    let raw_line = note.raw_ref.as_ref().map(|raw| checked_line(raw.line));
    let id = gap_id(note);
    let changed = transaction.execute(
        "INSERT OR IGNORE INTO coverage_gaps (id, source_file_id, code, level, detail, raw_path, raw_line, observed_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![id, source_id, gap_code(note.code), gap_level(note), note.detail, raw_path, raw_line, observed_at],
    ).map_err(|err| IngestError::new(format!("insert coverage gap {id}: {err}")))?;
    Ok(changed > 0)
}

fn clear_unscoped_gaps(store: &mut Store) -> Result<(), IngestError> {
    store
        .connection_mut()
        .execute("DELETE FROM coverage_gaps WHERE source_file_id IS NULL", [])
        .map_err(|err| IngestError::new(format!("clear discovery gaps: {err}")))?;
    Ok(())
}

fn shift_raw_lines(parsed: &mut ParsedSource, offset: u64) {
    for event in &mut parsed.events {
        event.raw_ref.line = event.raw_ref.line.saturating_add(offset);
    }
    for (_, line, _) in &mut parsed.gaps {
        *line = line.saturating_add(offset);
    }
}

fn is_stateful_source(source: Source) -> bool {
    matches!(
        source,
        Source::ClaudeCode
            | Source::Codex
            | Source::PiSession
            | Source::PiObservability
            | Source::Agy
    )
}

fn checkpoint_decodes(source: Source, checkpoint: &str) -> bool {
    match source {
        Source::ClaudeCode => {
            decode_checkpoint::<claude_code::ClaudeCodeCheckpoint>(checkpoint).is_some()
        }
        Source::Codex => decode_checkpoint::<codex::CodexCheckpoint>(checkpoint).is_some(),
        Source::PiSession => decode_checkpoint::<pi::PiSessionCheckpoint>(checkpoint).is_some(),
        Source::PiObservability => {
            decode_checkpoint::<pi::PiObservabilityCheckpoint>(checkpoint).is_some()
        }
        Source::Agy => decode_checkpoint::<agy::AgyCheckpoint>(checkpoint).is_some(),
        Source::Guardian | Source::HarnessDeck | Source::Beads => false,
    }
}

fn decode_checkpoint<T>(checkpoint: &str) -> Option<T>
where
    T: DeserializeOwned + Default,
{
    if checkpoint.is_empty() {
        Some(T::default())
    } else {
        serde_json::from_str(checkpoint).ok()
    }
}

fn parse_claude_code(
    path: &str,
    contents: &str,
    first_line: u64,
    checkpoint: &str,
) -> ParsedSource {
    let checkpoint = decode_checkpoint(checkpoint).expect("validated Claude Code checkpoint");
    let (parsed, checkpoint) =
        claude_code::parse_incremental(path, contents, first_line, checkpoint);
    ParsedSource {
        events: parsed.events,
        gaps: parsed
            .gaps
            .into_iter()
            .map(|gap| (gap.path, gap.line, gap.reason))
            .collect(),
        checkpoint: serde_json::to_string(&checkpoint).expect("serialize Claude Code checkpoint"),
    }
}

fn parse_codex(path: &str, contents: &str, first_line: u64, checkpoint: &str) -> ParsedSource {
    let checkpoint = decode_checkpoint(checkpoint).expect("validated Codex checkpoint");
    let (parsed, checkpoint) = codex::parse_incremental(path, contents, first_line, checkpoint);
    ParsedSource {
        events: parsed.events,
        gaps: parsed
            .gaps
            .into_iter()
            .map(|gap| (gap.path, gap.line, gap.reason))
            .collect(),
        checkpoint: serde_json::to_string(&checkpoint).expect("serialize Codex checkpoint"),
    }
}

fn parse_pi_session(path: &str, contents: &str, first_line: u64, checkpoint: &str) -> ParsedSource {
    let checkpoint = decode_checkpoint(checkpoint).expect("validated pi session checkpoint");
    let (parsed, checkpoint) =
        pi::parse_session_incremental(path, contents, first_line, checkpoint);
    ParsedSource {
        events: parsed.events,
        gaps: parsed
            .gaps
            .into_iter()
            .map(|gap| (gap.path, gap.line, gap.reason))
            .collect(),
        checkpoint: serde_json::to_string(&checkpoint).expect("serialize pi session checkpoint"),
    }
}

fn parse_pi_observability(
    path: &str,
    contents: &str,
    first_line: u64,
    checkpoint: &str,
) -> ParsedSource {
    let checkpoint = decode_checkpoint(checkpoint).expect("validated pi observability checkpoint");
    let (parsed, checkpoint) =
        pi::parse_observability_incremental(path, contents, first_line, checkpoint);
    ParsedSource {
        events: parsed
            .events
            .into_iter()
            .filter(|event| event.raw_ref.path == path)
            .collect(),
        gaps: parsed
            .gaps
            .into_iter()
            .filter(|gap| gap.path == path)
            .map(|gap| (gap.path, gap.line, gap.reason))
            .collect(),
        checkpoint: serde_json::to_string(&checkpoint)
            .expect("serialize pi observability checkpoint"),
    }
}

fn parse_agy(path: &str, contents: &str, first_line: u64, checkpoint: &str) -> ParsedSource {
    let checkpoint = decode_checkpoint(checkpoint).expect("validated agy checkpoint");
    let (parsed, checkpoint) = agy::parse_incremental(path, contents, first_line, checkpoint);
    ParsedSource {
        events: parsed.events,
        gaps: parsed
            .gaps
            .into_iter()
            .map(|gap| (gap.path, gap.line, gap.reason))
            .collect(),
        checkpoint: serde_json::to_string(&checkpoint).expect("serialize agy checkpoint"),
    }
}

fn parse_harness_deck(
    path: &str,
    contents: &str,
    _first_line: u64,
    _checkpoint: &str,
) -> ParsedSource {
    let parsed = harness_deck::parse_str(path, contents);
    ParsedSource {
        events: parsed.events,
        gaps: parsed
            .gaps
            .into_iter()
            .map(|gap| (gap.path, gap.line, gap.reason))
            .collect(),
        checkpoint: String::new(),
    }
}

fn parse_beads(path: &str, contents: &str, _first_line: u64, _checkpoint: &str) -> ParsedSource {
    let parsed = beads::parse_str(path, contents);
    ParsedSource {
        events: parsed.events,
        gaps: parsed
            .gaps
            .into_iter()
            .map(|gap| (gap.path, gap.line, gap.reason))
            .collect(),
        checkpoint: String::new(),
    }
}

fn event_id(event: &Event) -> String {
    let serialized = serde_json::to_string(event).unwrap_or_default();
    format!("event-{}", hash_bytes(serialized.as_bytes()))
}

fn gap_id(note: &GapNote) -> String {
    let raw = note
        .raw_ref
        .as_ref()
        .map_or_else(String::new, |raw| format!("{}:{}", raw.path, raw.line));
    format!(
        "gap-{}",
        hash_bytes(format!("{}|{}|{}", gap_code(note.code), raw, note.detail).as_bytes())
    )
}

fn hash_bytes(bytes: &[u8]) -> String {
    let mut hash = FNV_OFFSET;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    format!("{hash:016x}")
}

fn unix_millis(time: SystemTime) -> Option<i64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
}

fn observed_at() -> String {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or_else(
        |_| "0".to_string(),
        |duration| duration.as_secs().to_string(),
    )
}

fn checked_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn checked_line(value: u64) -> i64 {
    i64::try_from(value.max(1)).unwrap_or(i64::MAX)
}

fn source_label(source: Source) -> &'static str {
    gaps::source_label(source)
}

fn gap_code(code: GapCode) -> &'static str {
    match code {
        GapCode::Ralph => "ralph",
        GapCode::Orchestra => "orchestra",
        GapCode::PiNoGit => "pi-no-git",
        GapCode::CodexSqlite => "codex-sqlite",
        GapCode::UnboundedRetention => "unbounded-retention",
        GapCode::AgyGlogOnly => "agy-glog-only",
        GapCode::MissingSourceRoot => "missing-source-root",
        GapCode::ParseFailure => "parse",
        GapCode::UnresolvedJoin => "unresolved-join",
        GapCode::UnreadableCommitFile => "unreadable-commit-file",
    }
}

fn gap_level(note: &GapNote) -> &'static str {
    match note.level {
        gaps::GapLevel::Info => "info",
        gaps::GapLevel::Warn => "warn",
        gaps::GapLevel::Err => "err",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recap::RecapRoots;
    use crate::store::Store;
    use rusqlite::Connection;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    fn fixture_roots() -> RecapRoots {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        RecapRoots {
            claude_code: root.join("claude-code"),
            codex: root.join("codex"),
            pi_sessions: root.join("pi-session"),
            pi_observability: root.join("pi-observability"),
            agy: root.join("agy"),
            harness_deck: root.join("harness-deck"),
            beads: root.join("beads"),
            undertake: root.join("undertake"),
        }
    }

    fn temp_store(label: &str) -> (PathBuf, Store) {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "afterfact-ingest-{label}-{}-{sequence}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("create temporary root");
        let store = Store::open(root.join("afterfact.sqlite3")).expect("open temporary store");
        (root, store)
    }

    fn counts(store: &Store) -> (i64, i64, i64) {
        let conn = Connection::open(store.path()).expect("open count connection");
        (
            conn.query_row("SELECT COUNT(*) FROM source_files", [], |row| row.get(0))
                .expect("source count"),
            conn.query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
                .expect("event count"),
            conn.query_row("SELECT COUNT(*) FROM coverage_gaps", [], |row| row.get(0))
                .expect("gap count"),
        )
    }

    #[test]
    fn identical_ingests_are_idempotent_and_cover_all_wired_sources() {
        let (root, mut store) = temp_store("fixtures");
        let first = run(&fixture_roots(), &mut store).expect("first ingest");
        let first_counts = counts(&store);
        let second = run(&fixture_roots(), &mut store).expect("second ingest");
        let second_counts = counts(&store);

        assert!(first.files_scanned >= 7);
        assert!(first.events_written > 0);
        assert_eq!(first_counts, second_counts);
        assert_eq!(second.events_written, 0);
        assert_eq!(second.files_appended, 0);
        assert_eq!(second.files_replayed, 0);
        assert_eq!(first_counts.0, 17);
        let conn = Connection::open(store.path()).expect("open Undertake fixture store");
        let runs: i64 = conn
            .query_row("SELECT COUNT(*) FROM runs", [], |row| row.get(0))
            .expect("Undertake runs");
        let attempts: i64 = conn
            .query_row("SELECT COUNT(*) FROM attempts", [], |row| row.get(0))
            .expect("Undertake attempts");
        let artifacts: i64 = conn
            .query_row("SELECT COUNT(*) FROM artifacts", [], |row| row.get(0))
            .expect("Undertake artifacts");
        let undertake_gaps: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM coverage_gaps WHERE code = 'undertake-schema'",
                [],
                |row| row.get(0),
            )
            .expect("Undertake coverage gaps");
        assert_eq!((runs, attempts, artifacts), (4, 5, 6));
        assert!(
            undertake_gaps >= 1,
            "schema-invalid fixture must leave a gap"
        );
        std::fs::remove_dir_all(root).expect("remove temporary root");
    }

    #[test]
    fn append_adds_only_new_events_and_replacement_replays_one_source() {
        let (root, mut store) = temp_store("append-replay");
        let source_root = root.join("beads");
        let interactions = source_root.join("repo/.beads/interactions.jsonl");
        std::fs::create_dir_all(interactions.parent().expect("interactions parent"))
            .expect("create source");
        let first = b"{\"kind\":\"field_change\",\"created_at\":\"2026-07-01T00:00:00Z\",\"actor\":\"a\",\"issue_id\":\"one\",\"extra\":{\"field\":\"status\",\"new_value\":\"open\"}}\n";
        std::fs::write(&interactions, first).expect("write first record");
        let missing = root.join("missing");
        let roots = RecapRoots {
            claude_code: missing.clone(),
            codex: missing.clone(),
            pi_sessions: missing.clone(),
            pi_observability: missing.clone(),
            agy: missing.clone(),
            harness_deck: missing,
            beads: source_root.clone(),
            undertake: root.join("missing-undertake"),
        };
        run(&roots, &mut store).expect("initial ingest");
        let initial = counts(&store).1;
        let second = b"{\"kind\":\"field_change\",\"created_at\":\"2026-07-01T00:00:01Z\",\"actor\":\"b\",\"issue_id\":\"two\",\"extra\":{\"field\":\"status\",\"new_value\":\"closed\"}}\n";
        std::fs::OpenOptions::new()
            .append(true)
            .open(&interactions)
            .expect("open source")
            .write_all(second)
            .expect("append record");
        let report = run(&roots, &mut store).expect("append ingest");
        assert_eq!(counts(&store).1, initial + 1);
        assert_eq!(report.files_appended, 1);

        std::fs::write(&interactions, second).expect("replace source");
        let report = run(&roots, &mut store).expect("replacement ingest");
        assert_eq!(counts(&store).1, initial);
        assert_eq!(report.files_replayed, 1);

        let same_size_replacement = b"{\"kind\":\"field_change\",\"created_at\":\"2026-07-01T00:00:02Z\",\"actor\":\"c\",\"issue_id\":\"two\",\"extra\":{\"field\":\"status\",\"new_value\":\"closed\"}}\n";
        assert_eq!(same_size_replacement.len(), second.len());
        std::fs::write(&interactions, same_size_replacement).expect("replace same-size source");
        let report = run(&roots, &mut store).expect("same-size replacement ingest");
        assert_eq!(report.files_replayed, 1);
        let conn = Connection::open(store.path()).expect("open store");
        let actor: String = conn
            .query_row("SELECT agent_model FROM events", [], |row| row.get(0))
            .expect("replacement event");
        assert_eq!(actor, "c");
        std::fs::remove_dir_all(root).expect("remove temporary root");
    }

    #[test]
    fn persisted_summaries_clear_generic_secrets_but_keep_commit_evidence() {
        let (root, mut store) = temp_store("redaction");
        let source_root = root.join("beads");
        let interactions = source_root.join("repo/.beads/interactions.jsonl");
        std::fs::create_dir_all(interactions.parent().expect("interactions parent"))
            .expect("create source");
        std::fs::write(
            &interactions,
            b"{\"kind\":\"field_change\",\"created_at\":\"2026-07-01T00:00:00Z\",\"actor\":\"a\",\"issue_id\":\"one\",\"extra\":{\"field\":\"status\",\"new_value\":\"open\",\"reason\":\"OPENAI_API_KEY=fixture-secret\"}}\n",
        )
        .expect("write secret-bearing record");
        let fixture_roots = fixture_roots();
        let roots = RecapRoots {
            claude_code: fixture_roots.claude_code,
            codex: fixture_roots.codex,
            pi_sessions: fixture_roots.pi_sessions,
            pi_observability: fixture_roots.pi_observability,
            agy: fixture_roots.agy,
            harness_deck: fixture_roots.harness_deck,
            beads: source_root,
            undertake: root.join("missing-undertake"),
        };

        run(&roots, &mut store).expect("ingest fixtures");

        let conn = Connection::open(store.path()).expect("open store");
        let leaked_generic: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind != 'commit_evidence' AND tool_summary_redacted LIKE '%fixture-secret%'",
                [],
                |row| row.get(0),
            )
            .expect("count leaked generic summary");
        let retained_commits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind = 'commit_evidence' AND tool_summary_redacted != ''",
                [],
                |row| row.get(0),
            )
            .expect("count retained commit summaries");
        assert_eq!(
            leaked_generic, 0,
            "generic tool input must be redacted at rest"
        );
        assert!(
            retained_commits > 0,
            "commit evidence must remain available"
        );
        std::fs::remove_dir_all(root).expect("remove temporary root");
    }

    #[test]
    fn codex_append_uses_checkpointed_context_before_the_cursor() {
        let (root, mut store) = temp_store("codex-checkpoint");
        let source_root = root.join("codex");
        let rollout = source_root.join("rollout.jsonl");
        std::fs::create_dir_all(&source_root).expect("create source");
        std::fs::write(
            &rollout,
            concat!(
                "{\"timestamp\":\"2026-07-01T00:00:00Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"incremental-session\",\"cwd\":\"/fixture/repo\",\"model_provider\":\"openai\",\"git\":{\"branch\":\"main\",\"commit_hash\":\"deadbeef\"}}}\n",
                "{\"timestamp\":\"2026-07-01T00:00:01Z\",\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-5.6\",\"cwd\":\"/fixture/repo\"}}\n"
            ),
        )
        .expect("write context records");
        let missing = root.join("missing");
        let roots = RecapRoots {
            claude_code: missing.clone(),
            codex: source_root,
            pi_sessions: missing.clone(),
            pi_observability: missing.clone(),
            agy: missing.clone(),
            harness_deck: missing.clone(),
            beads: missing,
            undertake: root.join("missing-undertake"),
        };
        run(&roots, &mut store).expect("initial ingest");
        std::fs::OpenOptions::new()
            .append(true)
            .open(&rollout)
            .expect("open rollout")
            .write_all(b"{\"timestamp\":\"2026-07-01T00:00:02Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"call_id\":\"call-1\",\"name\":\"exec_command\",\"arguments\":\"{\\\"cmd\\\":\\\"git status --short\\\"}\"}}\n")
            .expect("append call");

        let report = run(&roots, &mut store).expect("append ingest");

        let conn = Connection::open(store.path()).expect("open store");
        let (session_id, model, cwd): (String, String, String) = conn
            .query_row(
                "SELECT session_id, agent_model, repo_cwd FROM events WHERE raw_path = ?1 AND raw_line = 3 AND kind = 'tool_call'",
                [rollout.display().to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("appended tool call");
        assert_eq!(report.files_appended, 1);
        assert_eq!(session_id, "incremental-session");
        assert_eq!(model, "gpt-5.6");
        assert_eq!(cwd, "/fixture/repo");
        std::fs::remove_dir_all(root).expect("remove temporary root");
    }

    struct StatefulAppendFixture {
        label: &'static str,
        source: Source,
        file_name: &'static str,
        initial: &'static str,
        appended: &'static str,
        expected_kind: &'static str,
        expected_tool: &'static str,
        expected_model: &'static str,
        expected_cwd: &'static str,
    }

    fn roots_for_single_source(root: &Path, source: Source, source_root: PathBuf) -> RecapRoots {
        let missing = root.join("missing");
        let mut roots = RecapRoots {
            claude_code: missing.clone(),
            codex: missing.clone(),
            pi_sessions: missing.clone(),
            pi_observability: missing.clone(),
            agy: missing.clone(),
            harness_deck: missing.clone(),
            beads: missing,
            undertake: root.join("missing-undertake"),
        };
        match source {
            Source::ClaudeCode => roots.claude_code = source_root,
            Source::Codex => roots.codex = source_root,
            Source::PiSession => roots.pi_sessions = source_root,
            Source::PiObservability => roots.pi_observability = source_root,
            Source::Agy => roots.agy = source_root,
            Source::Guardian | Source::HarnessDeck | Source::Beads => {
                panic!("fixture source must have a stateful append parser")
            }
        }
        roots
    }

    #[allow(clippy::too_many_lines)]
    #[test]
    fn stateful_appends_replay_for_missing_or_invalid_checkpoints() {
        let fixtures = [
            StatefulAppendFixture {
                label: "claude-code",
                source: Source::ClaudeCode,
                file_name: "session.jsonl",
                initial: r#"{"timestamp":"2026-07-01T00:00:00Z","sessionId":"claude-checkpoint","cwd":"/fixture/claude","gitBranch":"main","message":{"model":"claude-fixture","content":[{"type":"tool_use","id":"call-1","name":"Bash","input":{"command":"printf fixture"}}]}}
"#,
                appended: r#"{"timestamp":"2026-07-01T00:00:01Z","sessionId":"claude-checkpoint","cwd":"/fixture/claude","gitBranch":"main","message":{"content":[{"type":"tool_result","tool_use_id":"call-1","content":"done"}]}}
"#,
                expected_kind: "tool_result",
                expected_tool: "Bash",
                expected_model: "claude-fixture",
                expected_cwd: "/fixture/claude",
            },
            StatefulAppendFixture {
                label: "codex",
                source: Source::Codex,
                file_name: "rollout.jsonl",
                initial: r#"{"timestamp":"2026-07-01T00:00:00Z","type":"session_meta","payload":{"id":"codex-checkpoint","cwd":"/fixture/codex","model_provider":"openai","git":{"branch":"main","commit_hash":"deadbeef"}}}
{"timestamp":"2026-07-01T00:00:01Z","type":"turn_context","payload":{"model":"codex-fixture","cwd":"/fixture/codex"}}
"#,
                appended: r#"{"timestamp":"2026-07-01T00:00:02Z","type":"response_item","payload":{"type":"function_call","call_id":"call-1","name":"exec_command","arguments":"{\"cmd\":\"git status --short\"}"}}
"#,
                expected_kind: "tool_call",
                expected_tool: "exec_command",
                expected_model: "codex-fixture",
                expected_cwd: "/fixture/codex",
            },
            StatefulAppendFixture {
                label: "pi-session",
                source: Source::PiSession,
                file_name: "session.jsonl",
                initial: r#"{"type":"session","id":"pi-checkpoint","timestamp":"2026-07-01T00:00:00Z","cwd":"/fixture/pi-session"}
{"type":"model_change","provider":"openai","modelId":"pi-session-fixture"}
"#,
                appended: r#"{"type":"message","timestamp":"2026-07-01T00:00:01Z","message":{"role":"toolResult","toolCallId":"call-1","toolName":"bash","content":[{"type":"text","text":"done"}]}}
"#,
                expected_kind: "tool_result",
                expected_tool: "bash",
                expected_model: "pi-session-fixture",
                expected_cwd: "/fixture/pi-session",
            },
            StatefulAppendFixture {
                label: "pi-observability",
                source: Source::PiObservability,
                file_name: "session.jsonl",
                initial: r#"{"ts":"2026-07-01T00:00:00Z","sessionId":"pi-observability-checkpoint","event":"session_start","cwd":"/fixture/pi-observability","model":"pi-observability-fixture"}
"#,
                appended: r#"{"ts":"2026-07-01T00:00:01Z","sessionId":"pi-observability-checkpoint","event":"tool_call","toolName":"bash","input":{"command":"git status --short"}}
"#,
                expected_kind: "tool_call",
                expected_tool: "bash",
                expected_model: "pi-observability-fixture",
                expected_cwd: "/fixture/pi-observability",
            },
            StatefulAppendFixture {
                label: "agy",
                source: Source::Agy,
                file_name: "cli-20260701_000000.log",
                initial: r#"I0701 00:00:00.000000 1 server.go:224] Creating CLI server backend: workspaceDirs=[/fixture/agy]
I0701 00:00:01.000000 1 model_config_manager.go:157] Propagating selected model override to backend: label="Agy fixture model"
"#,
                appended: r"I0701 00:00:02.000000 1 server.go:224] RESOURCE_EXHAUSTED (code 429): Individual quota reached. Resets in 1h2m3s.
",
                expected_kind: "quota",
                expected_tool: "RESOURCE_EXHAUSTED",
                expected_model: "Agy fixture model",
                expected_cwd: "/fixture/agy",
            },
        ];

        for (checkpoint_label, checkpoint) in [
            ("missing", ""),
            ("invalid", "{not-a-valid-checkpoint"),
            ("incompatible", "{\"unexpected\":true}"),
        ] {
            for fixture in &fixtures {
                let (root, mut store) =
                    temp_store(&format!("{}-{checkpoint_label}", fixture.label));
                let source_root = root.join(fixture.label);
                let source_path = source_root.join(fixture.file_name);
                std::fs::create_dir_all(&source_root).expect("create stateful source root");
                std::fs::write(&source_path, fixture.initial).expect("write stateful context");
                let roots = roots_for_single_source(&root, fixture.source, source_root);

                run(&roots, &mut store).expect("ingest stateful context");
                store
                    .connection_mut()
                    .execute(
                        "UPDATE source_files SET parser_checkpoint = ?1 WHERE path = ?2",
                        params![checkpoint, source_path.display().to_string()],
                    )
                    .expect("replace stored checkpoint");
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&source_path)
                    .expect("open stateful source")
                    .write_all(fixture.appended.as_bytes())
                    .expect("append stateful record");

                let report = run(&roots, &mut store).expect("ingest stateful append");

                assert_eq!(
                    report.files_replayed, 1,
                    "{} checkpoint={checkpoint:?}",
                    fixture.label
                );
                assert_eq!(
                    report.files_appended, 0,
                    "{} checkpoint={checkpoint:?}",
                    fixture.label
                );
                let appended_line = u64::try_from(fixture.initial.lines().count())
                    .expect("fixture line count")
                    .saturating_add(1);
                let conn = Connection::open(store.path()).expect("open store");
                let (tool, model, cwd): (String, String, String) = conn
                    .query_row(
                        "SELECT tool_name, agent_model, repo_cwd FROM events WHERE raw_path = ?1 AND raw_line = ?2 AND kind = ?3",
                        params![
                            source_path.display().to_string(),
                            appended_line,
                            fixture.expected_kind,
                        ],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .expect("appended event retains pre-cursor context");
                assert_eq!(
                    tool, fixture.expected_tool,
                    "{} checkpoint={checkpoint:?}",
                    fixture.label
                );
                assert_eq!(
                    model, fixture.expected_model,
                    "{} checkpoint={checkpoint:?}",
                    fixture.label
                );
                assert_eq!(
                    cwd, fixture.expected_cwd,
                    "{} checkpoint={checkpoint:?}",
                    fixture.label
                );
                std::fs::remove_dir_all(root).expect("remove temporary root");
            }
        }
    }

    #[test]
    fn append_completion_replaces_the_previous_incomplete_record_gap() {
        let (root, mut store) = temp_store("complete-tail");
        let source_root = root.join("beads");
        let interactions = source_root.join("repo/.beads/interactions.jsonl");
        std::fs::create_dir_all(interactions.parent().expect("interactions parent"))
            .expect("create source");
        std::fs::write(
            &interactions,
            concat!(
                "{\"kind\":\"field_change\",\"created_at\":\"2026-07-01T00:00:00Z\",\"actor\":\"a\",\"issue_id\":\"one\",\"extra\":{\"field\":\"status\",\"new_value\":\"open\"}}\n",
                "{\"kind\":\"field_change\",\"created_at\":\"2026-07-01T00:00:01Z\",\"actor\":\"b\",\"issue_id\":\"two\",\"extra\":{\"field\":\"status\",\"new_value\":\""
            ),
        )
        .expect("write incomplete final record");
        let missing = root.join("missing");
        let roots = RecapRoots {
            claude_code: missing.clone(),
            codex: missing.clone(),
            pi_sessions: missing.clone(),
            pi_observability: missing.clone(),
            agy: missing.clone(),
            harness_deck: missing,
            beads: source_root,
            undertake: root.join("missing-undertake"),
        };

        run(&roots, &mut store).expect("ingest incomplete tail");
        let conn = Connection::open(store.path()).expect("open store");
        let initial_gap_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM coverage_gaps WHERE raw_path = ?1 AND raw_line = 2",
                [interactions.display().to_string()],
                |row| row.get(0),
            )
            .expect("count incomplete-tail gaps");
        assert_eq!(
            initial_gap_count, 1,
            "the incomplete record is initially a gap"
        );

        std::fs::OpenOptions::new()
            .append(true)
            .open(&interactions)
            .expect("open incomplete source")
            .write_all(b"closed\"}}\n")
            .expect("complete final record");
        let report = run(&roots, &mut store).expect("ingest completed tail");

        assert_eq!(report.files_appended, 1);
        let conn = Connection::open(store.path()).expect("open replacement store");
        let final_gap_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM coverage_gaps WHERE raw_path = ?1 AND raw_line = 2",
                [interactions.display().to_string()],
                |row| row.get(0),
            )
            .expect("count replaced gaps");
        let completed_event_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE raw_path = ?1 AND raw_line = 2",
                [interactions.display().to_string()],
                |row| row.get(0),
            )
            .expect("count completed-tail events");
        assert_eq!(
            final_gap_count, 0,
            "the stale incomplete-record gap is replaced"
        );
        assert_eq!(
            completed_event_count, 1,
            "the completed record is indexed at its original line"
        );
        std::fs::remove_dir_all(root).expect("remove temporary root");
    }
}

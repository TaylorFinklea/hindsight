//! Hand-rolled subcommand parsing and exit-code convention.
//!
//! Mirror of Undertake's hand-rolled CLI style — no `clap`, no `getopts`.
//! Exit codes: 0 ok (only the expected fixed-ledger gaps), 1 recap or events
//! discovered dynamic gaps/parse failures, 2 usage/config error. The recap subcommand
//! discovers + parses the wired sources, writes a harness-deck report, and
//! prints its path. The events subcommand discovers + parses the same wired
//! sources but streams the normalized events as JSONL on stdout instead of
//! aggregating them — a pure read with zero side effects (no report written).

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::SystemTime;
use std::{collections::HashMap, path::Path};

use crate::config::{self, Since};
use afterfact::event::{Event, Source, redacted_tool_summary};
use afterfact::gaps::{GapCode, GapNote, source_label};
use afterfact::recap::RecapRoots;
use afterfact::store::{IntegrityCheck, Store};
use sha2::{Digest, Sha256};

const USAGE: &str = "usage: afterfact [--version] [--help] recap --since <RFC3339|24h|7d>
       afterfact events --since <RFC3339|24h|7d> [--source <name>] [--unsafe-include-tool-input]
       afterfact db integrity-check [--path <database>]
       afterfact db ingest [--path <database>]
       afterfact db rebuild [--path <database>]
       afterfact db migrate --from <legacy-database> --to <new-database>

Subcommands:
  recap    Discover the wired sources, tally events, write a harness-deck report, print its path.
  events   Stream normalized afterfact/event@2 envelopes as JSONL on stdout. Pure read: no report is written.
  db       Manage and ingest the rebuildable derived SQLite index. Defaults to ~/.local/share/afterfact/afterfact.sqlite3.

Options:
  --since <value>                 Required by recap and events. RFC3339 timestamp or relative duration (<N>h|<N>d|<N>m).
  --source <name>                 events only. Filter to one source: claude-code|codex|pi-session|pi-observability|guardian|agy|harness-deck|beads.
  --path <database>               db integrity-check/ingest/rebuild only. Override the default derived SQLite database path.
  --from <legacy-database>        db migrate only. Existing Hindsight database opened read-only.
  --to <new-database>             db migrate only. New Afterfact database path; must not exist.
  --unsafe-include-tool-input     events only. Include tool.input_summary verbatim for every event kind. Without this flag, input_summary is still redacted-by-risk: commit_evidence keeps its public commit message, but every other kind is cleared because it may hold a secret. Prints a warning to stderr.
  --version                       Print the afterfact version.
  --help                          Print this message.";

/// Top-level entry point invoked from `main.rs` with `args` already having
/// the binary name stripped.
pub fn run(args: Vec<String>) -> ExitCode {
    let mut it = args.into_iter();
    match it.next().as_deref() {
        None => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
        Some("--help") => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some("--version") => {
            println!("afterfact {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("recap") => run_recap(&mut it),
        Some("events") => run_events(&mut it),
        Some("db") => run_db(&mut it),
        Some(cmd) => {
            eprintln!("unknown subcommand: {cmd}");
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum DbCommand {
    Migrate { from: PathBuf, to: PathBuf },
    IntegrityCheck(PathBuf),
    Ingest(PathBuf),
    Rebuild(PathBuf),
}

fn run_db(it: &mut std::vec::IntoIter<String>) -> ExitCode {
    let command = match parse_db_command(it) {
        Ok(command) => command,
        Err(err) => {
            eprintln!("db: {err}");
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match command {
        DbCommand::IntegrityCheck(path) => match Store::integrity_check(&path) {
            Ok(IntegrityCheck::Ok) => {
                println!(
                    "afterfact: database integrity check passed: {}",
                    path.display()
                );
                ExitCode::SUCCESS
            }
            Ok(IntegrityCheck::Corrupt(messages)) => {
                eprintln!("db: integrity check failed for {}", path.display());
                for message in messages {
                    eprintln!("  {message}");
                }
                ExitCode::from(1)
            }
            Err(err) => {
                eprintln!("db: integrity check error: {err}");
                ExitCode::from(2)
            }
        },
        DbCommand::Migrate { from, to } => match Store::migrate_from(&from, &to) {
            Ok(()) => {
                println!(
                    "afterfact: migrated legacy database {} -> {}",
                    from.display(),
                    to.display()
                );
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("db: migration failed: {err}");
                ExitCode::from(2)
            }
        },
        DbCommand::Ingest(path) => match Store::open(&path) {
            Ok(store) => run_store_ingest(store, &path, false),
            Err(err) => {
                eprintln!("db: ingest failed: {err}");
                ExitCode::from(2)
            }
        },
        DbCommand::Rebuild(path) => match Store::rebuild(&path) {
            Ok(store) => run_store_ingest(store, &path, true),
            Err(err) => {
                eprintln!("db: rebuild failed: {err}");
                ExitCode::from(2)
            }
        },
    }
}

fn run_store_ingest(mut store: Store, path: &Path, rebuilt: bool) -> ExitCode {
    let roots = match config::SourceRoots::from_env() {
        Ok(roots) => roots,
        Err(err) => {
            eprintln!("db: config error: {err}");
            return ExitCode::from(2);
        }
    };
    let recap_roots = RecapRoots {
        claude_code: roots.claude_code,
        codex: roots.codex,
        pi_sessions: roots.pi_sessions,
        pi_observability: roots.pi_observability,
        agy: roots.agy,
        harness_deck: roots.harness_deck,
        beads: roots.beads,
        undertake: roots.undertake,
    };
    match afterfact::ingest::run(&recap_roots, &mut store) {
        Ok(report) => {
            let action = if rebuilt {
                "rebuilt and ingested"
            } else {
                "ingested"
            };
            println!(
                "afterfact: {action} derived database: {} ({} files scanned)",
                path.display(),
                report.files_scanned
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("db: ingest failed: {err}");
            ExitCode::from(2)
        }
    }
}

fn parse_db_command(it: &mut std::vec::IntoIter<String>) -> std::result::Result<DbCommand, String> {
    let Some(action) = it.next() else {
        return Err("expected integrity-check, ingest, rebuild, or migrate".to_string());
    };
    if action == "migrate" {
        let mut from = None;
        let mut to = None;
        while let Some(arg) = it.next() {
            let target = match arg.as_str() {
                "--from" => &mut from,
                "--to" => &mut to,
                other => return Err(format!("unknown db migrate argument: {other}")),
            };
            if target.is_some() {
                return Err(format!("duplicate db migrate argument: {arg}"));
            }
            let value = it.next().ok_or_else(|| format!("{arg} requires a value"))?;
            *target = Some(PathBuf::from(value));
        }
        return Ok(DbCommand::Migrate {
            from: from.ok_or_else(|| "db migrate requires --from".to_string())?,
            to: to.ok_or_else(|| "db migrate requires --to".to_string())?,
        });
    }

    let mut path: Option<PathBuf> = None;
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--path" => {
                let Some(value) = it.next() else {
                    return Err("--path requires a value".to_string());
                };
                path = Some(PathBuf::from(value));
            }
            other => return Err(format!("unknown db argument: {other}")),
        }
    }
    let path = match path {
        Some(path) => path,
        None => default_store_path()?,
    };
    match action.as_str() {
        "integrity-check" => Ok(DbCommand::IntegrityCheck(path)),
        "ingest" => Ok(DbCommand::Ingest(path)),
        "rebuild" => Ok(DbCommand::Rebuild(path)),
        other => Err(format!("unknown db command: {other}")),
    }
}

fn default_store_path() -> std::result::Result<PathBuf, String> {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            "HOME is not set; pass --path to choose a database explicitly".to_string()
        })?;
    Ok(PathBuf::from(home).join(".local/share/afterfact/afterfact.sqlite3"))
}

fn run_recap(it: &mut std::vec::IntoIter<String>) -> ExitCode {
    let mut since_raw: Option<String> = None;
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--since" => {
                let Some(v) = it.next() else {
                    eprintln!("--since requires a value");
                    return ExitCode::from(2);
                };
                since_raw = Some(v);
            }
            other => {
                eprintln!("unknown argument: {other}");
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let Some(raw) = since_raw else {
        eprintln!("recap: --since <value> is required");
        return ExitCode::from(2);
    };
    let since = match Since::parse(&raw) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("recap: invalid --since {raw:?}: {e}");
            return ExitCode::from(2);
        }
    };
    let roots = match config::SourceRoots::from_env() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("recap: config error: {e}");
            return ExitCode::from(2);
        }
    };
    let recap_roots = RecapRoots {
        claude_code: roots.claude_code,
        codex: roots.codex,
        pi_sessions: roots.pi_sessions,
        pi_observability: roots.pi_observability,
        agy: roots.agy,
        harness_deck: roots.harness_deck,
        beads: roots.beads,
        undertake: roots.undertake,
    };

    let now = SystemTime::now();
    let recap = match afterfact::recap::run(&recap_roots, &since.raw, now) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("recap: {e}");
            return ExitCode::from(2);
        }
    };

    let path = match crate::deck::publish(&recap, now) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("recap: failed to write report: {e}");
            return ExitCode::from(2);
        }
    };

    println!("afterfact: recap report written to {}", path.display());
    println!(
        "  {} events · {} commits · {} gaps (window: {})",
        recap.total_events,
        recap.commits.len(),
        recap.gaps.len(),
        recap.since,
    );

    let dynamic_count = recap.gaps.iter().filter(|g| is_dynamic_gap(g.code)).count();
    if dynamic_count > 0 {
        eprintln!(
            "recap: {dynamic_count} dynamic gap(s) discovered — see the report's coverage-gaps section"
        );
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

/// A gap discovered live during this run (not the always-present fixed ledger)
/// — the signal for exit code 1.
fn is_dynamic_gap(code: GapCode) -> bool {
    matches!(
        code,
        GapCode::MissingSourceRoot
            | GapCode::ParseFailure
            | GapCode::UnresolvedJoin
            | GapCode::UnreadableCommitFile
    )
}

/// `afterfact events` — stream normalized events as JSONL on stdout. Unlike
/// `recap`, this is a pure read: no `deck::publish`, no report directory, no
/// side effects. stdout carries data only; every diagnostic goes to stderr.
fn run_events(it: &mut std::vec::IntoIter<String>) -> ExitCode {
    let EventsArgs {
        since_raw,
        source_filter,
        include_tool_input,
    } = match parse_events_args(it) {
        Ok(args) => args,
        Err(EventsArgsError::Message(message)) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
        Err(EventsArgsError::Usage(message)) => {
            eprintln!("{message}");
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };

    let since = match Since::parse(&since_raw) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("events: invalid --since {since_raw:?}: {e}");
            return ExitCode::from(2);
        }
    };
    let roots = match config::SourceRoots::from_env() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("events: config error: {e}");
            return ExitCode::from(2);
        }
    };
    let recap_roots = RecapRoots {
        claude_code: roots.claude_code,
        codex: roots.codex,
        pi_sessions: roots.pi_sessions,
        pi_observability: roots.pi_observability,
        agy: roots.agy,
        harness_deck: roots.harness_deck,
        beads: roots.beads,
        undertake: roots.undertake,
    };

    let now = SystemTime::now();
    let cutoff = match afterfact::recap::resolve_cutoff(&since.raw, now) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("events: {e}");
            return ExitCode::from(2);
        }
    };

    if include_tool_input {
        eprintln!(
            "events: --unsafe-include-tool-input is set — tool.input_summary will be emitted \
             verbatim and may contain shell commands, file contents, or other secrets; do not \
             forward this output into a third-party or free-trains-input model context"
        );
    }

    let (events, gaps) = afterfact::recap::collect_events(&recap_roots);
    let mut events = filter_since(events, cutoff);
    if let Some(source) = source_filter {
        events = filter_source(events, source);
    }
    if !include_tool_input {
        redact_tool_input(&mut events);
    }

    write_event_stream(&events, &gaps, EventStreamSchema::V2)
}

struct EventsArgs {
    since_raw: String,
    source_filter: Option<Source>,
    include_tool_input: bool,
}

enum EventsArgsError {
    Message(String),
    Usage(String),
}

fn parse_events_args(it: &mut std::vec::IntoIter<String>) -> Result<EventsArgs, EventsArgsError> {
    let mut since_raw: Option<String> = None;
    let mut source_filter: Option<Source> = None;
    let mut include_tool_input = false;
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--since" => {
                let Some(v) = it.next() else {
                    return Err(EventsArgsError::Message(
                        "--since requires a value".to_string(),
                    ));
                };
                since_raw = Some(v);
            }
            "--source" => {
                let Some(v) = it.next() else {
                    return Err(EventsArgsError::Message(
                        "--source requires a value".to_string(),
                    ));
                };
                let Some(source) = parse_source(&v) else {
                    return Err(EventsArgsError::Message(format!(
                        "events: unknown --source {v:?} (expected one of: claude-code, codex, \
                         pi-session, pi-observability, guardian, agy, harness-deck, beads)"
                    )));
                };
                source_filter = Some(source);
            }
            "--unsafe-include-tool-input" => {
                include_tool_input = true;
            }
            other => {
                return Err(EventsArgsError::Usage(format!("unknown argument: {other}")));
            }
        }
    }
    let Some(raw) = since_raw else {
        return Err(EventsArgsError::Message(
            "events: --since <value> is required".to_string(),
        ));
    };
    Ok(EventsArgs {
        since_raw: raw,
        source_filter,
        include_tool_input,
    })
}

/// Surface every dynamic coverage gap without contaminating the event JSONL
/// stream. A non-zero exit from [`run_events`] makes incomplete output
/// machine-detectable even when a consumer ignores stderr.
fn report_event_gaps(gaps: &[GapNote]) {
    if gaps.is_empty() {
        return;
    }
    eprintln!(
        "events: incomplete coverage — {} dynamic gap(s) discovered",
        gaps.len()
    );
    for gap in gaps {
        let source = gap.source.map_or("global", source_label);
        eprintln!(
            "events: gap code={:?} source={source}: {}",
            gap.code, gap.detail
        );
    }
}

fn write_event_stream(events: &[Event], gaps: &[GapNote], schema: EventStreamSchema) -> ExitCode {
    report_event_gaps(gaps);

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    match write_events(events, schema, &mut out) {
        EventsWriteOutcome::Done | EventsWriteOutcome::BrokenPipe => {
            if gaps.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        EventsWriteOutcome::Failed(msg) => {
            eprintln!("events: {msg}");
            ExitCode::from(2)
        }
    }
}

/// Parse a `--source` filter value by round-tripping it through
/// [`Source`]'s own `Deserialize` impl, so accepted names never drift from
/// the enum's kebab-case serde naming (`claude-code`, `pi-session`, …).
fn parse_source(raw: &str) -> Option<Source> {
    serde_json::from_value(serde_json::Value::String(raw.to_string())).ok()
}

/// Sole active schema emitted by the `events` boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventStreamSchema {
    V2,
}

impl EventStreamSchema {
    const fn tag() -> &'static str {
        "afterfact/event@2"
    }
}

#[derive(serde::Serialize)]
struct EventEnvelopeV2<'a> {
    schema: &'static str,
    event_id: String,
    event: &'a Event,
    artifact: ArtifactIdentity,
}

#[derive(Clone, serde::Serialize)]
struct ArtifactIdentity {
    path: String,
    sha256: String,
}

#[derive(Default)]
struct ArtifactIdentityCache {
    identities: HashMap<PathBuf, Result<ArtifactIdentity, String>>,
}

impl ArtifactIdentityCache {
    fn get(&mut self, raw_path: &str) -> Result<ArtifactIdentity, String> {
        let canonical = std::fs::canonicalize(raw_path).map_err(|err| {
            format!("cannot canonicalize raw source artifact {raw_path:?}: {err}")
        })?;
        self.identities
            .entry(canonical.clone())
            .or_insert_with(|| artifact_identity_from_canonical(&canonical))
            .clone()
    }

    #[cfg(test)]
    fn identity_count(&self) -> usize {
        self.identities.len()
    }
}

/// Derive an event's stable ID from its final wire event. Callers redact the
/// tool input before reaching this boundary, so the ID cannot be used to
/// correlate the default stream with an unsafe raw-input variant.
fn event_id(event: &Event) -> Result<String, String> {
    let canonical_event = serde_json::to_vec(event)
        .map_err(|err| format!("failed to serialize event for its ID: {err}"))?;
    Ok(sha256_hex(&canonical_event))
}

/// Identify the canonical source artifact backing an event. This uses the
/// actual source transcript/report path, never Afterfact's disposable `SQLite`
/// index. `raw_ref` itself remains unchanged as the exact original path and
/// record line pointer.
fn artifact_identity_from_canonical(canonical: &Path) -> Result<ArtifactIdentity, String> {
    let contents = std::fs::read(canonical).map_err(|err| {
        format!(
            "cannot read raw source artifact {}: {err}",
            canonical.display()
        )
    })?;
    Ok(ArtifactIdentity {
        path: canonical.to_string_lossy().into_owned(),
        sha256: sha256_hex(&contents),
    })
}

fn event_envelope<'a>(
    event: &'a Event,
    artifact_cache: &mut ArtifactIdentityCache,
) -> Result<EventEnvelopeV2<'a>, String> {
    Ok(EventEnvelopeV2 {
        schema: EventStreamSchema::tag(),
        event_id: event_id(event)?,
        event,
        artifact: artifact_cache.get(&event.raw_ref.path)?,
    })
}

fn sha256_hex(input: &[u8]) -> String {
    format!("{:x}", Sha256::digest(input))
}

/// Keep only events at or after `cutoff` (UTC epoch seconds), same
/// comparison `recap()` uses for its window filter.
fn filter_since(events: Vec<Event>, cutoff: i64) -> Vec<Event> {
    events
        .into_iter()
        .filter(|e| afterfact::recap::rfc3339_to_epoch(&e.ts).is_some_and(|ts| ts >= cutoff))
        .collect()
}

/// Keep only events whose `source` matches the requested `--source` filter.
fn filter_source(events: Vec<Event>, source: Source) -> Vec<Event> {
    events.into_iter().filter(|e| e.source == source).collect()
}

/// Redact `tool.input_summary` **by risk, not blanket** (`tool.name` is
/// always left intact). The rule: emit what's already public, withhold what
/// isn't.
///
/// - [`EventKind::CommitEvidence`] is exempt — its `input_summary` IS the
///   commit message (see `claude_code::push_tool_call`'s
///   `extract_commit_message`, and the equivalent in `codex`/`pi`), which is
///   already visible to anyone who can read this repo via `git log`.
///   Emitting it is zero incremental disclosure, and it's load-bearing: the
///   `provenance` tool's message-based correlation strategy reads this exact
///   field (`NormalizedEvent::as_commit_evidence` in
///   `provenance/src/ingestion.rs`) to match commits to the model that
///   authored them. Blanket-clearing it silently disables that strategy.
/// - Every other kind's `input_summary` is *not* public: for a tool call
///   it's a raw shell command (see `claude_code::summarize_tool_input`,
///   which pulls `input["command"]`), for others a prompt or file-content
///   preview. Shell commands in this fleet can carry credentials (e.g.
///   `security find-generic-password -w`), so those stay redacted.
///
/// If a future `EventKind` is added, default it to the redacted side of
/// this match — only exempt a kind here after confirming its
/// `input_summary` is already public elsewhere (like git history).
/// `--unsafe-include-tool-input` bypasses this function entirely (see
/// `run_events`) and still warns on stderr.
fn redact_tool_input(events: &mut [Event]) {
    for event in events {
        event.tool.input_summary = redacted_tool_summary(event.kind, &event.tool.input_summary);
    }
}

/// Outcome of streaming events to a writer — kept distinct from [`ExitCode`]
/// so the write path (including the SIGPIPE case) is unit-testable against a
/// plain [`std::io::Write`] sink instead of a real, racy OS pipe.
#[derive(Debug, PartialEq, Eq)]
enum EventsWriteOutcome {
    /// Every event was written and the writer flushed cleanly.
    Done,
    /// The writer reported a closed reader (`ErrorKind::BrokenPipe`) — a
    /// clean, expected end of output (e.g. `| head`), not a failure.
    BrokenPipe,
    /// Some other write/serialize error occurred.
    Failed(String),
}

/// Write one JSON line per event. SIGPIPE-safe: Rust's runtime sets SIGPIPE
/// to `SIG_IGN`, so a write to a closed pipe (`| head`, `| grep -q`, …)
/// returns `Err(BrokenPipe)` instead of killing the process. `writeln!`
/// (unlike `println!`, which panics on a write error) returns that `Result`,
/// so we can treat a closed reader as a clean exit instead of a panic —
/// which matters doubly here since this crate builds with `panic = "abort"`.
fn write_events<W: Write>(
    events: &[Event],
    schema: EventStreamSchema,
    out: &mut W,
) -> EventsWriteOutcome {
    let mut artifact_cache = ArtifactIdentityCache::default();
    for event in events {
        let line = match serialize_event(event, schema, &mut artifact_cache) {
            Ok(line) => line,
            Err(e) => return EventsWriteOutcome::Failed(e),
        };
        if let Err(err) = writeln!(out, "{line}") {
            return if err.kind() == std::io::ErrorKind::BrokenPipe {
                EventsWriteOutcome::BrokenPipe
            } else {
                EventsWriteOutcome::Failed(format!("failed to write to stdout: {err}"))
            };
        }
    }
    match out.flush() {
        Ok(()) => EventsWriteOutcome::Done,
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => EventsWriteOutcome::BrokenPipe,
        Err(err) => EventsWriteOutcome::Failed(format!("failed to flush stdout: {err}")),
    }
}

fn serialize_event(
    event: &Event,
    schema: EventStreamSchema,
    artifact_cache: &mut ArtifactIdentityCache,
) -> Result<String, String> {
    let _ = schema;
    let envelope = event_envelope(event, artifact_cache)?;
    serde_json::to_string(&envelope)
        .map_err(|err| format!("failed to serialize event envelope: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use afterfact::event::{Agent, EventKind, RawRef, Repo, Tool, Usage};
    use afterfact::recap::{self, RecapRoots};
    use std::path::PathBuf;

    fn fixture_roots() -> RecapRoots {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        RecapRoots {
            claude_code: manifest.join("tests/fixtures/claude-code"),
            codex: manifest.join("tests/fixtures/codex"),
            pi_sessions: manifest.join("tests/fixtures/pi-session"),
            pi_observability: manifest.join("tests/fixtures/pi-observability"),
            agy: manifest.join("tests/fixtures/agy"),
            harness_deck: manifest.join("tests/fixtures/harness-deck"),
            beads: manifest.join("tests/fixtures/beads"),
            undertake: manifest.join("tests/fixtures/undertake"),
        }
    }

    #[test]
    fn db_command_parses_integrity_check_and_rebuild_with_explicit_paths() {
        let integrity = parse_db_command(
            &mut vec![
                "integrity-check".to_string(),
                "--path".to_string(),
                "/tmp/check.sqlite3".to_string(),
            ]
            .into_iter(),
        )
        .expect("parse integrity check");
        assert_eq!(
            integrity,
            DbCommand::IntegrityCheck(PathBuf::from("/tmp/check.sqlite3"))
        );

        let rebuild = parse_db_command(
            &mut vec![
                "rebuild".to_string(),
                "--path".to_string(),
                "/tmp/rebuild.sqlite3".to_string(),
            ]
            .into_iter(),
        )
        .expect("parse rebuild");
        assert_eq!(
            rebuild,
            DbCommand::Rebuild(PathBuf::from("/tmp/rebuild.sqlite3"))
        );

        let ingest = parse_db_command(
            &mut vec![
                "ingest".to_string(),
                "--path".to_string(),
                "/tmp/ingest.sqlite3".to_string(),
            ]
            .into_iter(),
        )
        .expect("parse ingest");
        assert_eq!(
            ingest,
            DbCommand::Ingest(PathBuf::from("/tmp/ingest.sqlite3"))
        );

        let migrate = parse_db_command(
            &mut vec![
                "migrate".to_string(),
                "--from".to_string(),
                "/tmp/hindsight.sqlite3".to_string(),
                "--to".to_string(),
                "/tmp/afterfact.sqlite3".to_string(),
            ]
            .into_iter(),
        )
        .expect("parse copy migration");
        assert_eq!(
            migrate,
            DbCommand::Migrate {
                from: PathBuf::from("/tmp/hindsight.sqlite3"),
                to: PathBuf::from("/tmp/afterfact.sqlite3"),
            }
        );
    }

    fn sample_event(source: Source, ts: &str, input_summary: &str) -> Event {
        Event {
            ts: ts.to_string(),
            source,
            kind: EventKind::ToolCall,
            session_id: "sess".to_string(),
            parent_ref: String::new(),
            agent: Agent {
                model: "m".to_string(),
                provider: "p".to_string(),
                harness: "h".to_string(),
                tier: None,
            },
            repo: Repo {
                cwd: "/x".to_string(),
                git_branch: None,
                git_commit: None,
            },
            tool: Tool {
                name: "Bash".to_string(),
                input_summary: input_summary.to_string(),
            },
            usage: Usage::default(),
            raw_ref: RawRef {
                path: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/claude-code/parent.jsonl")
                    .to_string_lossy()
                    .into_owned(),
                line: 1,
            },
        }
    }

    // -- parse_source ---------------------------------------------------------

    #[test]
    fn parse_source_accepts_every_kebab_case_variant() {
        assert_eq!(parse_source("claude-code"), Some(Source::ClaudeCode));
        assert_eq!(parse_source("codex"), Some(Source::Codex));
        assert_eq!(parse_source("pi-session"), Some(Source::PiSession));
        assert_eq!(
            parse_source("pi-observability"),
            Some(Source::PiObservability)
        );
        assert_eq!(parse_source("guardian"), Some(Source::Guardian));
        assert_eq!(parse_source("agy"), Some(Source::Agy));
        assert_eq!(parse_source("harness-deck"), Some(Source::HarnessDeck));
        assert_eq!(parse_source("beads"), Some(Source::Beads));
    }

    #[test]
    fn parse_source_rejects_unknown_values_and_the_ambiguous_pi_shorthand() {
        assert_eq!(parse_source("nope"), None);
        // "pi" alone is not a Source variant: the enum has pi-session and
        // pi-observability as distinct sources, no unified "pi".
        assert_eq!(parse_source("pi"), None);
        assert_eq!(parse_source(""), None);
    }

    #[test]
    fn sha256_hex_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    // -- redact_tool_input (default-deny secret egress) ------------------------

    #[test]
    fn redact_tool_input_clears_input_summary_but_keeps_tool_name() {
        let mut events = vec![sample_event(
            Source::ClaudeCode,
            "t",
            "security find-generic-password -s OPENAI_API_KEY -w",
        )];
        redact_tool_input(&mut events);
        assert_eq!(events[0].tool.input_summary, "");
        assert_eq!(events[0].tool.name, "Bash");
    }

    #[test]
    fn redact_tool_input_is_a_noop_on_already_empty_summaries() {
        let mut events = vec![sample_event(Source::Codex, "t", "")];
        redact_tool_input(&mut events);
        assert_eq!(events[0].tool.input_summary, "");
    }

    /// The load-bearing case: `commit_evidence`'s `input_summary` is a
    /// commit message (already public via `git log`) and must survive
    /// redaction — provenance's message-based correlation strategy reads
    /// this field verbatim. Every other kind (a `tool_call` here, standing
    /// in for the raw-shell-command case) must still be cleared. Pins both
    /// halves of the kind-scoped rule in one test so a regression toward
    /// blanket redaction (or toward exempting everything) fails loudly.
    #[test]
    fn redact_tool_input_preserves_commit_evidence_message_but_still_clears_tool_call() {
        let mut commit_event = sample_event(Source::ClaudeCode, "t", "afterfact: fix redaction");
        commit_event.kind = EventKind::CommitEvidence;
        commit_event.tool.name = "git commit".to_string();

        let mut events = vec![
            commit_event,
            sample_event(
                Source::ClaudeCode,
                "t",
                "security find-generic-password -s OPENAI_API_KEY -w",
            ),
        ];

        redact_tool_input(&mut events);

        assert_eq!(
            events[0].tool.input_summary, "afterfact: fix redaction",
            "commit_evidence must keep its commit message"
        );
        assert_eq!(events[0].tool.name, "git commit");
        assert_eq!(events[1].kind, EventKind::ToolCall);
        assert_eq!(
            events[1].tool.input_summary, "",
            "a non-commit_evidence kind (tool_call) must still be redacted"
        );
    }

    #[test]
    fn redact_tool_input_clears_decision_usage_and_quota_summaries() {
        let mut decision = sample_event(Source::Guardian, "t", "allow shell command");
        decision.kind = EventKind::Decision;
        let mut usage = sample_event(Source::Codex, "t", "input tokens: 100");
        usage.kind = EventKind::Usage;
        let mut quota = sample_event(Source::Agy, "t", "resets in 110h25m4s");
        quota.kind = EventKind::Quota;

        let mut events = vec![decision, usage, quota];
        redact_tool_input(&mut events);

        assert_eq!(events[0].kind, EventKind::Decision);
        assert_eq!(events[0].tool.input_summary, "");
        assert_eq!(events[1].kind, EventKind::Usage);
        assert_eq!(events[1].tool.input_summary, "");
        assert_eq!(events[2].kind, EventKind::Quota);
        assert_eq!(events[2].tool.input_summary, "");
    }

    // -- filter_since / filter_source ------------------------------------------

    #[test]
    fn filter_since_keeps_only_events_at_or_after_cutoff() {
        let events = vec![
            sample_event(Source::ClaudeCode, "2026-01-01T00:00:00Z", ""),
            sample_event(Source::ClaudeCode, "2026-06-01T00:00:00Z", ""),
        ];
        let cutoff = recap::rfc3339_to_epoch("2026-03-01T00:00:00Z").unwrap();
        let kept = filter_since(events, cutoff);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].ts, "2026-06-01T00:00:00Z");
    }

    #[test]
    fn filter_since_excludes_events_with_unparseable_timestamps() {
        let events = vec![sample_event(Source::ClaudeCode, "not-a-timestamp", "")];
        let kept = filter_since(events, 0);
        assert!(kept.is_empty());
    }

    #[test]
    fn filter_source_keeps_only_matching_source() {
        let events = vec![
            sample_event(Source::ClaudeCode, "t", ""),
            sample_event(Source::Codex, "t", ""),
        ];
        let kept = filter_source(events, Source::Codex);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].source, Source::Codex);
    }

    // -- write_events + the SIGPIPE path ----------------------------------------

    /// A [`Write`] sink that starts failing with `BrokenPipe` after
    /// `allowed` successful `write` calls — simulates a reader (`| head`)
    /// closing the pipe partway through, deterministically and without a
    /// real OS pipe.
    struct BrokenPipeAfter {
        allowed: usize,
        seen: usize,
    }

    impl Write for BrokenPipeAfter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.seen += 1;
            if self.seen > self.allowed {
                return Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn write_events_emits_one_json_line_per_event_with_raw_ref() {
        let events = vec![
            sample_event(Source::ClaudeCode, "t1", ""),
            sample_event(Source::Codex, "t2", ""),
        ];
        let mut buf: Vec<u8> = Vec::new();
        let outcome = write_events(&events, EventStreamSchema::V2, &mut buf);
        assert_eq!(outcome, EventsWriteOutcome::Done);

        let text = String::from_utf8(buf).expect("utf8 output");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "one line per event");
        for line in &lines {
            let v: serde_json::Value = serde_json::from_str(line).expect("valid JSON line");
            assert_eq!(v["schema"], "afterfact/event@2");
            assert!(v["event"].get("ts").is_some());
            assert!(
                v["event"]["raw_ref"].get("path").is_some(),
                "raw_ref must survive to the wire"
            );
            assert!(v["artifact"]["sha256"].as_str().is_some());
        }
    }

    #[test]
    fn repeated_events_load_one_artifact_identity() {
        let event = sample_event(Source::ClaudeCode, "t", "");
        let mut cache = ArtifactIdentityCache::default();

        serialize_event(&event, EventStreamSchema::V2, &mut cache).expect("first event");
        serialize_event(&event, EventStreamSchema::V2, &mut cache).expect("repeated event");

        assert_eq!(cache.identity_count(), 1);
    }

    #[test]
    fn write_events_exits_cleanly_on_broken_pipe_without_panicking() {
        let events = vec![
            sample_event(Source::ClaudeCode, "t1", ""),
            sample_event(Source::Codex, "t2", ""),
            sample_event(Source::Agy, "t3", ""),
        ];
        // Allow exactly one write through, then simulate the reader closing
        // the pipe (e.g. `| head -1`) — the point of this test is that no
        // panic occurs and the outcome is BrokenPipe, not Failed.
        let mut sink = BrokenPipeAfter {
            allowed: 1,
            seen: 0,
        };
        let outcome = write_events(&events, EventStreamSchema::V2, &mut sink);
        assert_eq!(outcome, EventsWriteOutcome::BrokenPipe);
    }

    #[test]
    fn write_events_on_empty_input_is_done_not_broken_pipe() {
        let mut buf: Vec<u8> = Vec::new();
        let outcome = write_events(&[], EventStreamSchema::V2, &mut buf);
        assert_eq!(outcome, EventsWriteOutcome::Done);
        assert!(buf.is_empty());
    }

    // -- fixture pipeline integration (scan + parse + filter, no CLI/env IO) ---

    #[test]
    fn events_pipeline_over_fixtures_filters_by_since_and_source() {
        let (events, _gaps) = recap::collect_events(&fixture_roots());
        assert!(!events.is_empty(), "fixtures must yield events");

        let wide_cutoff = recap::rfc3339_to_epoch("2020-01-01T00:00:00Z").unwrap();
        let all = filter_since(events.clone(), wide_cutoff);
        assert_eq!(
            all.len(),
            events.len(),
            "a wide cutoff keeps every fixture event"
        );

        let future_cutoff = recap::rfc3339_to_epoch("2099-01-01T00:00:00Z").unwrap();
        let none = filter_since(events.clone(), future_cutoff);
        assert!(
            none.is_empty(),
            "a future cutoff excludes every fixture event"
        );

        let claude_only = filter_source(all, Source::ClaudeCode);
        assert!(!claude_only.is_empty());
        assert!(claude_only.iter().all(|e| e.source == Source::ClaudeCode));
    }

    #[test]
    fn events_pipeline_redaction_preserves_commit_messages_and_clears_everything_else() {
        let (events, _gaps) = recap::collect_events(&fixture_roots());
        let mut events = filter_since(events, 0);
        assert!(
            events
                .iter()
                .any(|e| e.kind != EventKind::CommitEvidence && !e.tool.input_summary.is_empty()),
            "fixtures must carry at least one non-commit_evidence event with a non-empty \
             input_summary pre-redaction"
        );
        assert!(
            events
                .iter()
                .any(|e| e.kind == EventKind::CommitEvidence && !e.tool.input_summary.is_empty()),
            "fixtures must carry at least one commit_evidence event with a real commit message \
             pre-redaction"
        );

        redact_tool_input(&mut events);

        let mut buf: Vec<u8> = Vec::new();
        let outcome = write_events(&events, EventStreamSchema::V2, &mut buf);
        assert_eq!(outcome, EventsWriteOutcome::Done);
        let text = String::from_utf8(buf).expect("utf8 output");
        let mut saw_commit_message = false;
        for line in text.lines() {
            let v: serde_json::Value = serde_json::from_str(line).expect("valid JSON line");
            if v["event"]["kind"] == "commit_evidence" {
                if !v["event"]["tool"]["input_summary"]
                    .as_str()
                    .unwrap_or_default()
                    .is_empty()
                {
                    saw_commit_message = true;
                }
            } else {
                assert_eq!(
                    v["event"]["tool"]["input_summary"], "",
                    "non-commit_evidence input_summary must still be redacted: {line}"
                );
            }
        }
        assert!(
            saw_commit_message,
            "at least one commit_evidence line must retain its message after redaction"
        );
    }
}

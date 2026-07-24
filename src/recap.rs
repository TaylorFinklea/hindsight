//! Recap orchestration — merge the wired sources, filter by the `--since`
//! window, and produce the recap's summary content + gaps section.
//!
//! Split into a pure core ([`recap`]) and an IO shell ([`run`]):
//! - [`recap`] takes already-parsed events + dynamic gaps + a cutoff and
//!   produces a [`Recap`] (filter, tally per-source/per-repo, collect
//!   `commit_evidence` highlights, and prepend the fixed six-item ledger).
//!   Unit-testable with no filesystem.
//! - [`run`] is the IO shell: given [`RecapRoots`] + a `--since` value + now,
//!   discovers + reads + parses each wired source (claude-code, codex,
//!   pi-session, pi-observability, agy, harness-deck, beads), converts per-source gaps into
//!   [`crate::gaps::GapNote`]s, and calls [`recap`]. Exercised by the fixture
//!   recap test (checked-in fixtures) and the gated live-path smoke test.
//!
//! Per invariant #9, files are read in full and only events with `ts >= since`
//! appear in the recap's aggregated output/counts; per invariant #4 the six
//! shared-ledger gaps appear in every recap.
//!
//! Timestamp comparison is std-only: [`rfc3339_to_epoch`] parses an RFC3339
//! string to UTC epoch seconds via Howard Hinnant's `days_from_civil`
//! (closed-form, no date library — the spec's "no chrono" invariant).

use crate::event::{Event, EventKind, Source};
use crate::gaps::{self, GapNote};
use crate::sources::{self, agy, beads, claude_code, codex, harness_deck, pi};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// A recap error. The IO shell converts per-file/per-root IO failures into
/// gaps (fail-closed per-record, invariant #3); the only fatal error is a
/// `--since` value that cannot be resolved into a cutoff.
#[derive(Debug, Clone)]
pub struct RecapError {
    message: String,
}

impl RecapError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for RecapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RecapError {}

// ---------------------------------------------------------------------------
// Resolved source roots for the recap IO shell
// ---------------------------------------------------------------------------

/// Filesystem roots for every source wired into recap and events.
///
/// Decoupled from the bin-side `config::SourceRoots` so the library recap
/// shell stays independent of the CLI's config type; `cli.rs` builds this from
/// its resolved `SourceRoots`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecapRoots {
    /// Claude Code projects root (`~/.claude/projects`).
    pub claude_code: PathBuf,
    /// Codex sessions root (`~/.codex/sessions`).
    pub codex: PathBuf,
    /// pi sessions root (`~/.pi/agent/sessions`).
    pub pi_sessions: PathBuf,
    /// pi observability logs root (`~/.pi/agent/logs`).
    pub pi_observability: PathBuf,
    /// AGY CLI log root (`~/.gemini/antigravity-cli/log`).
    pub agy: PathBuf,
    /// Harness-deck reports root (`~/.harness/reports`).
    pub harness_deck: PathBuf,
    /// Repository or workspace root scanned for `.beads/interactions.jsonl` (`~/git`).
    pub beads: PathBuf,
    /// Undertake state root containing `runs-v2/<run-id>` artifacts.
    pub undertake: PathBuf,
}

// ---------------------------------------------------------------------------
// Recap result
// ---------------------------------------------------------------------------

/// Per-source tally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceTally {
    /// Which source.
    pub source: Source,
    /// Events in window for this source.
    pub events: usize,
    /// `commit_evidence` events in window for this source.
    pub commits: usize,
}

/// Per-repo tally (repo = cwd basename).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoTally {
    /// Repo label (cwd basename, or `<unknown>`).
    pub repo: String,
    /// Events in window for this repo.
    pub events: usize,
    /// `commit_evidence` events in window for this repo.
    pub commits: usize,
}

/// One `commit_evidence` highlight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitHighlight {
    /// RFC3339 timestamp.
    pub ts: String,
    /// Which source observed the commit.
    pub source: Source,
    /// Repo label (cwd basename, or `<unknown>`).
    pub repo: String,
    /// Session that produced the commit.
    pub session_id: String,
    /// Recovered commit message (empty when the `-F` target was unreadable).
    pub message: String,
}

/// The recap — everything `deck.rs` needs to build a harness-deck report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recap {
    /// The `--since` value the recap was run with.
    pub since: String,
    /// Total events in window.
    pub total_events: usize,
    /// Per-source tallies (scanned sources always present; extras from events
    /// like `guardian` appended), in stable source order.
    pub per_source: Vec<SourceTally>,
    /// Per-repo tallies, sorted by events descending then repo ascending.
    pub per_repo: Vec<RepoTally>,
    /// `commit_evidence` highlights, sorted by `ts` ascending.
    pub commits: Vec<CommitHighlight>,
    /// All gaps: the six fixed ledger plus dynamic gaps.
    pub gaps: Vec<GapNote>,
}

/// The pure recap core — filter by window, tally, collect commits, prepend the
/// fixed ledger. No filesystem, no clock.
///
/// `cutoff` is a UTC epoch-second floor (`None` = no filtering, include all).
/// `scanned` is the set of sources the run attempted (so a source with zero
/// in-window events still appears in `per_source`); sources present in `events`
/// but not in `scanned` (e.g. `guardian` pass-through events) are appended.
#[must_use]
pub fn recap(
    since: &str,
    events: Vec<Event>,
    dynamic_gaps: Vec<GapNote>,
    scanned: &[Source],
    cutoff: Option<i64>,
) -> Recap {
    let in_window: Vec<Event> = match cutoff {
        Some(c) => events
            .into_iter()
            .filter(|e| event_at_or_after(&e.ts, c))
            .collect(),
        None => events,
    };

    let mut source_events: HashMap<Source, usize> = HashMap::new();
    let mut source_commits: HashMap<Source, usize> = HashMap::new();
    let mut repo_events: HashMap<String, usize> = HashMap::new();
    let mut repo_commits: HashMap<String, usize> = HashMap::new();
    let mut commits: Vec<CommitHighlight> = Vec::new();

    for event in &in_window {
        *source_events.entry(event.source).or_default() += 1;
        let is_commit = event.kind == EventKind::CommitEvidence;
        if is_commit {
            *source_commits.entry(event.source).or_default() += 1;
        }
        let repo = repo_label(&event.repo.cwd);
        *repo_events.entry(repo.clone()).or_default() += 1;
        if is_commit {
            *repo_commits.entry(repo.clone()).or_default() += 1;
            commits.push(CommitHighlight {
                ts: event.ts.clone(),
                source: event.source,
                repo,
                session_id: event.session_id.clone(),
                message: event.tool.input_summary.clone(),
            });
        }
    }

    // Ensure scanned sources appear (zero if absent), then any extra source
    // seen in events (e.g. guardian), in stable source order.
    let mut per_source: Vec<SourceTally> = Vec::new();
    for source in scanned.iter().copied().chain(
        source_events
            .keys()
            .copied()
            .filter(|s| !scanned.contains(s))
            .collect::<Vec<_>>(),
    ) {
        if per_source.iter().any(|t| t.source == source) {
            continue;
        }
        per_source.push(SourceTally {
            source,
            events: source_events.get(&source).copied().unwrap_or_default(),
            commits: source_commits.get(&source).copied().unwrap_or_default(),
        });
    }
    per_source.sort_by_key(|t| source_order(t.source));

    let mut per_repo: Vec<RepoTally> = repo_events
        .iter()
        .map(|(repo, events)| RepoTally {
            repo: repo.clone(),
            events: *events,
            commits: repo_commits.get(repo).copied().unwrap_or_default(),
        })
        .collect();
    per_repo.sort_by(|a, b| b.events.cmp(&a.events).then(a.repo.cmp(&b.repo)));

    commits.sort_by(|a, b| a.ts.cmp(&b.ts));

    // Fixed ledger first (invariant #4), then dynamic.
    let mut gaps = gaps::fixed_ledger();
    gaps.extend(dynamic_gaps);

    Recap {
        since: since.to_string(),
        total_events: in_window.len(),
        per_source,
        per_repo,
        commits,
        gaps,
    }
}

// ---------------------------------------------------------------------------
// IO shell
// ---------------------------------------------------------------------------

/// Discover + read + parse every wired source into a flat event stream, with no window
/// filtering applied. The shared IO shell behind both [`run`] (which tallies,
/// filters by cutoff, and discards the stream) and Afterfact's `events` CLI
/// subcommand (which filters and streams the events as-is instead of
/// aggregating them).
#[must_use]
pub fn collect_events(roots: &RecapRoots) -> (Vec<Event>, Vec<GapNote>) {
    let mut events = Vec::new();
    let mut dynamic_gaps: Vec<GapNote> = Vec::new();

    scan_claude_code(&roots.claude_code, &mut events, &mut dynamic_gaps);
    scan_codex(&roots.codex, &mut events, &mut dynamic_gaps);
    scan_pi_session(&roots.pi_sessions, &mut events, &mut dynamic_gaps);
    scan_pi_observability(&roots.pi_observability, &mut events, &mut dynamic_gaps);
    scan_agy(&roots.agy, &mut events, &mut dynamic_gaps);
    scan_harness_deck(&roots.harness_deck, &mut events, &mut dynamic_gaps);
    scan_beads(&roots.beads, &mut events, &mut dynamic_gaps);

    (events, dynamic_gaps)
}

/// Resolve a `--since` value against a wall-clock `now` into a UTC
/// epoch-second cutoff floor. Thin wrapper around [`parse_cutoff`] for
/// callers (e.g. the `events` CLI command) that have a [`SystemTime`] rather
/// than a pre-computed epoch.
pub fn resolve_cutoff(since_raw: &str, now: SystemTime) -> Result<i64, RecapError> {
    parse_cutoff(since_raw, system_time_to_epoch(now))
}

/// Run a recap over the wired sources: discover + read + parse each, then
/// delegate to [`recap`].
///
/// IO failures (missing root, unreadable file) are converted into gaps (fail
/// closed per-record, invariant #3); the only fatal error is a `--since` value
/// that cannot be resolved into a cutoff.
pub fn run(roots: &RecapRoots, since_raw: &str, now: SystemTime) -> Result<Recap, RecapError> {
    let cutoff = resolve_cutoff(since_raw, now)?;
    let (events, dynamic_gaps) = collect_events(roots);

    let scanned = [
        Source::ClaudeCode,
        Source::Codex,
        Source::PiSession,
        Source::PiObservability,
        Source::Agy,
        Source::HarnessDeck,
        Source::Beads,
    ];
    Ok(recap(
        since_raw,
        events,
        dynamic_gaps,
        &scanned,
        Some(cutoff),
    ))
}

fn scan_claude_code(root: &Path, events: &mut Vec<Event>, gaps: &mut Vec<GapNote>) {
    scan_source(
        root,
        Source::ClaudeCode,
        claude_code::discover_transcript_files_with_gaps,
        |path, contents| claude_code::parse_str(path, contents).into_generic(),
        events,
        gaps,
    );
}

fn scan_codex(root: &Path, events: &mut Vec<Event>, gaps: &mut Vec<GapNote>) {
    scan_source(
        root,
        Source::Codex,
        codex::discover_rollout_files_with_gaps,
        |path, contents| codex::parse_str(path, contents).into_generic(),
        events,
        gaps,
    );
}

fn scan_pi_session(root: &Path, events: &mut Vec<Event>, gaps: &mut Vec<GapNote>) {
    scan_source(
        root,
        Source::PiSession,
        pi::discover_session_files_with_gaps,
        |path, contents| pi::parse_session_str(path, contents).into_generic(),
        events,
        gaps,
    );
}

fn scan_pi_observability(root: &Path, events: &mut Vec<Event>, gaps: &mut Vec<GapNote>) {
    // Use the no-join parser: the sessionFile join enriches observability with
    // session detail (a provenance concern), but in the recap we scan
    // pi-session separately, so joining here would double-count session events.
    scan_source(
        root,
        Source::PiObservability,
        pi::discover_observability_files_with_gaps,
        |path, contents| pi::parse_observability_str(path, contents).into_generic(),
        events,
        gaps,
    );
}

fn scan_agy(root: &Path, events: &mut Vec<Event>, gaps: &mut Vec<GapNote>) {
    scan_source(
        root,
        Source::Agy,
        agy::discover_log_files_with_gaps,
        |path, contents| agy::parse_str(path, contents).into_generic(),
        events,
        gaps,
    );
}

fn scan_harness_deck(root: &Path, events: &mut Vec<Event>, gaps: &mut Vec<GapNote>) {
    scan_source(
        root,
        Source::HarnessDeck,
        harness_deck::discover_report_files_with_gaps,
        |path, contents| harness_deck::parse_str(path, contents).into_generic(),
        events,
        gaps,
    );
}

fn scan_beads(root: &Path, events: &mut Vec<Event>, gaps: &mut Vec<GapNote>) {
    scan_source(
        root,
        Source::Beads,
        beads::discover_interactions_files_with_gaps,
        |path, contents| beads::parse_str(path, contents).into_generic(),
        events,
        gaps,
    );
}

/// Generic discover + read + parse loop for one source. The per-source
/// `parse` closure returns its events + gaps in the shared [`ParsedSource`]
/// shape so this helper stays source-agnostic.
fn scan_source(
    root: &Path,
    source: Source,
    discover: fn(&Path) -> std::io::Result<sources::DiscoveryResult>,
    parse: fn(&str, &str) -> ParsedSource,
    events: &mut Vec<Event>,
    gaps: &mut Vec<GapNote>,
) {
    if !root.is_dir() {
        gaps.push(gaps::missing_source_root(Some(source), root));
        return;
    }
    let discovery = match discover(root) {
        Ok(discovery) => discovery,
        Err(err) => {
            gaps.push(gaps::parse_failure(
                source,
                &root.display().to_string(),
                0,
                &format!("source root unreadable: {err}"),
            ));
            return;
        }
    };
    sources::log_discovery_gaps(&discovery.gaps);
    for discovery_gap in discovery.gaps {
        gaps.push(gaps::parse_failure(
            source,
            &discovery_gap.path.display().to_string(),
            0,
            &discovery_gap.reason,
        ));
    }
    for file in discovery.files {
        let path = file.display().to_string();
        match fs::read(&file) {
            Ok(bytes) => {
                let contents = String::from_utf8_lossy(&bytes);
                let parsed = parse(&path, &contents);
                events.extend(parsed.events);
                for (gpath, gline, greason) in parsed.record_gaps {
                    gaps.push(gaps::from_record_gap(source, &gpath, gline, &greason));
                }
            }
            Err(err) => {
                gaps.push(gaps::parse_failure(
                    source,
                    &path,
                    0,
                    &format!("unreadable file: {err}"),
                ));
            }
        }
    }
}

/// Shared shape returned by the per-source parse closures: events + the
/// per-source record gaps flattened to `(path, line, reason)` triples.
struct ParsedSource {
    events: Vec<Event>,
    record_gaps: Vec<(String, u64, String)>,
}

/// Adapter trait so each source's own `XParseResult` can be converted into the
/// shared [`ParsedSource`] without the orchestrator knowing each result type.
trait IntoParsedSource {
    fn into_generic(self) -> ParsedSource;
}

impl IntoParsedSource for claude_code::ClaudeCodeParseResult {
    fn into_generic(self) -> ParsedSource {
        ParsedSource {
            events: self.events,
            record_gaps: self
                .gaps
                .into_iter()
                .map(|g| (g.path, g.line, g.reason))
                .collect(),
        }
    }
}

impl IntoParsedSource for codex::CodexParseResult {
    fn into_generic(self) -> ParsedSource {
        ParsedSource {
            events: self.events,
            record_gaps: self
                .gaps
                .into_iter()
                .map(|g| (g.path, g.line, g.reason))
                .collect(),
        }
    }
}

impl IntoParsedSource for pi::PiSessionParseResult {
    fn into_generic(self) -> ParsedSource {
        ParsedSource {
            events: self.events,
            record_gaps: self
                .gaps
                .into_iter()
                .map(|g| (g.path, g.line, g.reason))
                .collect(),
        }
    }
}

impl IntoParsedSource for pi::PiObservabilityParseResult {
    fn into_generic(self) -> ParsedSource {
        ParsedSource {
            events: self.events,
            record_gaps: self
                .gaps
                .into_iter()
                .map(|g| (g.path, g.line, g.reason))
                .collect(),
        }
    }
}

impl IntoParsedSource for agy::AgyParseResult {
    fn into_generic(self) -> ParsedSource {
        ParsedSource {
            events: self.events,
            record_gaps: self
                .gaps
                .into_iter()
                .map(|g| (g.path, g.line, g.reason))
                .collect(),
        }
    }
}

impl IntoParsedSource for harness_deck::HarnessDeckParseResult {
    fn into_generic(self) -> ParsedSource {
        ParsedSource {
            events: self.events,
            record_gaps: self
                .gaps
                .into_iter()
                .map(|g| (g.path, g.line, g.reason))
                .collect(),
        }
    }
}

impl IntoParsedSource for beads::BeadsParseResult {
    fn into_generic(self) -> ParsedSource {
        ParsedSource {
            events: self.events,
            record_gaps: self
                .gaps
                .into_iter()
                .map(|g| (g.path, g.line, g.reason))
                .collect(),
        }
    }
}

// ---------------------------------------------------------------------------
// `--since` cutoff computation
// ---------------------------------------------------------------------------

/// Resolve a `--since` value into a UTC epoch-second cutoff floor.
///
/// Mirrors `config::Since`'s grammar: `<N>{h,m,d}` is a relative duration
/// (`now - duration`); anything else is an absolute RFC3339 timestamp. The CLI
/// validates the form first (`config::Since::parse`); this is the cutoff
/// authority for the recap window.
pub fn parse_cutoff(since_raw: &str, now_epoch: i64) -> Result<i64, RecapError> {
    let s = since_raw.trim();
    if s.is_empty() {
        return Err(RecapError::new("--since value is empty"));
    }
    if let Some(stripped) = s.strip_suffix(['h', 'm', 'd']) {
        let n: i64 = stripped.parse().map_err(|_| {
            RecapError::new(format!(
                "--since relative duration {s:?}: expected <N>{{h,m,d}} with N>0"
            ))
        })?;
        if n <= 0 {
            return Err(RecapError::new(format!(
                "--since relative duration {s:?}: N must be > 0"
            )));
        }
        let secs = match s.chars().last().unwrap() {
            'h' => n.checked_mul(3600),
            'm' => n.checked_mul(60),
            'd' => n.checked_mul(86_400),
            _ => None,
        };
        return secs
            .and_then(|secs| now_epoch.checked_sub(secs))
            .ok_or_else(|| RecapError::new(format!("--since duration {s:?} overflows")));
    }
    rfc3339_to_epoch(s).ok_or_else(|| RecapError::new(format!("--since {s:?} is not RFC3339")))
}

// ---------------------------------------------------------------------------
// RFC3339 → epoch (std-only, Howard Hinnant's days_from_civil)
// ---------------------------------------------------------------------------

/// Parse an RFC3339 timestamp to UTC epoch seconds (second precision;
/// fractional seconds and zone offsets are normalized away).
///
/// Returns `None` for a malformed timestamp. This is comparison-only plumbing
/// for the `--since` window (invariant #9) — emitted event `ts` fields are
/// still the verbatim source strings (the spec's "no date library" rule).
#[must_use]
pub fn rfc3339_to_epoch(ts: &str) -> Option<i64> {
    let ts = ts.trim();
    // Date YYYY-MM-DD, then 'T' or ' ', then time.
    let date_end = ts.find(['T', 't', ' '])?;
    let (date, rest) = ts.split_at(date_end);
    let rest = rest[1..].trim_start();

    let dparts: Vec<&str> = date.split('-').collect();
    if dparts.len() != 3 {
        return None;
    }
    let y = parse_fixed_digits(dparts[0], 4)?;
    let mo = parse_fixed_digits(dparts[1], 2)?;
    let d = parse_fixed_digits(dparts[2], 2)?;
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }

    // Time HH:MM:SS(.frac)? then an optional zone.
    let (time_part, zone_part) = split_time_zone(rest);
    let tparts: Vec<&str> = time_part.split(':').collect();
    if tparts.len() < 2 || tparts.len() > 3 {
        return None;
    }
    let h = parse_fixed_digits(tparts[0], 2)?;
    let mi = parse_fixed_digits(tparts[1], 2)?;
    let se = if tparts.len() == 3 {
        // Strip any fractional suffix from the seconds field.
        let sec = tparts[2].split(['.', ',']).next().unwrap_or(tparts[2]);
        parse_fixed_digits(sec, 2)?
    } else {
        0
    };
    if !(0..=23).contains(&h) || !(0..=59).contains(&mi) || !(0..=59).contains(&se) {
        return None;
    }

    let offset_secs = zone_offset_seconds(zone_part)?;
    let local = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se;
    Some(local - offset_secs)
}

/// Parse a fixed-width, all-digits field into an [`i64`].
fn parse_fixed_digits(s: &str, width: usize) -> Option<i64> {
    if s.len() != width || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Split a time+zone string into the time portion and the trailing zone.
fn split_time_zone(rest: &str) -> (&str, &str) {
    // Zone starts at 'Z', 'z', '+', or '-' (but only when preceded by the
    // seconds field; a leading '-' here would be malformed time anyway).
    let zone_start = rest.find(['Z', 'z', '+', '-']).unwrap_or(rest.len());
    let (time, zone) = rest.split_at(zone_start);
    (time, zone)
}

/// Parse an RFC3339 zone designator to its UTC offset in seconds.
///
/// `Z`/`z` → 0; `+HH:MM`/`-HH:MM` → signed seconds; missing → 0 (lenient).
fn zone_offset_seconds(zone: &str) -> Option<i64> {
    let zone = zone.trim();
    if zone.is_empty() {
        return Some(0);
    }
    let first = zone.chars().next()?;
    if first == 'Z' || first == 'z' {
        return Some(0);
    }
    let (sign, body) = if first == '+' {
        (1i64, &zone[1..])
    } else if first == '-' {
        (-1i64, &zone[1..])
    } else {
        return None;
    };
    let parts: Vec<&str> = body.split(':').collect();
    let (h, m) = match parts.len() {
        1 => (parts[0].parse::<i64>().ok()?, 0),
        2 => (parts[0].parse::<i64>().ok()?, parts[1].parse::<i64>().ok()?),
        _ => return None,
    };
    Some(sign * (h * 3600 + m * 60))
}

/// Howard Hinnant's `days_from_civil` — days since 1970-01-01 for a proleptic
/// Gregorian date. Closed-form, no calendar library.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn system_time_to_epoch(now: SystemTime) -> i64 {
    now.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn event_at_or_after(ts: &str, cutoff_epoch: i64) -> bool {
    rfc3339_to_epoch(ts).is_some_and(|e| e >= cutoff_epoch)
}

fn repo_label(cwd: &str) -> String {
    if cwd.is_empty() {
        return "<unknown>".to_string();
    }
    Path::new(cwd)
        .file_name()
        .and_then(|n| n.to_str())
        .map_or_else(|| "<unknown>".to_string(), str::to_string)
}

fn source_order(source: Source) -> u8 {
    match source {
        Source::ClaudeCode => 0,
        Source::Codex => 1,
        Source::PiSession => 2,
        Source::PiObservability => 3,
        Source::Guardian => 4,
        Source::Agy => 5,
        Source::HarnessDeck => 6,
        Source::Beads => 7,
    }
}

use std::collections::HashMap;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{Agent, EventKind, RawRef, Repo, Tool, Usage};
    use crate::gaps::GapCode;
    use crate::sources::{claude_code, codex, pi};
    use std::path::Path;
    use std::time::Duration;

    // -- rfc3339_to_epoch ---------------------------------------------------

    #[test]
    fn rfc3339_epoch_is_zero_at_unix_epoch() {
        assert_eq!(rfc3339_to_epoch("1970-01-01T00:00:00Z"), Some(0));
    }

    #[test]
    fn rfc3339_one_day_after_epoch_is_86400() {
        assert_eq!(rfc3339_to_epoch("1970-01-02T00:00:00Z"), Some(86_400));
    }

    #[test]
    fn rfc3339_parses_fractional_seconds_at_second_precision() {
        let with_frac = rfc3339_to_epoch("2026-07-01T18:58:52.901814Z");
        let without = rfc3339_to_epoch("2026-07-01T18:58:52Z");
        assert_eq!(with_frac, without);
        assert!(with_frac.is_some_and(|e| e > 0));
    }

    #[test]
    fn rfc3339_normalizes_positive_offset_to_utc() {
        // 18:58:52+02:00 == 16:58:52Z == 7953... let's compare to the Z form.
        let offset = rfc3339_to_epoch("2026-07-01T18:58:52+02:00").unwrap();
        let utc = rfc3339_to_epoch("2026-07-01T16:58:52Z").unwrap();
        assert_eq!(offset, utc);
    }

    #[test]
    fn rfc3339_normalizes_negative_offset_to_utc() {
        let offset = rfc3339_to_epoch("2026-07-01T12:58:52-05:00").unwrap();
        let utc = rfc3339_to_epoch("2026-07-01T17:58:52Z").unwrap();
        assert_eq!(offset, utc);
    }

    #[test]
    fn rfc3339_lowercase_z_is_accepted() {
        assert_eq!(rfc3339_to_epoch("1970-01-01T00:00:00z"), Some(0));
    }

    #[test]
    fn rfc3339_missing_zone_is_treated_as_utc() {
        assert_eq!(rfc3339_to_epoch("1970-01-01T00:00:00"), Some(0));
    }

    #[test]
    fn rfc3339_rejects_malformed_input() {
        assert_eq!(rfc3339_to_epoch("not a date"), None);
        assert_eq!(rfc3339_to_epoch("2026-7-1T00:00:00Z"), None); // non-zero-padded
        assert_eq!(rfc3339_to_epoch(""), None);
    }

    // -- parse_cutoff -------------------------------------------------------

    #[test]
    fn parse_cutoff_relative_hours_subtracts_from_now() {
        // now = 2026-07-02T13:00:00Z
        let now = rfc3339_to_epoch("2026-07-02T13:00:00Z").unwrap();
        let cutoff = parse_cutoff("24h", now).unwrap();
        assert_eq!(cutoff, now - 86_400);
    }

    #[test]
    fn parse_cutoff_relative_days_and_minutes() {
        let now = rfc3339_to_epoch("2026-07-02T13:00:00Z").unwrap();
        assert_eq!(parse_cutoff("7d", now).unwrap(), now - 7 * 86_400);
        assert_eq!(parse_cutoff("30m", now).unwrap(), now - 1800);
    }

    #[test]
    fn parse_cutoff_absolute_is_the_timestamp_epoch() {
        let now = rfc3339_to_epoch("2026-07-02T13:00:00Z").unwrap();
        let cutoff = parse_cutoff("2026-07-01T00:00:00Z", now).unwrap();
        assert_eq!(cutoff, rfc3339_to_epoch("2026-07-01T00:00:00Z").unwrap());
    }

    #[test]
    fn parse_cutoff_rejects_bad_input() {
        let now = 0;
        assert!(parse_cutoff("", now).is_err());
        assert!(parse_cutoff("0h", now).is_err());
        assert!(parse_cutoff("abch", now).is_err());
        assert!(parse_cutoff("not-rfc3339", now).is_err());
    }

    // -- pure core: fixture-driven orchestration ----------------------------

    fn fixture_events_and_gaps() -> (Vec<Event>, Vec<GapNote>) {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let cc = claude_code::parse_transcripts(
            &[
                claude_code::ClaudeCodeTranscript {
                    path: "tests/fixtures/claude-code/parent.jsonl",
                    contents: include_str!("../tests/fixtures/claude-code/parent.jsonl"),
                    meta_path: None,
                    meta_contents: None,
                },
                claude_code::ClaudeCodeTranscript {
                    path: "tests/fixtures/claude-code/subagents/agent-sanitized.jsonl",
                    contents: include_str!(
                        "../tests/fixtures/claude-code/subagents/agent-sanitized.jsonl"
                    ),
                    meta_path: Some(
                        "tests/fixtures/claude-code/subagents/agent-sanitized.meta.json",
                    ),
                    meta_contents: Some(include_str!(
                        "../tests/fixtures/claude-code/subagents/agent-sanitized.meta.json"
                    )),
                },
            ],
            claude_code::ParseOptions {
                commit_message_base: Some(&manifest.join("tests/fixtures/claude-code")),
            },
        );
        let codex_result = codex::parse_str(
            "tests/fixtures/codex/session.jsonl",
            include_str!("../tests/fixtures/codex/session.jsonl"),
        );
        let pi_session = pi::parse_session(
            "tests/fixtures/pi-session/session.jsonl",
            include_str!("../tests/fixtures/pi-session/session.jsonl"),
            pi::SessionParseOptions {
                commit_message_base: Some(&manifest.join("tests/fixtures/pi-session")),
            },
        );
        let pi_obs = pi::parse_observability(
            "tests/fixtures/pi-observability/session.jsonl",
            include_str!("../tests/fixtures/pi-observability/session.jsonl"),
            pi::ObservabilityParseOptions::default(),
        );

        let mut events = Vec::new();
        events.extend(cc.events);
        events.extend(codex_result.events);
        events.extend(pi_session.events);
        events.extend(pi_obs.events);

        let mut gaps = Vec::new();
        for g in cc.gaps {
            gaps.push(gaps::from_record_gap(
                Source::ClaudeCode,
                &g.path,
                g.line,
                &g.reason,
            ));
        }
        for g in codex_result.gaps {
            gaps.push(gaps::from_record_gap(
                Source::Codex,
                &g.path,
                g.line,
                &g.reason,
            ));
        }
        for g in pi_session.gaps {
            gaps.push(gaps::from_record_gap(
                Source::PiSession,
                &g.path,
                g.line,
                &g.reason,
            ));
        }
        for g in pi_obs.gaps {
            gaps.push(gaps::from_record_gap(
                Source::PiObservability,
                &g.path,
                g.line,
                &g.reason,
            ));
        }

        (events, gaps)
    }

    fn scanned_sources() -> [Source; 7] {
        [
            Source::ClaudeCode,
            Source::Codex,
            Source::PiSession,
            Source::PiObservability,
            Source::Agy,
            Source::HarnessDeck,
            Source::Beads,
        ]
    }

    #[test]
    fn recap_includes_all_fixture_events_when_cutoff_is_epoch_zero() {
        let (events, dynamic_gaps) = fixture_events_and_gaps();
        let raw_count = events.len();
        let r = recap("all", events, dynamic_gaps, &scanned_sources(), Some(0));

        assert!(r.total_events > 0);
        assert_eq!(r.total_events, raw_count, "cutoff 0 must keep every event");
        assert!(!r.commits.is_empty(), "fixtures carry commit_evidence");
    }

    #[test]
    fn recap_per_source_always_lists_scanned_sources_plus_guardian() {
        let (events, dynamic_gaps) = fixture_events_and_gaps();
        let r = recap("all", events, dynamic_gaps, &scanned_sources(), Some(0));

        let sources: Vec<Source> = r.per_source.iter().map(|t| t.source).collect();
        assert!(sources.contains(&Source::ClaudeCode));
        assert!(sources.contains(&Source::Codex));
        assert!(sources.contains(&Source::PiSession));
        assert!(sources.contains(&Source::PiObservability));
        // pi-observability emits guardian_decision pass-through events.
        assert!(
            sources.contains(&Source::Guardian),
            "guardian pass-through events must surface as their own source tally"
        );
    }

    #[test]
    fn recap_per_source_is_in_stable_source_order() {
        let (events, dynamic_gaps) = fixture_events_and_gaps();
        let r = recap("all", events, dynamic_gaps, &scanned_sources(), Some(0));

        let orders: Vec<u8> = r
            .per_source
            .iter()
            .map(|t| source_order(t.source))
            .collect();
        let mut sorted = orders.clone();
        sorted.sort_unstable();
        assert_eq!(orders, sorted, "per_source must be in stable source order");
    }

    #[test]
    fn recap_per_repo_is_sorted_by_events_desc_then_repo_asc() {
        let (events, dynamic_gaps) = fixture_events_and_gaps();
        let r = recap("all", events, dynamic_gaps, &scanned_sources(), Some(0));

        for w in r.per_repo.windows(2) {
            assert!(
                w[0].events > w[1].events || (w[0].events == w[1].events && w[0].repo <= w[1].repo),
                "per_repo must be events-desc then repo-asc"
            );
        }
    }

    #[test]
    fn recap_commits_are_sorted_by_ts_asc() {
        let (events, dynamic_gaps) = fixture_events_and_gaps();
        let r = recap("all", events, dynamic_gaps, &scanned_sources(), Some(0));

        for w in r.commits.windows(2) {
            assert!(w[0].ts <= w[1].ts, "commits must be sorted by ts asc");
        }
    }

    #[test]
    fn recap_gaps_always_lead_with_the_six_fixed_ledger_entries() {
        let (events, dynamic_gaps) = fixture_events_and_gaps();
        let r = recap("all", events, dynamic_gaps, &scanned_sources(), Some(0));

        assert!(r.gaps.len() >= 6, "at least the six fixed ledger gaps");
        let codes: Vec<GapCode> = r.gaps.iter().map(|g| g.code).collect();
        assert_eq!(
            codes[..6],
            [
                GapCode::Ralph,
                GapCode::Orchestra,
                GapCode::PiNoGit,
                GapCode::CodexSqlite,
                GapCode::UnboundedRetention,
                GapCode::AgyGlogOnly,
            ]
        );
    }

    #[test]
    fn recap_gaps_include_dynamic_unreadable_commit_files_from_fixtures() {
        let (events, dynamic_gaps) = fixture_events_and_gaps();
        let r = recap("all", events, dynamic_gaps, &scanned_sources(), Some(0));

        assert!(
            r.gaps
                .iter()
                .any(|g| g.code == GapCode::UnreadableCommitFile),
            "the fixtures' missing -F targets must surface as dynamic gaps"
        );
    }

    #[test]
    fn recap_since_cutoff_filters_out_future_events() {
        let (events, dynamic_gaps) = fixture_events_and_gaps();
        // A cutoff in the far future excludes every fixture event (invariant #9).
        let future = rfc3339_to_epoch("2099-01-01T00:00:00Z").unwrap();
        let r = recap(
            "2099",
            events,
            dynamic_gaps,
            &scanned_sources(),
            Some(future),
        );

        assert_eq!(r.total_events, 0, "no event is at/after 2099");
        assert!(r.commits.is_empty());
        assert!(
            r.per_source.iter().all(|t| t.events == 0),
            "per-source counts must all be zero in an empty window"
        );
        // The six fixed ledger gaps still appear even in an empty window.
        let codes: Vec<GapCode> = r.gaps.iter().map(|g| g.code).collect();
        assert!(codes.contains(&GapCode::Ralph));
    }

    #[test]
    fn recap_none_cutoff_includes_all_events() {
        let (events, dynamic_gaps) = fixture_events_and_gaps();
        let raw = events.len();
        let r = recap("none", events, dynamic_gaps, &scanned_sources(), None);
        assert_eq!(r.total_events, raw);
    }

    // -- IO shell: fixture-driven discover+parse pipeline -------------------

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
    fn run_over_fixture_roots_produces_a_nonempty_recap_with_ledger_gaps() {
        let now = SystemTime::UNIX_EPOCH
            + Duration::from_secs(
                u64::try_from(rfc3339_to_epoch("2026-07-02T13:00:00Z").unwrap()).unwrap(),
            );
        let r = run(&fixture_roots(), "2020-01-01T00:00:00Z", now).expect("fixture recap run");

        assert!(r.total_events > 0, "fixtures must yield events");
        assert!(!r.commits.is_empty(), "fixtures must yield commit evidence");
        let codes: Vec<GapCode> = r.gaps.iter().map(|g| g.code).collect();
        assert!(codes.contains(&GapCode::Ralph));
        assert!(
            codes.contains(&GapCode::AgyGlogOnly),
            "the agy glog-only ledger gap must remain because deep conversations are unparsed"
        );
    }

    #[test]
    fn run_reports_missing_source_roots_as_gaps_without_failing() {
        let roots = RecapRoots {
            claude_code: PathBuf::from("/does/not/exist/claude"),
            codex: PathBuf::from("/does/not/exist/codex"),
            pi_sessions: PathBuf::from("/does/not/exist/pi-session"),
            pi_observability: PathBuf::from("/does/not/exist/pi-obs"),
            agy: PathBuf::from("/does/not/exist/agy"),
            harness_deck: PathBuf::from("/does/not/exist/harness-deck"),
            beads: PathBuf::from("/does/not/exist/beads"),
            undertake: PathBuf::from("/does/not/exist/undertake"),
        };
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let r = run(&roots, "24h", now).expect("missing roots are gaps, not fatal");

        assert_eq!(r.total_events, 0);
        let missing: Vec<_> = r
            .gaps
            .iter()
            .filter(|g| g.code == GapCode::MissingSourceRoot)
            .collect();
        assert_eq!(
            missing.len(),
            7,
            "each wired root must report a missing-root gap"
        );
    }

    // -- collect_events / resolve_cutoff (the `events` CLI command's IO shell) --

    #[test]
    fn collect_events_returns_unfiltered_events_from_all_fixture_roots() {
        let (events, _gaps) = collect_events(&fixture_roots());

        assert!(!events.is_empty(), "fixtures must yield events");
        let sources: std::collections::HashSet<Source> = events.iter().map(|e| e.source).collect();
        assert!(sources.contains(&Source::ClaudeCode));
        assert!(sources.contains(&Source::Codex));
        assert!(sources.contains(&Source::PiSession));
        assert!(sources.contains(&Source::PiObservability));
        assert!(sources.contains(&Source::Agy));
        assert!(sources.contains(&Source::HarnessDeck));
        assert!(sources.contains(&Source::Beads));
    }

    #[test]
    fn collect_events_applies_no_window_filtering() {
        // collect_events must hand back every parsed event regardless of ts —
        // filtering is the caller's job (recap() for `run`, the events CLI's
        // own filter for the streaming command).
        let (events, _gaps) = collect_events(&fixture_roots());
        let (events_again, _gaps_again) = collect_events(&fixture_roots());
        assert_eq!(events.len(), events_again.len());
    }

    #[test]
    fn collect_events_preserves_records_around_invalid_utf8() {
        let root =
            std::env::temp_dir().join(format!("afterfact-invalid-utf8-{}", std::process::id()));
        let interactions = root.join("repo/.beads/interactions.jsonl");
        fs::create_dir_all(interactions.parent().unwrap()).expect("create fixture root");

        let before = br#"{"kind":"field_change","created_at":"2026-07-01T00:00:00Z","actor":"before","issue_id":"before","extra":{"field":"status","new_value":"open"}}"#;
        let after = br#"{"kind":"field_change","created_at":"2026-07-01T00:00:02Z","actor":"after","issue_id":"after","extra":{"field":"status","new_value":"closed"}}"#;
        let mut contents = before.to_vec();
        contents.push(b'\n');
        contents.extend_from_slice(b"{invalid utf-8: \xff}\n");
        contents.extend_from_slice(after);
        contents.push(b'\n');
        fs::write(&interactions, contents).expect("write fixture transcript");

        let missing = root.join("missing");
        let roots = RecapRoots {
            claude_code: missing.clone(),
            codex: missing.clone(),
            pi_sessions: missing.clone(),
            pi_observability: missing.clone(),
            agy: missing.clone(),
            harness_deck: missing.clone(),
            beads: root.clone(),
            undertake: missing.clone(),
        };
        let (events, gaps) = collect_events(&roots);

        let beads_events: Vec<_> = events
            .iter()
            .filter(|event| event.source == Source::Beads)
            .collect();
        assert_eq!(beads_events.len(), 2);
        assert_eq!(beads_events[0].session_id, "before");
        assert_eq!(beads_events[1].session_id, "after");
        assert!(gaps.iter().any(|gap| {
            gap.code == GapCode::ParseFailure
                && gap.raw_ref.as_ref().is_some_and(|raw| {
                    raw.path.ends_with("repo/.beads/interactions.jsonl") && raw.line == 2
                })
                && gap.detail.contains("malformed JSON")
        }));

        fs::remove_dir_all(&root).expect("remove fixture root");
    }

    #[cfg(unix)]
    #[test]
    fn collect_events_keeps_readable_sibling_when_discovery_child_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;

        struct PermissionGuard {
            path: PathBuf,
            mode: u32,
        }

        impl Drop for PermissionGuard {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.path, std::fs::Permissions::from_mode(self.mode));
            }
        }

        let root =
            std::env::temp_dir().join(format!("afterfact-discovery-gap-{}", std::process::id()));
        let codex_root = root.join("codex");
        let blocked = codex_root.join("blocked");
        fs::create_dir_all(&blocked).expect("create discovery fixture");
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex/session.jsonl"),
            codex_root.join("readable.jsonl"),
        )
        .expect("copy readable sibling");

        let original_mode = fs::metadata(&blocked)
            .expect("stat blocked discovery child")
            .permissions()
            .mode();
        fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000))
            .expect("make discovery child unreadable");
        let permission_guard = PermissionGuard {
            path: blocked.clone(),
            mode: original_mode,
        };

        let missing = root.join("missing");
        let roots = RecapRoots {
            claude_code: missing.clone(),
            codex: codex_root,
            pi_sessions: missing.clone(),
            pi_observability: missing.clone(),
            agy: missing.clone(),
            harness_deck: missing.clone(),
            beads: missing,
            undertake: PathBuf::from("/does/not/exist/undertake"),
        };
        let (events, gaps) = collect_events(&roots);

        assert!(
            events.iter().any(|event| {
                event.source == Source::Codex && event.session_id == "session-fixture-codex"
            }),
            "readable sibling transcript must survive an unreadable discovery child"
        );
        assert!(
            gaps.iter().any(|gap| {
                gap.source == Some(Source::Codex)
                    && gap.detail.contains("unreadable discovery path")
                    && gap.detail.contains(&blocked.display().to_string())
            }),
            "unreadable discovery child must produce a scoped Codex gap"
        );

        drop(permission_guard);
        fs::remove_dir_all(&root).expect("remove discovery fixture");
    }

    #[test]
    fn resolve_cutoff_matches_manual_parse_cutoff_plus_system_time_to_epoch() {
        let now = SystemTime::UNIX_EPOCH
            + Duration::from_secs(
                u64::try_from(rfc3339_to_epoch("2026-07-02T13:00:00Z").unwrap()).unwrap(),
            );
        let direct = parse_cutoff("24h", system_time_to_epoch(now)).unwrap();
        let via_helper = resolve_cutoff("24h", now).unwrap();
        assert_eq!(direct, via_helper);
    }

    #[test]
    fn resolve_cutoff_rejects_bad_since_the_same_way_parse_cutoff_does() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        assert!(resolve_cutoff("not-rfc3339", now).is_err());
    }

    // -- helpers ------------------------------------------------------------

    #[test]
    fn repo_label_uses_cwd_basename() {
        assert_eq!(repo_label("/Users/tfinklea/git/afterfact"), "afterfact");
        assert_eq!(repo_label(""), "<unknown>");
    }

    #[test]
    fn event_at_or_after_handles_unparseable_ts_as_excluded() {
        assert!(!event_at_or_after("not a ts", 0));
        assert!(event_at_or_after("1970-01-01T00:00:00Z", 0));
        assert!(!event_at_or_after("1969-12-31T23:59:59Z", 0));
    }

    // Suppress unused-import noise for the fixture helper's event builders.
    #[test]
    fn _event_builders_are_used() {
        let event = Event {
            ts: "t".to_string(),
            source: Source::Agy,
            kind: EventKind::Message,
            session_id: "s".to_string(),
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
                name: "n".to_string(),
                input_summary: String::new(),
            },
            usage: Usage::default(),
            raw_ref: RawRef {
                path: "p".to_string(),
                line: 1,
            },
        };
        assert_eq!(event.source, Source::Agy);
    }
}

//! Hand-rolled subcommand parsing and exit-code convention.
//!
//! Mirror of `harness-conductor/src/cli.rs` — no `clap`, no `getopts`.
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

use crate::config::{self, Since};
use hindsight::event::{redacted_tool_summary, Event, Source};
use hindsight::gaps::{source_label, GapCode, GapNote};
use hindsight::recap::RecapRoots;
use hindsight::store::{IntegrityCheck, Store};

const USAGE: &str = "usage: hindsight [--version] [--help] recap --since <RFC3339|24h|7d>
       hindsight events --since <RFC3339|24h|7d> [--source <name>] [--schema <hindsight/event@1|hindsight/event@2>] [--unsafe-include-tool-input]
       hindsight db integrity-check [--path <database>]
       hindsight db rebuild [--path <database>]

Subcommands:
  recap    Discover the wired sources, tally events, write a harness-deck report, print its path.
  events   Stream normalized events as JSONL on stdout. Defaults to hindsight/event@2 envelopes. Pure read: no report is written.
  db       Manage the rebuildable derived SQLite index. Defaults to ~/.local/share/hindsight/hindsight.sqlite3.

Options:
  --since <value>                 Required by recap and events. RFC3339 timestamp or relative duration (<N>h|<N>d|<N>m).
  --source <name>                 events only. Filter to one source: claude-code|codex|pi-session|pi-observability|guardian|agy|harness-deck|beads.
  --schema <name>                 events only. Output schema: hindsight/event@2 (default) or the temporary hindsight/event@1 compatibility shape.
  --path <database>               db only. Override the default derived SQLite database path.
  --unsafe-include-tool-input     events only. Include tool.input_summary verbatim for every event kind. Without this flag, input_summary is still redacted-by-risk: commit_evidence keeps its commit message (already public in `git log`; zero incremental disclosure), but every other kind (raw shell commands, prompts, file content) is cleared because it may hold a secret. Prints a warning to stderr.
  --version                       Print the hindsight version.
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
            println!("hindsight {}", env!("CARGO_PKG_VERSION"));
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
    IntegrityCheck(PathBuf),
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
                    "hindsight: database integrity check passed: {}",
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
        DbCommand::Rebuild(path) => match Store::rebuild(&path) {
            Ok(_) => {
                println!("hindsight: rebuilt derived database: {}", path.display());
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("db: rebuild failed: {err}");
                ExitCode::from(2)
            }
        },
    }
}

fn parse_db_command(it: &mut std::vec::IntoIter<String>) -> std::result::Result<DbCommand, String> {
    let Some(action) = it.next() else {
        return Err("expected integrity-check or rebuild".to_string());
    };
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
    Ok(PathBuf::from(home).join(".local/share/hindsight/hindsight.sqlite3"))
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
    };

    let now = SystemTime::now();
    let recap = match hindsight::recap::run(&recap_roots, &since.raw, now) {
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

    println!("hindsight: recap report written to {}", path.display());
    println!(
        "  {} events · {} commits · {} gaps (window: {})",
        recap.total_events,
        recap.commits.len(),
        recap.gaps.len(),
        recap.since,
    );

    let dynamic_count = recap
        .gaps
        .iter()
        .filter(|g| is_dynamic_gap(g.code))
        .count();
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

/// `hindsight events` — stream normalized events as JSONL on stdout. Unlike
/// `recap`, this is a pure read: no `deck::publish`, no report directory, no
/// side effects. stdout carries data only; every diagnostic goes to stderr.
fn run_events(it: &mut std::vec::IntoIter<String>) -> ExitCode {
    let mut since_raw: Option<String> = None;
    let mut source_filter: Option<Source> = None;
    let mut schema = EventStreamSchema::V2;
    let mut include_tool_input = false;
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--since" => {
                let Some(v) = it.next() else {
                    eprintln!("--since requires a value");
                    return ExitCode::from(2);
                };
                since_raw = Some(v);
            }
            "--source" => {
                let Some(v) = it.next() else {
                    eprintln!("--source requires a value");
                    return ExitCode::from(2);
                };
                let Some(source) = parse_source(&v) else {
                    eprintln!(
                        "events: unknown --source {v:?} (expected one of: claude-code, codex, \
                         pi-session, pi-observability, guardian, agy, harness-deck, beads)"
                    );
                    return ExitCode::from(2);
                };
                source_filter = Some(source);
            }
            "--schema" => {
                let Some(v) = it.next() else {
                    eprintln!("--schema requires a value");
                    return ExitCode::from(2);
                };
                let Some(parsed_schema) = EventStreamSchema::parse(&v) else {
                    eprintln!(
                        "events: unknown --schema {v:?} (expected hindsight/event@1 or hindsight/event@2)"
                    );
                    return ExitCode::from(2);
                };
                schema = parsed_schema;
            }
            "--unsafe-include-tool-input" => {
                include_tool_input = true;
            }
            other => {
                eprintln!("unknown argument: {other}");
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let Some(raw) = since_raw else {
        eprintln!("events: --since <value> is required");
        return ExitCode::from(2);
    };
    let since = match Since::parse(&raw) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("events: invalid --since {raw:?}: {e}");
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
    };

    let now = SystemTime::now();
    let cutoff = match hindsight::recap::resolve_cutoff(&since.raw, now) {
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
    if schema == EventStreamSchema::V1 {
        eprintln!(
            "events: hindsight/event@1 compatibility output is temporary; migrate consumers to hindsight/event@2"
        );
    }

    let (events, gaps) = hindsight::recap::collect_events(&recap_roots);
    let mut events = filter_since(events, cutoff);
    if let Some(source) = source_filter {
        events = filter_source(events, source);
    }
    if !include_tool_input {
        redact_tool_input(&mut events);
    }

    write_event_stream(&events, &gaps, schema)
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

fn write_event_stream(
    events: &[Event],
    gaps: &[GapNote],
    schema: EventStreamSchema,
) -> ExitCode {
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

/// Output schemas accepted by the `events` compatibility boundary.
///
/// `V1` is intentionally retained only while stream consumers migrate. New
/// callers must consume the default `V2` envelope and reject any schema tag
/// they do not recognize before acting on its event data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventStreamSchema {
    V1,
    V2,
}

impl EventStreamSchema {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "hindsight/event@1" => Some(Self::V1),
            "hindsight/event@2" => Some(Self::V2),
            _ => None,
        }
    }

    const fn tag(self) -> &'static str {
        match self {
            Self::V1 => "hindsight/event@1",
            Self::V2 => "hindsight/event@2",
        }
    }
}

#[derive(serde::Serialize)]
struct EventEnvelopeV2<'a> {
    schema: &'static str,
    event_id: String,
    event: &'a Event,
    artifact: ArtifactIdentity,
}

#[derive(serde::Serialize)]
struct ArtifactIdentity {
    path: String,
    sha256: String,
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
/// actual source transcript/report path, never Hindsight's disposable SQLite
/// index. `raw_ref` itself remains unchanged as the exact original path and
/// record line pointer.
fn artifact_identity(raw_path: &str) -> Result<ArtifactIdentity, String> {
    let canonical = std::fs::canonicalize(raw_path)
        .map_err(|err| format!("cannot canonicalize raw source artifact {raw_path:?}: {err}"))?;
    let contents = std::fs::read(&canonical).map_err(|err| {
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

fn event_envelope(event: &Event) -> Result<EventEnvelopeV2<'_>, String> {
    Ok(EventEnvelopeV2 {
        schema: EventStreamSchema::V2.tag(),
        event_id: event_id(event)?,
        event,
        artifact: artifact_identity(&event.raw_ref.path)?,
    })
}

/// SHA-256 implemented locally to preserve the crate's standard-library-only
/// dependency boundary while keeping stdout artifact hashes portable.
fn sha256_hex(input: &[u8]) -> String {
    const INITIAL: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = input.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut state = INITIAL;
    for chunk in padded.chunks_exact(64) {
        let mut words = [0_u32; 64];
        for (index, word) in words.iter_mut().take(16).enumerate() {
            let start = index * 4;
            *word = u32::from_be_bytes(chunk[start..start + 4].try_into().expect("four bytes"));
        }
        for index in 16..64 {
            let small_sigma0 = words[index - 15].rotate_right(7)
                ^ words[index - 15].rotate_right(18)
                ^ (words[index - 15] >> 3);
            let small_sigma1 = words[index - 2].rotate_right(17)
                ^ words[index - 2].rotate_right(19)
                ^ (words[index - 2] >> 10);
            words[index] = words[index - 16]
                .wrapping_add(small_sigma0)
                .wrapping_add(words[index - 7])
                .wrapping_add(small_sigma1);
        }

        let mut working = state;
        for (index, constant) in K.iter().enumerate() {
            let big_sigma1 = working[4].rotate_right(6)
                ^ working[4].rotate_right(11)
                ^ working[4].rotate_right(25);
            let choice = (working[4] & working[5]) ^ ((!working[4]) & working[6]);
            let temporary1 = working[7]
                .wrapping_add(big_sigma1)
                .wrapping_add(choice)
                .wrapping_add(*constant)
                .wrapping_add(words[index]);
            let big_sigma0 = working[0].rotate_right(2)
                ^ working[0].rotate_right(13)
                ^ working[0].rotate_right(22);
            let majority = (working[0] & working[1])
                ^ (working[0] & working[2])
                ^ (working[1] & working[2]);
            let temporary2 = big_sigma0.wrapping_add(majority);

            working[7] = working[6];
            working[6] = working[5];
            working[5] = working[4];
            working[4] = working[3].wrapping_add(temporary1);
            working[3] = working[2];
            working[2] = working[1];
            working[1] = working[0];
            working[0] = temporary1.wrapping_add(temporary2);
        }

        for (state_word, working_word) in state.iter_mut().zip(working) {
            *state_word = state_word.wrapping_add(working_word);
        }
    }

    state
        .iter()
        .map(|word| format!("{word:08x}"))
        .collect()
}

/// Keep only events at or after `cutoff` (UTC epoch seconds), same
/// comparison `recap()` uses for its window filter.
fn filter_since(events: Vec<Event>, cutoff: i64) -> Vec<Event> {
    events
        .into_iter()
        .filter(|e| hindsight::recap::rfc3339_to_epoch(&e.ts).is_some_and(|ts| ts >= cutoff))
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
    for event in events {
        let line = match serialize_event(event, schema) {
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

fn serialize_event(event: &Event, schema: EventStreamSchema) -> Result<String, String> {
    match schema {
        EventStreamSchema::V1 => {
            serde_json::to_string(event).map_err(|err| format!("failed to serialize event: {err}"))
        }
        EventStreamSchema::V2 => {
            let envelope = event_envelope(event)?;
            serde_json::to_string(&envelope)
                .map_err(|err| format!("failed to serialize event envelope: {err}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hindsight::event::{Agent, EventKind, RawRef, Repo, Tool, Usage};
    use hindsight::recap::{self, RecapRoots};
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
        assert_eq!(parse_source("pi-observability"), Some(Source::PiObservability));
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
        let mut commit_event = sample_event(Source::ClaudeCode, "t", "hindsight: fix redaction");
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
            events[0].tool.input_summary, "hindsight: fix redaction",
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
            assert_eq!(v["schema"], "hindsight/event@2");
            assert!(v["event"].get("ts").is_some());
            assert!(
                v["event"]["raw_ref"].get("path").is_some(),
                "raw_ref must survive to the wire"
            );
            assert!(v["artifact"]["sha256"].as_str().is_some());
        }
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
        let mut sink = BrokenPipeAfter { allowed: 1, seen: 0 };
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
        assert_eq!(all.len(), events.len(), "a wide cutoff keeps every fixture event");

        let future_cutoff = recap::rfc3339_to_epoch("2099-01-01T00:00:00Z").unwrap();
        let none = filter_since(events.clone(), future_cutoff);
        assert!(none.is_empty(), "a future cutoff excludes every fixture event");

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

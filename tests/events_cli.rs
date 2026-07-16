//! CLI regressions for advertised source filters and configured fixture roots.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

fn fixture_root(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn events_for(source: &str, override_name: &str, root: PathBuf) -> Vec<Value> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hindsight"));
    command
        .args([
            "events",
            "--since",
            "2020-01-01T00:00:00Z",
            "--source",
            source,
        ])
        .env("HOME", fixture_root("empty-home"));
    for name in [
        "HINDSIGHT_CLAUDE_HOME",
        "HINDSIGHT_PI_SESSIONS_HOME",
        "PI_OBSERVABILITY_DIR",
        "HINDSIGHT_PI_OBSERVABILITY_HOME",
        "HINDSIGHT_CODEX_HOME",
        "HINDSIGHT_GEMINI_HOME",
        "HINDSIGHT_HARNESS_DECK_HOME",
        "HINDSIGHT_BEADS_HOME",
    ] {
        command.env_remove(name);
    }
    let output = command
        .env(override_name, root)
        .output()
        .expect("run hindsight events");

    assert_eq!(
        output.status.code(),
        Some(1),
        "{source} command should report incomplete coverage: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("events: incomplete coverage"),
        "{source} command did not surface coverage gaps: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("events stdout is UTF-8");
    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("event line is JSON"))
        .collect();
    assert!(
        !events.is_empty(),
        "{source} fixture root emitted no events"
    );
    assert!(
        events
            .iter()
            .all(|event| {
                event["schema"] == "hindsight/event@2"
                    && event["event"]["source"].as_str() == Some(source)
            }),
        "{source} filter emitted another source: {events:?}"
    );
    events
}

#[test]
fn events_cli_emits_every_advertised_secondary_source_from_fixture_roots() {
    events_for("agy", "HINDSIGHT_GEMINI_HOME", fixture_root("agy"));
    events_for(
        "harness-deck",
        "HINDSIGHT_HARNESS_DECK_HOME",
        fixture_root("harness-deck"),
    );
    events_for("beads", "HINDSIGHT_BEADS_HOME", fixture_root("beads"));
}

#[test]
fn events_cli_streams_all_fixture_roots_as_redacted_jsonl() {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hindsight"));
    command
        .args(["events", "--since", "2020-01-01T00:00:00Z"])
        .env("HOME", fixture_root("empty-home"));
    for name in [
        "HINDSIGHT_CLAUDE_HOME",
        "HINDSIGHT_PI_SESSIONS_HOME",
        "PI_OBSERVABILITY_DIR",
        "HINDSIGHT_PI_OBSERVABILITY_HOME",
        "HINDSIGHT_CODEX_HOME",
        "HINDSIGHT_GEMINI_HOME",
        "HINDSIGHT_HARNESS_DECK_HOME",
        "HINDSIGHT_BEADS_HOME",
    ] {
        command.env_remove(name);
    }
    command
        .env("HINDSIGHT_CLAUDE_HOME", fixture_root("claude-code"))
        .env("HINDSIGHT_PI_SESSIONS_HOME", fixture_root("pi-session"))
        .env(
            "HINDSIGHT_PI_OBSERVABILITY_HOME",
            fixture_root("pi-observability"),
        )
        .env("HINDSIGHT_CODEX_HOME", fixture_root("codex"))
        .env("HINDSIGHT_GEMINI_HOME", fixture_root("agy"))
        .env("HINDSIGHT_HARNESS_DECK_HOME", fixture_root("harness-deck"))
        .env("HINDSIGHT_BEADS_HOME", fixture_root("beads"));

    let output = command.output().expect("run hindsight events");
    assert_eq!(
        output.status.code(),
        Some(1),
        "fixture gaps must be reflected in the exit code: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("events: incomplete coverage"),
        "fixture gaps must be reported on stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("events stdout is UTF-8");
    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("event line is JSON"))
        .collect();
    assert!(!events.is_empty(), "fixture roots must emit events");

    for source in [
        "claude-code",
        "codex",
        "pi-session",
        "pi-observability",
        "agy",
        "harness-deck",
        "beads",
    ] {
        assert!(
            events
                .iter()
                .any(|event| event["event"]["source"].as_str() == Some(source)),
            "fixture stream is missing {source} events"
        );
    }

    assert!(
        events.iter().any(|event| {
            event["event"]["kind"] == "commit_evidence"
                && !event["event"]["tool"]["input_summary"]
                    .as_str()
                    .unwrap_or_default()
                    .is_empty()
        }),
        "commit evidence messages must survive default redaction"
    );
    assert!(
        events.iter().any(|event| {
            event["event"]["kind"] != "commit_evidence"
                && event["event"]["tool"]["input_summary"] == ""
        }),
        "non-commit tool input must be redacted"
    );
}

#[test]
fn event_stream_defaults_to_v2_with_exact_raw_artifact_identity() {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hindsight"));
    command
        .args([
            "events",
            "--since",
            "2020-01-01T00:00:00Z",
            "--source",
            "claude-code",
        ])
        .env("HOME", fixture_root("empty-home"))
        .env("HINDSIGHT_CLAUDE_HOME", fixture_root("claude-code"));
    for name in [
        "HINDSIGHT_PI_SESSIONS_HOME",
        "PI_OBSERVABILITY_DIR",
        "HINDSIGHT_PI_OBSERVABILITY_HOME",
        "HINDSIGHT_CODEX_HOME",
        "HINDSIGHT_GEMINI_HOME",
        "HINDSIGHT_HARNESS_DECK_HOME",
        "HINDSIGHT_BEADS_HOME",
    ] {
        command.env_remove(name);
    }

    let output = command.output().expect("run hindsight events");
    let repeat_output = command.output().expect("repeat hindsight events");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(repeat_output.status.code(), Some(1));

    let expected_path = fixture_root("claude-code")
        .join("parent.jsonl")
        .canonicalize()
        .expect("canonical fixture path");
    let expected_path = expected_path.to_string_lossy();
    let events: Vec<Value> = String::from_utf8(output.stdout)
        .expect("events stdout is UTF-8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("event envelope is JSON"))
        .collect();
    let envelope = events
        .iter()
        .find(|event| {
            event["event"]["kind"] == "session_start"
                && event["event"]["raw_ref"]["path"] == expected_path.as_ref()
                && event["event"]["raw_ref"]["line"] == 1
        })
        .expect("parent fixture session-start event");
    let repeat_events: Vec<Value> = String::from_utf8(repeat_output.stdout)
        .expect("repeat events stdout is UTF-8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("repeat event envelope is JSON"))
        .collect();
    let repeat_envelope = repeat_events
        .iter()
        .find(|event| {
            event["event"]["kind"] == "session_start"
                && event["event"]["raw_ref"]["path"] == expected_path.as_ref()
                && event["event"]["raw_ref"]["line"] == 1
        })
        .expect("repeated parent fixture session-start event");

    assert_eq!(envelope["schema"], "hindsight/event@2");
    assert!(
        envelope["event_id"]
            .as_str()
            .is_some_and(|id| id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())),
        "event_id must be a stable SHA-256 content ID: {envelope:?}"
    );
    assert_eq!(
        envelope["event_id"], repeat_envelope["event_id"],
        "the same normalized event must retain its stable ID across runs"
    );
    assert_eq!(envelope["event"]["raw_ref"]["path"], expected_path.as_ref());
    assert_eq!(envelope["event"]["raw_ref"]["line"], 1);
    assert_eq!(envelope["artifact"]["path"], expected_path.as_ref());
    assert_eq!(
        envelope["artifact"]["sha256"],
        "e35ee6ebf0d5c1e7ddae9961203a421506c34e03fcea07820a3f3810f616a089"
    );
    assert!(
        !envelope["artifact"]["path"]
            .as_str()
            .is_some_and(|path| path.ends_with("hindsight.sqlite3")),
        "the envelope must identify the raw source artifact, never the derived index"
    );
}

/// TEMPORARY: remove this v1 compatibility coverage once every stream
/// consumer has migrated to the default `hindsight/event@2` envelope.
#[test]
fn event_stream_can_request_temporary_v1_compatibility() {
    let output = Command::new(env!("CARGO_BIN_EXE_hindsight"))
        .args([
            "events",
            "--since",
            "2020-01-01T00:00:00Z",
            "--schema",
            "hindsight/event@1",
            "--source",
            "claude-code",
        ])
        .env("HOME", fixture_root("empty-home"))
        .env("HINDSIGHT_CLAUDE_HOME", fixture_root("claude-code"))
        .output()
        .expect("run v1 compatibility stream");

    assert_eq!(output.status.code(), Some(1));
    let event: Value = serde_json::from_str(
        String::from_utf8(output.stdout)
            .expect("events stdout is UTF-8")
            .lines()
            .next()
            .expect("fixture stream emits an event"),
    )
    .expect("v1 event is JSON");
    assert_eq!(event["source"], "claude-code");
    assert!(event.get("schema").is_none(), "v1 remains the bare event shape");
}

#[test]
fn event_stream_rejects_unknown_schema_and_source_filter() {
    let unknown_schema = Command::new(env!("CARGO_BIN_EXE_hindsight"))
        .args([
            "events",
            "--since",
            "2020-01-01T00:00:00Z",
            "--schema",
            "hindsight/event@999",
        ])
        .output()
        .expect("run unknown schema");
    assert_eq!(unknown_schema.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&unknown_schema.stderr).contains("unknown --schema"),
        "unknown schemas must fail visibly"
    );
    assert!(unknown_schema.stdout.is_empty());

    let unknown_source = Command::new(env!("CARGO_BIN_EXE_hindsight"))
        .args([
            "events",
            "--since",
            "2020-01-01T00:00:00Z",
            "--source",
            "not-a-source",
        ])
        .output()
        .expect("run unknown source");
    assert_eq!(unknown_source.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&unknown_source.stderr).contains("unknown --source"),
        "unknown source filters must fail visibly"
    );
    assert!(unknown_source.stdout.is_empty());
}

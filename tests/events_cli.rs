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
            .all(|event| event["source"].as_str() == Some(source)),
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
                .any(|event| event["source"].as_str() == Some(source)),
            "fixture stream is missing {source} events"
        );
    }

    assert!(
        events.iter().any(|event| {
            event["kind"] == "commit_evidence"
                && !event["tool"]["input_summary"]
                    .as_str()
                    .unwrap_or_default()
                    .is_empty()
        }),
        "commit evidence messages must survive default redaction"
    );
    assert!(
        events.iter().any(|event| {
            event["kind"] != "commit_evidence" && event["tool"]["input_summary"] == ""
        }),
        "non-commit tool input must be redacted"
    );
}

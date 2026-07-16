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

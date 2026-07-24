//! `beads` `interactions.jsonl` reader — `<repo>/.beads/interactions.jsonl`.

use crate::event::{Agent, Event, EventKind, RawRef, Repo, Source, Tool, Usage};
use crate::sources::{DiscoveryResult, log_discovery_gaps, read_dir_entries};
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};

/// A parser gap discovered while reading `beads` interaction records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeadsGap {
    /// Source path where the gap was discovered.
    pub path: String,
    /// 1-based source line.
    pub line: u64,
    /// Human-readable reason to surface in the recap gaps section.
    pub reason: String,
}

/// Events plus per-record gaps produced by the `beads` interactions parser.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BeadsParseResult {
    /// Normalized `field_change` events emitted from interaction records.
    pub events: Vec<Event>,
    /// Non-fatal gaps emitted for malformed records or missing required fields.
    pub gaps: Vec<BeadsGap>,
}

struct BeadsParser<'a> {
    path: &'a str,
    contents: &'a str,
    repo_cwd: String,
    events: Vec<Event>,
    gaps: Vec<BeadsGap>,
}

impl<'a> BeadsParser<'a> {
    fn new(path: &'a str, contents: &'a str) -> Self {
        Self {
            path,
            contents,
            repo_cwd: repo_cwd_from_interactions_path(path),
            events: Vec::new(),
            gaps: Vec::new(),
        }
    }

    fn parse(mut self) -> BeadsParseResult {
        for (index, line) in self.contents.lines().enumerate() {
            let line_number = one_based_line(index);
            if line.trim().is_empty() {
                continue;
            }
            let record = match serde_json::from_str::<Value>(line) {
                Ok(value) => value,
                Err(err) => {
                    self.gap(line_number, format!("malformed JSON: {err}"));
                    continue;
                }
            };

            if record.get("kind").and_then(Value::as_str) != Some("field_change") {
                continue;
            }
            if let Some(event) = self.field_change_event(&record, line_number) {
                self.events.push(event);
            }
        }

        BeadsParseResult {
            events: self.events,
            gaps: self.gaps,
        }
    }

    fn field_change_event(&mut self, record: &Value, line_number: u64) -> Option<Event> {
        let ts = self.required_str(record, line_number, "created_at")?;
        let actor = self.required_str(record, line_number, "actor")?;
        let issue_id = self.required_str(record, line_number, "issue_id")?;
        let Some(extra) = record.get("extra") else {
            self.gap(line_number, "field_change missing extra".to_string());
            return None;
        };
        let field = self.required_str(extra, line_number, "field")?;
        let new_value = extra.get("new_value");
        let reason = extra
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let input_summary = field_change_summary(new_value, reason);

        Some(Event {
            ts: ts.to_string(),
            source: Source::Beads,
            kind: EventKind::FieldChange,
            session_id: issue_id.to_string(),
            parent_ref: String::new(),
            agent: Agent {
                model: actor.to_string(),
                provider: String::new(),
                harness: "beads".to_string(),
                tier: None,
            },
            repo: Repo {
                cwd: self.repo_cwd.clone(),
                git_branch: None,
                git_commit: None,
            },
            tool: Tool {
                name: field.to_string(),
                input_summary,
            },
            usage: Usage::default(),
            raw_ref: RawRef {
                path: self.path.to_string(),
                line: line_number,
            },
        })
    }

    fn required_str<'b>(
        &mut self,
        record: &'b Value,
        line_number: u64,
        field: &str,
    ) -> Option<&'b str> {
        record.get(field).and_then(Value::as_str).or_else(|| {
            self.gap(line_number, format!("field_change missing {field}"));
            None
        })
    }

    fn gap(&mut self, line: u64, reason: String) {
        self.gaps.push(BeadsGap {
            path: self.path.to_string(),
            line,
            reason,
        });
    }
}

/// Parse one `beads` `interactions.jsonl` string.
#[must_use]
pub fn parse_str(path: &str, contents: &str) -> BeadsParseResult {
    BeadsParser::new(path, contents).parse()
}

/// Discover `beads` `interactions.jsonl` files from a repository or workspace root.
///
/// A repository root is identified by its `.beads` directory and contributes
/// its own `interactions.jsonl` when present. Otherwise, direct child
/// repositories of a workspace root contribute theirs. Discovery never
/// descends inside a repository, so fixture and build trees cannot be mistaken
/// for live audit sources. Files are returned sorted for stable ordering.
/// Missing or non-directory roots yield an empty list, matching the other
/// source discovery helpers.
pub fn discover_interactions_files(root: &Path) -> io::Result<Vec<PathBuf>> {
    let result = discover_interactions_files_with_gaps(root)?;
    log_discovery_gaps(&result.gaps);
    Ok(result.files)
}

pub(crate) fn discover_interactions_files_with_gaps(
    root: &Path,
) -> io::Result<DiscoveryResult> {
    let mut files = Vec::new();
    let mut gaps = Vec::new();
    if !root.is_dir() {
        return Ok(DiscoveryResult { files, gaps });
    }

    let root_beads = root.join(".beads");
    if root_beads.is_dir() {
        let root_interactions = root_beads.join("interactions.jsonl");
        if root_interactions.is_file() {
            files.push(root_interactions);
        }
        return Ok(DiscoveryResult { files, gaps });
    }

    for child in read_dir_entries(root, &mut gaps)? {
        let interactions = child.join(".beads/interactions.jsonl");
        if interactions.is_file() {
            files.push(interactions);
        }
    }
    files.sort();
    Ok(DiscoveryResult { files, gaps })
}

fn field_change_summary(new_value: Option<&Value>, reason: &str) -> String {
    let new_value = new_value.cloned().unwrap_or(Value::Null);
    json!({
        "new_value": new_value,
        "reason": reason,
    })
    .to_string()
}

fn repo_cwd_from_interactions_path(path: &str) -> String {
    path.split_once("/.beads/")
        .map_or_else(String::new, |(repo, _)| repo.to_string())
}

fn one_based_line(index: usize) -> u64 {
    u64::try_from(index).map_or(u64::MAX, |line| line.saturating_add(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{EventKind, Source};
    use serde_json::Value;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    const INTERACTIONS_PATH: &str =
        "tests/fixtures/beads/hindsight-fixture/.beads/interactions.jsonl";
    const INTERACTIONS_JSONL: &str =
        include_str!("../../tests/fixtures/beads/hindsight-fixture/.beads/interactions.jsonl");

    fn summary(event: &crate::event::Event) -> Value {
        serde_json::from_str(&event.tool.input_summary).expect("field_change summary JSON")
    }

    #[test]
    fn parse_str_emits_field_change_events_only() {
        let result = parse_str(INTERACTIONS_PATH, INTERACTIONS_JSONL);

        assert_eq!(
            result.events.len(),
            2,
            "non-field-change records must be skipped"
        );
        assert!(
            result
                .events
                .iter()
                .all(|event| event.source == Source::Beads)
        );
        assert!(
            result
                .events
                .iter()
                .all(|event| event.kind == EventKind::FieldChange)
        );
    }

    #[test]
    fn parse_str_preserves_field_change_identity_and_reason() {
        let result = parse_str(INTERACTIONS_PATH, INTERACTIONS_JSONL);

        let event = result
            .events
            .iter()
            .find(|event| event.session_id == "hindsight-fixture-1")
            .expect("first field change event");
        assert_eq!(event.ts, "2026-07-01T13:00:00Z");
        assert_eq!(event.agent.model, "Taylor Finklea");
        assert_eq!(event.agent.harness, "beads");
        assert_eq!(event.repo.cwd, "tests/fixtures/beads/hindsight-fixture");
        assert_eq!(event.tool.name, "status");
        assert_eq!(event.raw_ref.path, INTERACTIONS_PATH);
        assert_eq!(event.raw_ref.line, 1);

        let summary = summary(event);
        assert_eq!(summary["new_value"], "closed");
        assert_eq!(
            summary["reason"],
            "Verified by artifact: commit abc1234 via glm-5.2; cargo test passed"
        );
    }

    #[test]
    fn parse_str_records_malformed_lines_as_gaps_and_keeps_parsing() {
        let result = parse_str(INTERACTIONS_PATH, INTERACTIONS_JSONL);

        assert_eq!(result.gaps.len(), 1);
        assert_eq!(result.gaps[0].line, 3);
        assert!(result.gaps[0].reason.contains("malformed JSON"));
        assert!(
            result
                .events
                .iter()
                .any(|event| event.session_id == "hindsight-fixture-2")
        );
    }

    #[test]
    fn discover_interactions_files_finds_repo_beads_interactions_jsonl() {
        let root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/beads/hindsight-fixture");

        let files = discover_interactions_files(&root).expect("discover fixtures");

        assert_eq!(files.len(), 1);
        assert!(files[0].ends_with(".beads/interactions.jsonl"));
    }

    #[test]
    fn discover_interactions_files_ignores_nested_fixture_beads_dirs() {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "afterfact-beads-discovery-{}-{sequence}",
            std::process::id()
        ));
        let direct = root.join("repo-a/.beads/interactions.jsonl");
        let nested = root.join("repo-a/tests/fixtures/fake/.beads/interactions.jsonl");
        std::fs::create_dir_all(direct.parent().expect("direct parent")).expect("direct dir");
        std::fs::create_dir_all(nested.parent().expect("nested parent")).expect("nested dir");
        std::fs::write(&direct, "").expect("direct interactions");
        std::fs::write(&nested, "").expect("nested interactions");

        let files = discover_interactions_files(&root).expect("discover workspace");

        std::fs::remove_dir_all(&root).expect("remove fixture workspace");
        assert_eq!(files, vec![direct]);
    }

    #[test]
    fn discover_interactions_files_treats_empty_beads_repo_as_repo_not_workspace() {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "afterfact-beads-empty-repo-{}-{sequence}",
            std::process::id()
        ));
        let nested = root.join("child/.beads/interactions.jsonl");
        std::fs::create_dir_all(root.join(".beads")).expect("root beads dir");
        std::fs::create_dir_all(nested.parent().expect("nested parent")).expect("nested dir");
        std::fs::write(&nested, "").expect("nested interactions");

        let files = discover_interactions_files(&root).expect("discover empty repo root");

        std::fs::remove_dir_all(&root).expect("remove fixture repo");
        assert!(
            files.is_empty(),
            "repo root must not ingest child repositories"
        );
    }
}

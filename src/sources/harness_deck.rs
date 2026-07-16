//! `harness-deck` report reader — `~/.harness/reports/<project>/<run>/report.json`.

use crate::event::{Agent, Event, EventKind, RawRef, Repo, Source, Tool, Usage};
use crate::sources::{DiscoveryResult, log_discovery_gaps, read_dir_entries};
use serde_json::Value;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

/// A parser gap discovered while reading a `harness-deck` report manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessDeckGap {
    /// Source path where the gap was discovered.
    pub path: String,
    /// 1-based source line. Whole-file JSON parse gaps use line `1`.
    pub line: u64,
    /// Human-readable reason to surface in the recap gaps section.
    pub reason: String,
}

/// Events plus per-file gaps produced by the `harness-deck` report parser.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HarnessDeckParseResult {
    /// Normalized report and live-usage events emitted from the manifest.
    pub events: Vec<Event>,
    /// Non-fatal gaps emitted for malformed manifests or malformed live telemetry.
    pub gaps: Vec<HarnessDeckGap>,
}

struct ReportIdentity {
    id: String,
    project: String,
    harness: String,
    agent: String,
    title: String,
    kind: String,
    status: String,
    created: String,
}

/// Parse one `harness-deck` `report.json` manifest string.
#[must_use]
pub fn parse_str(path: &str, contents: &str) -> HarnessDeckParseResult {
    let mut result = HarnessDeckParseResult::default();
    let report = match serde_json::from_str::<Value>(contents) {
        Ok(value) => value,
        Err(err) => {
            result.gaps.push(HarnessDeckGap {
                path: path.to_string(),
                line: 1,
                reason: format!("malformed JSON: {err}"),
            });
            return result;
        }
    };

    let Some(identity) = report_identity(path, &report, &mut result.gaps) else {
        return result;
    };

    result.events.push(report_event(path, &identity));
    if let Some(live) = report.get("live") {
        if let Some(event) = live_event(path, &identity, live, &mut result.gaps) {
            result.events.push(event);
        }
    }

    result
}

/// Discover `report.json` files below a `harness-deck` reports root.
///
/// Files are returned sorted for stable ordering. Missing or non-directory
/// roots yield an empty list, matching the other source discovery helpers.
pub fn discover_report_files(root: &Path) -> io::Result<Vec<PathBuf>> {
    let result = discover_report_files_with_gaps(root)?;
    log_discovery_gaps(&result.gaps);
    Ok(result.files)
}

pub(crate) fn discover_report_files_with_gaps(root: &Path) -> io::Result<DiscoveryResult> {
    let mut files = Vec::new();
    let mut gaps = Vec::new();
    visit_report_files(root, &mut files, &mut gaps)?;
    files.sort();
    Ok(DiscoveryResult { files, gaps })
}

fn visit_report_files(
    path: &Path,
    files: &mut Vec<PathBuf>,
    gaps: &mut Vec<crate::sources::DiscoveryGap>,
) -> io::Result<()> {
    if path.is_file() {
        if path.file_name().and_then(OsStr::to_str) == Some("report.json") {
            files.push(path.to_path_buf());
        }
        return Ok(());
    }
    if !path.is_dir() {
        return Ok(());
    }

    for child in read_dir_entries(path, gaps)? {
        if let Err(err) = visit_report_files(&child, files, gaps) {
            gaps.push(crate::sources::DiscoveryGap {
                path: child,
                reason: format!("unreadable discovery path: {err}"),
            });
        }
    }
    Ok(())
}

fn report_identity(
    path: &str,
    report: &Value,
    gaps: &mut Vec<HarnessDeckGap>,
) -> Option<ReportIdentity> {
    let id = required_str(path, report, gaps, "id")?;
    let project = required_str(path, report, gaps, "project")?;
    let harness = required_str(path, report, gaps, "harness")?;
    let status = required_str(path, report, gaps, "status")?;
    let created = required_str(path, report, gaps, "created")?;
    Some(ReportIdentity {
        id: id.to_string(),
        project: project.to_string(),
        harness: harness.to_string(),
        agent: report
            .get("agent")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        title: report
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        kind: report
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("report")
            .to_string(),
        status: status.to_string(),
        created: created.to_string(),
    })
}

fn required_str<'a>(
    path: &str,
    report: &'a Value,
    gaps: &mut Vec<HarnessDeckGap>,
    field: &str,
) -> Option<&'a str> {
    report.get(field).and_then(Value::as_str).or_else(|| {
        gaps.push(HarnessDeckGap {
            path: path.to_string(),
            line: 1,
            reason: format!("report missing {field}"),
        });
        None
    })
}

fn report_event(path: &str, identity: &ReportIdentity) -> Event {
    Event {
        ts: identity.created.clone(),
        source: Source::HarnessDeck,
        kind: EventKind::Report,
        session_id: identity.id.clone(),
        parent_ref: String::new(),
        agent: agent(identity),
        repo: repo(identity),
        tool: Tool {
            name: identity.kind.clone(),
            input_summary: report_summary(identity),
        },
        usage: Usage::default(),
        raw_ref: raw_ref(path),
    }
}

fn live_event(
    path: &str,
    identity: &ReportIdentity,
    live: &Value,
    gaps: &mut Vec<HarnessDeckGap>,
) -> Option<Event> {
    let Some(updated) = live.get("updated").and_then(Value::as_str) else {
        gaps.push(HarnessDeckGap {
            path: path.to_string(),
            line: 1,
            reason: "live telemetry missing updated".to_string(),
        });
        return None;
    };
    Some(Event {
        ts: updated.to_string(),
        source: Source::HarnessDeck,
        kind: EventKind::Usage,
        session_id: identity.id.clone(),
        parent_ref: String::new(),
        agent: agent(identity),
        repo: repo(identity),
        tool: Tool {
            name: "live".to_string(),
            input_summary: live
                .get("step")
                .and_then(Value::as_str)
                .map_or_else(String::new, truncate),
        },
        usage: Usage {
            input_tokens: live
                .get("tokens")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            output_tokens: 0,
            cost_usd: live
                .get("cost_usd")
                .and_then(Value::as_str)
                .map(str::to_string),
        },
        raw_ref: raw_ref(path),
    })
}

fn agent(identity: &ReportIdentity) -> Agent {
    Agent {
        model: identity.agent.clone(),
        provider: String::new(),
        harness: identity.harness.clone(),
        tier: None,
    }
}

fn repo(identity: &ReportIdentity) -> Repo {
    Repo {
        cwd: identity.project.clone(),
        git_branch: None,
        git_commit: None,
    }
}

fn raw_ref(path: &str) -> RawRef {
    RawRef {
        path: path.to_string(),
        line: 1,
    }
}

fn report_summary(identity: &ReportIdentity) -> String {
    let summary = if identity.title.is_empty() {
        identity.status.clone()
    } else {
        format!("{} · {}", identity.status, identity.title)
    };
    truncate(&summary)
}

fn truncate(value: &str) -> String {
    const MAX_CHARS: usize = 200;
    if value.chars().count() <= MAX_CHARS {
        return value.to_string();
    }

    let mut truncated: String = value.chars().take(MAX_CHARS - 1).collect();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{EventKind, Source};
    use serde_json::Value;
    use std::path::Path;

    const REPORT_PATH: &str =
        "tests/fixtures/harness-deck/hindsight-fixture/run-20260701/report.json";
    const REPORT_JSON: &str = include_str!(
        "../../tests/fixtures/harness-deck/hindsight-fixture/run-20260701/report.json"
    );

    #[test]
    fn parse_str_emits_report_and_live_usage_events() {
        let result = parse_str(REPORT_PATH, REPORT_JSON);

        assert!(
            result.gaps.is_empty(),
            "fixture report should parse without gaps"
        );
        assert_eq!(result.events.len(), 2);
        assert!(
            result
                .events
                .iter()
                .all(|event| event.source == Source::HarnessDeck)
        );
        assert!(
            result
                .events
                .iter()
                .any(|event| event.kind == EventKind::Report)
        );
        assert!(
            result
                .events
                .iter()
                .any(|event| event.kind == EventKind::Usage)
        );
    }

    #[test]
    fn parse_str_carries_report_identity_fields() {
        let result = parse_str(REPORT_PATH, REPORT_JSON);

        let report = result
            .events
            .iter()
            .find(|event| event.kind == EventKind::Report)
            .expect("report event");
        assert_eq!(report.ts, "2026-07-01T12:00:00Z");
        assert_eq!(report.session_id, "run-20260701");
        assert_eq!(report.repo.cwd, "hindsight-fixture");
        assert_eq!(report.agent.model, "glm-5.2");
        assert_eq!(report.agent.harness, "pi");
        assert_eq!(report.tool.name, "audit");
        assert!(report.tool.input_summary.contains("draft"));
        assert!(report.tool.input_summary.contains("Fixture parser report"));
        assert_eq!(report.raw_ref.path, REPORT_PATH);
        assert_eq!(report.raw_ref.line, 1);
    }

    #[test]
    fn parse_str_carries_live_usage_tokens_and_cost() {
        let result = parse_str(REPORT_PATH, REPORT_JSON);

        let live = result
            .events
            .iter()
            .find(|event| event.kind == EventKind::Usage)
            .expect("live usage event");
        assert_eq!(live.ts, "2026-07-01T12:05:00Z");
        assert_eq!(live.session_id, "run-20260701");
        assert_eq!(live.repo.cwd, "hindsight-fixture");
        assert_eq!(live.agent.model, "glm-5.2");
        assert_eq!(live.agent.harness, "pi");
        assert_eq!(live.tool.name, "live");
        assert_eq!(live.tool.input_summary, "running cargo test");
        assert_eq!(live.usage.input_tokens, 12_345);
        assert_eq!(live.usage.output_tokens, 0);
        assert_eq!(live.usage.cost_usd.as_deref(), Some("0.1234"));
    }

    #[test]
    fn parse_str_records_malformed_report_json_as_gap() {
        let result = parse_str("tests/fixtures/harness-deck/bad/report.json", "not json");

        assert!(result.events.is_empty());
        assert_eq!(result.gaps.len(), 1);
        assert_eq!(result.gaps[0].line, 1);
        assert!(result.gaps[0].reason.contains("malformed JSON"));
    }

    #[test]
    fn parse_str_omits_live_usage_event_when_live_is_absent() {
        let value: Value = serde_json::from_str(REPORT_JSON).expect("fixture JSON");
        let mut object = value.as_object().expect("object").clone();
        object.remove("live");
        let report_without_live = serde_json::to_string(&object).expect("serialize");

        let result = parse_str(REPORT_PATH, &report_without_live);

        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].kind, EventKind::Report);
    }

    #[test]
    fn discover_report_files_finds_nested_report_json_files() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/harness-deck");

        let files = discover_report_files(&root).expect("discover fixtures");

        assert!(
            files
                .iter()
                .any(|path| { path.ends_with("hindsight-fixture/run-20260701/report.json") })
        );
    }
}

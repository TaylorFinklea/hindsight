//! guardian decision records — same files as `pi-observability`, `event:"guardian_decision"` (M4).

use crate::event::{Agent, Event, EventKind, RawRef, Repo, Source, Tool, Usage};
use serde::Serialize;
use serde_json::Value;

/// A parser gap discovered while reading guardian decision records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardianGap {
    /// Source path where the gap was discovered.
    pub path: String,
    /// 1-based source line.
    pub line: u64,
    /// Human-readable reason to surface in the recap gaps section.
    pub reason: String,
}

/// Events plus per-record gaps produced by the guardian parser.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuardianParseResult {
    /// Normalized guardian decision events.
    pub events: Vec<Event>,
    /// Non-fatal gaps emitted for malformed records or missing required fields.
    pub gaps: Vec<GuardianGap>,
}

/// Context carried from the surrounding pi-observability stream when guardian
/// decisions are parsed inline with session telemetry.
#[derive(Debug, Clone, Copy, Default)]
pub struct GuardianContext<'a> {
    /// Current working directory established by `session_start.cwd`.
    pub cwd: Option<&'a str>,
    /// Current model established by `session_start.model` or later telemetry.
    pub model: Option<&'a str>,
    /// Current provider established by later telemetry when present.
    pub provider: Option<&'a str>,
}

#[derive(Debug, Serialize)]
struct DecisionSummary<'a> {
    mode: &'a str,
    category: &'a str,
    decision: &'a str,
    outcome: &'a str,
    target: &'a str,
}

struct GuardianParser<'a> {
    path: &'a str,
    contents: &'a str,
    events: Vec<Event>,
    gaps: Vec<GuardianGap>,
    cwd: Option<String>,
    current_model: Option<String>,
    current_provider: Option<String>,
}

impl<'a> GuardianParser<'a> {
    fn new(path: &'a str, contents: &'a str) -> Self {
        Self {
            path,
            contents,
            events: Vec::new(),
            gaps: Vec::new(),
            cwd: None,
            current_model: None,
            current_provider: None,
        }
    }

    fn parse(mut self) -> GuardianParseResult {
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

            if record.get("event").and_then(Value::as_str) == Some("session_start") {
                self.handle_session_start(&record);
                continue;
            }

            let context = GuardianContext {
                cwd: self.cwd.as_deref(),
                model: self.current_model.as_deref(),
                provider: self.current_provider.as_deref(),
            };
            match event_from_record(self.path, &record, line_number, context) {
                Ok(Some(event)) => self.events.push(event),
                Ok(None) => {}
                Err(gap) => self.gaps.push(gap),
            }
        }

        GuardianParseResult {
            events: self.events,
            gaps: self.gaps,
        }
    }

    fn handle_session_start(&mut self, record: &Value) {
        if let Some(cwd) = record.get("cwd").and_then(Value::as_str) {
            self.cwd = Some(cwd.to_string());
        }
        if let Some(model) = record.get("model").and_then(Value::as_str) {
            self.current_model = Some(model.to_string());
        }
        if let Some(provider) = record.get("provider").and_then(Value::as_str) {
            self.current_provider = Some(provider.to_string());
        }
    }

    fn gap(&mut self, line: u64, reason: String) {
        self.gaps.push(GuardianGap {
            path: self.path.to_string(),
            line,
            reason,
        });
    }
}

/// Parse guardian decisions from one pi-observability JSONL string.
#[must_use]
pub fn parse_str(path: &str, contents: &str) -> GuardianParseResult {
    GuardianParser::new(path, contents).parse()
}

/// Convert one `guardian_decision` JSON record into a normalized event.
///
/// Non-guardian records return `Ok(None)` so callers can scan a mixed
/// pi-observability stream. Missing full-schema fields return a gap and skip
/// the record, preserving the fail-closed per-record invariant.
pub fn event_from_record(
    path: &str,
    record: &Value,
    line_number: u64,
    context: GuardianContext<'_>,
) -> Result<Option<Event>, GuardianGap> {
    if record.get("event").and_then(Value::as_str) != Some("guardian_decision") {
        return Ok(None);
    }

    let ts = required_str(path, line_number, record, "ts")?;
    let session_id = required_str(path, line_number, record, "sessionId")?;
    let mode = required_str(path, line_number, record, "mode")?;
    let category = required_str(path, line_number, record, "category")?;
    let decision = required_str(path, line_number, record, "decision")?;
    let outcome = required_str(path, line_number, record, "outcome")?;
    let target = truncate(required_str(path, line_number, record, "target")?);
    let tool_name = required_str(path, line_number, record, "toolName")?;
    let parent_ref = record
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let summary = DecisionSummary {
        mode,
        category,
        decision,
        outcome,
        target: &target,
    };
    let input_summary = serde_json::to_string(&summary).map_err(|err| GuardianGap {
        path: path.to_string(),
        line: line_number,
        reason: format!("guardian_decision summary serialization failed: {err}"),
    })?;

    Ok(Some(Event {
        ts: ts.to_string(),
        source: Source::Guardian,
        kind: EventKind::Decision,
        session_id: session_id.to_string(),
        parent_ref,
        agent: Agent {
            model: context.model.unwrap_or_default().to_string(),
            provider: context.provider.unwrap_or_default().to_string(),
            harness: "pi".to_string(),
            tier: None,
        },
        repo: Repo {
            cwd: context.cwd.unwrap_or_default().to_string(),
            git_branch: None,
            git_commit: None,
        },
        tool: Tool {
            name: tool_name.to_string(),
            input_summary,
        },
        usage: Usage::default(),
        raw_ref: RawRef {
            path: path.to_string(),
            line: line_number,
        },
    }))
}

fn required_str<'a>(
    path: &str,
    line_number: u64,
    record: &'a Value,
    field: &str,
) -> Result<&'a str, GuardianGap> {
    record
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| GuardianGap {
            path: path.to_string(),
            line: line_number,
            reason: format!("guardian_decision missing {field}"),
        })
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

fn one_based_line(index: usize) -> u64 {
    u64::try_from(index).map_or(u64::MAX, |line| line.saturating_add(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{EventKind, Source};
    use serde_json::Value;

    const LONG_TARGET_PATH: &str = "tests/fixtures/pi-observability/guardian/long-target.jsonl";
    const LONG_TARGET_JSONL: &str =
        include_str!("../../tests/fixtures/pi-observability/guardian/long-target.jsonl");

    fn summary(event: &crate::event::Event) -> Value {
        serde_json::from_str(&event.tool.input_summary).expect("guardian summary is JSON")
    }

    #[test]
    fn parse_str_emits_full_guardian_decision_schema() {
        let result = parse_str(LONG_TARGET_PATH, LONG_TARGET_JSONL);

        assert!(result.gaps.is_empty(), "fixture should parse without gaps");
        assert_eq!(result.events.len(), 1);
        let event = &result.events[0];
        assert_eq!(event.source, Source::Guardian);
        assert_eq!(event.kind, EventKind::Decision);
        assert_eq!(event.session_id, "session-fixture-pi");
        assert_eq!(event.parent_ref, "guardian-tool-long-target");
        assert_eq!(event.tool.name, "read");
        assert_eq!(event.raw_ref.path, LONG_TARGET_PATH);
        assert_eq!(event.raw_ref.line, 1);

        let summary = summary(event);
        assert_eq!(summary["mode"], "HEADLESS_UNARMED");
        assert_eq!(summary["category"], "read");
        assert_eq!(summary["decision"], "auto");
        assert_eq!(summary["outcome"], "auto");
        assert!(
            summary["target"]
                .as_str()
                .expect("target string")
                .starts_with("/Users/tfinklea/git/hindsight-fixture/")
        );
    }

    #[test]
    fn parse_str_truncates_guardian_target_to_200_chars() {
        let result = parse_str(LONG_TARGET_PATH, LONG_TARGET_JSONL);

        let target = summary(&result.events[0])["target"]
            .as_str()
            .expect("target string")
            .to_string();
        assert_eq!(target.chars().count(), 200);
        assert!(target.ends_with('…'));
    }
}

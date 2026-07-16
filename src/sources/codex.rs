//! Codex rollout JSONL parser — `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl` (M2a).
//!
//! Record shape verified live 2026-07-01 against real `~/.codex/sessions` files
//! (never read in this module's unit tests — see `tests/fixtures/codex/`):
//! every line is `{"timestamp": "...", "type": "...", "payload": {...}}` with no
//! per-record `session_id` — identity (`session_meta.payload.id`) and the git
//! baseline are established once per file and carried forward as parser state,
//! unlike Claude Code where `sessionId`/`cwd` repeat on every record.
//!
//! `function_call`/`function_call_output`/`token_count` are **not** top-level
//! `type` values in real records — they live one level down, as
//! `response_item.payload.type` and `event_msg.payload.type` respectively. This
//! module matches that verified nesting rather than the shared spec's flatter
//! "full observed type set" listing.
//!
//! `function_call.payload.arguments` is a JSON-encoded **string**, not a nested
//! object (the documented gotcha) — decoded here via a second `serde_json::from_str`.
//!
//! `token_count.rate_limits` is a sibling of `token_count.info` in real records
//! (`payload.rate_limits`), not nested under `info` as the spec's ground-truth
//! prose states; this parser checks both locations, preferring the verified
//! sibling shape.
//!
//! `session_meta.payload.git.repository_url` has no home in the normalized
//! [`Repo`] struct (which mirrors the shared ingestion event model's exact
//! `{cwd, git_branch, git_commit}` shape) — it is intentionally not captured,
//! per the sparse/never-invented invariant (no field to invent one into).

use crate::event::{Agent, Event, EventKind, RawRef, Repo, Source, Tool, Usage};
use crate::sources::{DiscoveryResult, log_discovery_gaps, read_dir_entries};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// A parser gap discovered while reading a Codex rollout transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexGap {
    /// Source path where the gap was discovered.
    pub path: String,
    /// 1-based source line.
    pub line: u64,
    /// Human-readable reason to surface in the recap gaps section.
    pub reason: String,
}

/// Events plus per-record gaps produced by the Codex parser.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexParseResult {
    /// Normalized events emitted from rollout records.
    pub events: Vec<Event>,
    /// Non-fatal gaps emitted for malformed records, missing session context,
    /// or unreadable commit message files.
    pub gaps: Vec<CodexGap>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CodexCheckpoint {
    session_id: Option<String>,
    provider: String,
    parent_ref: String,
    git_branch: Option<String>,
    git_commit: Option<String>,
    current_model: Option<String>,
    current_cwd: Option<String>,
    call_names: HashMap<String, String>,
}

impl Default for CodexCheckpoint {
    fn default() -> Self {
        Self {
            session_id: None,
            provider: "openai".to_string(),
            parent_ref: String::new(),
            git_branch: None,
            git_commit: None,
            current_model: None,
            current_cwd: None,
            call_names: HashMap::new(),
        }
    }
}

struct RolloutParser<'a> {
    path: &'a str,
    contents: &'a str,
    first_line: u64,
    events: Vec<Event>,
    gaps: Vec<CodexGap>,
    session_id: Option<String>,
    provider: String,
    parent_ref: String,
    git_branch: Option<String>,
    git_commit: Option<String>,
    current_model: Option<String>,
    current_cwd: Option<String>,
    call_names: HashMap<String, String>,
}

impl<'a> RolloutParser<'a> {
    fn new(path: &'a str, contents: &'a str) -> Self {
        Self::from_checkpoint(path, contents, 1, CodexCheckpoint::default())
    }

    fn from_checkpoint(
        path: &'a str,
        contents: &'a str,
        first_line: u64,
        checkpoint: CodexCheckpoint,
    ) -> Self {
        Self {
            path,
            contents,
            first_line,
            events: Vec::new(),
            gaps: Vec::new(),
            session_id: checkpoint.session_id,
            provider: checkpoint.provider,
            parent_ref: checkpoint.parent_ref,
            git_branch: checkpoint.git_branch,
            git_commit: checkpoint.git_commit,
            current_model: checkpoint.current_model,
            current_cwd: checkpoint.current_cwd,
            call_names: checkpoint.call_names,
        }
    }

    fn parse(&mut self) -> CodexParseResult {
        let contents = self.contents;
        for (index, line) in contents.lines().enumerate() {
            let line_number = one_based_line(index).saturating_add(self.first_line.saturating_sub(1));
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

            let Some(record_type) = record.get("type").and_then(Value::as_str) else {
                self.gap(line_number, "missing record type".to_string());
                continue;
            };
            let Some(ts) = record.get("timestamp").and_then(Value::as_str) else {
                self.gap(line_number, "missing timestamp".to_string());
                continue;
            };
            let payload = record.get("payload");

            match record_type {
                "session_meta" => self.handle_session_meta(payload, ts, line_number),
                "turn_context" => self.handle_turn_context(payload),
                "response_item" => self.handle_response_item(payload, ts, line_number),
                "event_msg" => self.handle_event_msg(payload, ts, line_number),
                _ => {}
            }
        }

        CodexParseResult {
            events: std::mem::take(&mut self.events),
            gaps: std::mem::take(&mut self.gaps),
        }
    }

    fn checkpoint(&self) -> CodexCheckpoint {
        CodexCheckpoint {
            session_id: self.session_id.clone(),
            provider: self.provider.clone(),
            parent_ref: self.parent_ref.clone(),
            git_branch: self.git_branch.clone(),
            git_commit: self.git_commit.clone(),
            current_model: self.current_model.clone(),
            current_cwd: self.current_cwd.clone(),
            call_names: self.call_names.clone(),
        }
    }

    fn handle_session_meta(&mut self, payload: Option<&Value>, ts: &str, line_number: u64) {
        let Some(payload) = payload else {
            self.gap(line_number, "session_meta missing payload".to_string());
            return;
        };
        let Some(id) = payload.get("id").and_then(Value::as_str) else {
            self.gap(line_number, "session_meta missing payload.id".to_string());
            return;
        };
        let Some(cwd) = payload.get("cwd").and_then(Value::as_str) else {
            self.gap(line_number, "session_meta missing payload.cwd".to_string());
            return;
        };

        self.session_id = Some(id.to_string());
        self.current_cwd = Some(cwd.to_string());
        if let Some(provider) = payload.get("model_provider").and_then(Value::as_str) {
            self.provider = provider.to_string();
        }
        if let Some(git) = payload.get("git") {
            self.git_branch = git
                .get("branch")
                .and_then(Value::as_str)
                .map(str::to_string);
            self.git_commit = git
                .get("commit_hash")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        self.parent_ref = subagent_marker(payload);

        if let Some(event) = self.build_event(
            ts,
            line_number,
            EventKind::SessionStart,
            Tool {
                name: "session".to_string(),
                input_summary: String::new(),
            },
            Usage::default(),
        ) {
            self.events.push(event);
        }
    }

    fn handle_turn_context(&mut self, payload: Option<&Value>) {
        let Some(payload) = payload else { return };
        if let Some(model) = payload.get("model").and_then(Value::as_str) {
            self.current_model = Some(model.to_string());
        }
        if let Some(cwd) = payload.get("cwd").and_then(Value::as_str) {
            self.current_cwd = Some(cwd.to_string());
        }
    }

    fn handle_response_item(&mut self, payload: Option<&Value>, ts: &str, line_number: u64) {
        let Some(payload) = payload else {
            self.gap(line_number, "response_item missing payload".to_string());
            return;
        };
        match payload.get("type").and_then(Value::as_str) {
            Some("function_call") => self.handle_function_call(payload, ts, line_number),
            Some("function_call_output") => {
                self.handle_function_call_output(payload, ts, line_number);
            }
            _ => {}
        }
    }

    fn handle_function_call(&mut self, payload: &Value, ts: &str, line_number: u64) {
        let name = payload
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("function_call")
            .to_string();
        let call_id = payload.get("call_id").and_then(Value::as_str);
        if let Some(call_id) = call_id {
            self.call_names.insert(call_id.to_string(), name.clone());
        }

        let raw_arguments = payload
            .get("arguments")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let decoded = if raw_arguments.is_empty() {
            None
        } else {
            match serde_json::from_str::<Value>(raw_arguments) {
                Ok(value) => Some(value),
                Err(err) => {
                    self.gap(
                        line_number,
                        format!("malformed function_call.arguments JSON: {err}"),
                    );
                    None
                }
            }
        };

        let input_summary = summarize_arguments(decoded.as_ref(), raw_arguments);
        if let Some(event) = self.build_event(
            ts,
            line_number,
            EventKind::ToolCall,
            Tool {
                name,
                input_summary,
            },
            Usage::default(),
        ) {
            self.events.push(event);
        }

        let cmd = decoded
            .as_ref()
            .and_then(|value| value.get("cmd"))
            .and_then(Value::as_str);
        let workdir = decoded
            .as_ref()
            .and_then(|value| value.get("workdir"))
            .and_then(Value::as_str);
        if let Some(cmd) = cmd.filter(|cmd| is_git_commit_command(cmd)) {
            let message = self.extract_commit_message(cmd, workdir, line_number);
            if let Some(event) = self.build_event(
                ts,
                line_number,
                EventKind::CommitEvidence,
                Tool {
                    name: "git commit".to_string(),
                    input_summary: message.as_deref().map_or_else(String::new, truncate),
                },
                Usage::default(),
            ) {
                self.events.push(event);
            }
        }
    }

    fn handle_function_call_output(&mut self, payload: &Value, ts: &str, line_number: u64) {
        let call_id = payload
            .get("call_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let name = self
            .call_names
            .get(call_id)
            .cloned()
            .unwrap_or_else(|| "function_call_output".to_string());
        let output = payload
            .get("output")
            .and_then(Value::as_str)
            .unwrap_or_default();

        if let Some(event) = self.build_event(
            ts,
            line_number,
            EventKind::ToolResult,
            Tool {
                name,
                input_summary: truncate(output),
            },
            Usage::default(),
        ) {
            self.events.push(event);
        }
    }

    fn handle_event_msg(&mut self, payload: Option<&Value>, ts: &str, line_number: u64) {
        let Some(payload) = payload else {
            self.gap(line_number, "event_msg missing payload".to_string());
            return;
        };
        if payload.get("type").and_then(Value::as_str) != Some("token_count") {
            return;
        }

        let rate_limits = payload
            .get("rate_limits")
            .or_else(|| payload.pointer("/info/rate_limits"));
        let Some(rate_limits) = rate_limits else {
            // token_count without rate_limits is common (early turns); not a gap.
            return;
        };

        let usage = payload
            .pointer("/info/last_token_usage")
            .map(|last| Usage {
                input_tokens: last
                    .get("input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or_default(),
                output_tokens: last
                    .get("output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or_default(),
                cost_usd: None,
            })
            .unwrap_or_default();

        let input_summary = serde_json::to_string(rate_limits)
            .map_or_else(|_| String::new(), |json| truncate(&json));
        if let Some(event) = self.build_event(
            ts,
            line_number,
            EventKind::Quota,
            Tool {
                name: "rate_limits".to_string(),
                input_summary,
            },
            usage,
        ) {
            self.events.push(event);
        }
    }

    fn extract_commit_message(
        &mut self,
        cmd: &str,
        workdir: Option<&str>,
        line_number: u64,
    ) -> Option<String> {
        if let Some(message) = shell_flag_value(cmd, "-m") {
            return Some(
                heredoc_message(&message)
                    .unwrap_or_else(|| trim_commit_message(&message).to_string()),
            );
        }

        if let Some(path) = shell_flag_value(cmd, "-F") {
            let resolved = resolve_commit_message_path(&path, workdir);
            match fs::read_to_string(&resolved) {
                Ok(contents) => Some(trim_commit_message(&contents).to_string()),
                Err(err) => {
                    self.gap(
                        line_number,
                        format!(
                            "unreadable commit message file {}: {err}",
                            resolved.display()
                        ),
                    );
                    None
                }
            }
        } else {
            None
        }
    }

    fn build_event(
        &mut self,
        ts: &str,
        line_number: u64,
        kind: EventKind,
        tool: Tool,
        usage: Usage,
    ) -> Option<Event> {
        let Some(session_id) = self.session_id.clone() else {
            self.gap(
                line_number,
                "no session_meta seen before this record".to_string(),
            );
            return None;
        };
        let cwd = self.current_cwd.clone().unwrap_or_default();

        Some(Event {
            ts: ts.to_string(),
            source: Source::Codex,
            kind,
            session_id,
            parent_ref: self.parent_ref.clone(),
            agent: Agent {
                model: self.current_model.clone().unwrap_or_default(),
                provider: self.provider.clone(),
                harness: "codex".to_string(),
                tier: None,
            },
            repo: Repo {
                cwd,
                git_branch: self.git_branch.clone(),
                git_commit: self.git_commit.clone(),
            },
            tool,
            usage,
            raw_ref: RawRef {
                path: self.path.to_string(),
                line: line_number,
            },
        })
    }

    fn gap(&mut self, line: u64, reason: String) {
        self.gaps.push(CodexGap {
            path: self.path.to_string(),
            line,
            reason,
        });
    }
}

/// Parse one Codex rollout transcript string.
#[must_use]
pub fn parse_str(path: &str, contents: &str) -> CodexParseResult {
    let mut parser = RolloutParser::new(path, contents);
    parser.parse()
}

pub(crate) fn parse_incremental(
    path: &str,
    contents: &str,
    first_line: u64,
    checkpoint: CodexCheckpoint,
) -> (CodexParseResult, CodexCheckpoint) {
    let mut parser = RolloutParser::from_checkpoint(path, contents, first_line, checkpoint);
    let parsed = parser.parse();
    (parsed, parser.checkpoint())
}

/// Discover Codex rollout JSONL files below a sessions root (recursive).
///
/// Codex lays rollouts out as `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`; a
/// recursive walk for `.jsonl` files matches that nesting without hard-coding
/// the year/month/day structure. Files are returned sorted for stable ordering.
pub fn discover_rollout_files(root: &Path) -> io::Result<Vec<PathBuf>> {
    let result = discover_rollout_files_with_gaps(root)?;
    log_discovery_gaps(&result.gaps);
    Ok(result.files)
}

pub(crate) fn discover_rollout_files_with_gaps(root: &Path) -> io::Result<DiscoveryResult> {
    let mut files = Vec::new();
    let mut gaps = Vec::new();
    visit_jsonl(root, &mut files, &mut gaps)?;
    files.sort();
    Ok(DiscoveryResult { files, gaps })
}

fn visit_jsonl(
    path: &Path,
    files: &mut Vec<PathBuf>,
    gaps: &mut Vec<crate::sources::DiscoveryGap>,
) -> io::Result<()> {
    if path.is_file() {
        if path.extension().and_then(OsStr::to_str) == Some("jsonl") {
            files.push(path.to_path_buf());
        }
        return Ok(());
    }
    if !path.is_dir() {
        return Ok(());
    }
    for child in read_dir_entries(path, gaps)? {
        if let Err(err) = visit_jsonl(&child, files, gaps) {
            gaps.push(crate::sources::DiscoveryGap {
                path: child,
                reason: format!("unreadable discovery path: {err}"),
            });
        }
    }
    Ok(())
}

/// Derive the `thread_source:"subagent"` marker (per the shared ingestion event
/// model's `session_meta.payload.thread_source` field) into a distinct,
/// non-dropped `parent_ref` tag. Enriched with `source.subagent.other` when
/// present (e.g. `"subagent:guardian"`); empty (top-level thread) otherwise.
fn subagent_marker(session_meta_payload: &Value) -> String {
    let Some(thread_source) = session_meta_payload
        .get("thread_source")
        .and_then(Value::as_str)
    else {
        return String::new();
    };
    let other = session_meta_payload.pointer("/source/subagent/other").and_then(Value::as_str);
    match other {
        Some(other) => format!("{thread_source}:{other}"),
        None => thread_source.to_string(),
    }
}

fn summarize_arguments(decoded: Option<&Value>, raw_arguments: &str) -> String {
    let Some(decoded) = decoded else {
        return truncate(raw_arguments);
    };
    for key in ["cmd", "command", "description", "prompt"] {
        if let Some(value) = decoded.get(key).and_then(Value::as_str) {
            return truncate(value);
        }
    }
    serde_json::to_string(decoded).map_or_else(|_| String::new(), |json| truncate(&json))
}

fn is_git_commit_command(command: &str) -> bool {
    command.contains("git commit")
}

fn shell_flag_value(command: &str, flag: &str) -> Option<String> {
    let words = shell_words(command);
    words
        .windows(2)
        .find_map(|window| (window[0] == flag).then(|| window[1].clone()))
}

fn shell_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut chars = input.chars();
    let mut in_single = false;
    let mut in_double = false;
    let mut saw_word = false;

    while let Some(ch) = chars.next() {
        match ch {
            '\'' if !in_double => {
                in_single = !in_single;
                saw_word = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                saw_word = true;
            }
            '\\' if !in_single => {
                if let Some(next) = chars.next() {
                    current.push(next);
                    saw_word = true;
                }
            }
            ch if ch.is_whitespace() && !in_single && !in_double => {
                if saw_word {
                    words.push(std::mem::take(&mut current));
                    saw_word = false;
                }
            }
            _ => {
                current.push(ch);
                saw_word = true;
            }
        }
    }

    if saw_word {
        words.push(current);
    }

    words
}

fn heredoc_message(value: &str) -> Option<String> {
    let marker_start = value.find("<<")? + 2;
    let rest = value[marker_start..].trim_start();
    let (marker, after_marker) = heredoc_marker(rest)?;
    let body_start = after_marker.find('\n')? + 1;
    let body = &after_marker[body_start..];
    let mut lines = Vec::new();

    for line in body.lines() {
        if line.trim() == marker {
            return Some(lines.join("\n"));
        }
        lines.push(line);
    }

    None
}

fn heredoc_marker(rest: &str) -> Option<(&str, &str)> {
    let first = rest.chars().next()?;
    if first == '\'' || first == '"' {
        let marker_body = &rest[first.len_utf8()..];
        let end = marker_body.find(first)?;
        let marker = &marker_body[..end];
        let after = &marker_body[end + first.len_utf8()..];
        return Some((marker, after));
    }

    let end = rest
        .find(|ch: char| ch.is_whitespace())
        .unwrap_or(rest.len());
    Some((&rest[..end], &rest[end..]))
}

fn resolve_commit_message_path(path: &str, workdir: Option<&str>) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        workdir.map_or_else(|| path.to_path_buf(), |workdir| Path::new(workdir).join(path))
    }
}

fn trim_commit_message(message: &str) -> &str {
    message.trim_end_matches(['\r', '\n'])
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

    const SESSION_PATH: &str = "tests/fixtures/codex/session.jsonl";
    const SESSION_JSONL: &str = include_str!("../../tests/fixtures/codex/session.jsonl");
    const SUBAGENT_PATH: &str = "tests/fixtures/codex/subagent-guardian.jsonl";
    const SUBAGENT_JSONL: &str =
        include_str!("../../tests/fixtures/codex/subagent-guardian.jsonl");

    #[test]
    fn parse_str_emits_codex_core_event_kinds() {
        let result = parse_str(SESSION_PATH, SESSION_JSONL);

        assert!(
            result
                .events
                .iter()
                .any(|e| e.kind == EventKind::SessionStart)
        );
        assert!(result.events.iter().any(|e| e.kind == EventKind::ToolCall));
        assert!(
            result
                .events
                .iter()
                .any(|e| e.kind == EventKind::ToolResult)
        );
        assert!(
            result
                .events
                .iter()
                .any(|e| e.kind == EventKind::CommitEvidence)
        );
        assert!(result.events.iter().any(|e| e.kind == EventKind::Quota));
        assert!(result.events.iter().all(|e| e.source == Source::Codex));
    }

    #[test]
    fn parse_str_extracts_git_baseline_from_session_meta() {
        let result = parse_str(SESSION_PATH, SESSION_JSONL);

        assert!(!result.events.is_empty());
        for event in &result.events {
            assert_eq!(
                event.repo.git_branch.as_deref(),
                Some("fixture-branch"),
                "every event should carry the session's git baseline branch"
            );
            assert_eq!(
                event.repo.git_commit.as_deref(),
                Some("deadbeefcafefeed0000000000000000000000"),
                "every event should carry the session's git baseline commit hash"
            );
        }
    }

    #[test]
    fn parse_str_carries_session_id_and_cwd_on_every_event() {
        let result = parse_str(SESSION_PATH, SESSION_JSONL);

        assert!(!result.events.is_empty());
        for event in &result.events {
            assert_eq!(event.session_id, "session-fixture-codex");
            assert_eq!(event.repo.cwd, "/Users/tfinklea/git/hindsight-fixture");
        }
    }

    #[test]
    fn parse_str_picks_up_model_from_turn_context() {
        let result = parse_str(SESSION_PATH, SESSION_JSONL);

        let tool_call = result
            .events
            .iter()
            .find(|e| e.kind == EventKind::ToolCall)
            .expect("at least one tool_call");
        assert_eq!(tool_call.agent.model, "gpt-5.4");
        assert_eq!(tool_call.agent.provider, "openai");
        assert_eq!(tool_call.agent.harness, "codex");
    }

    #[test]
    fn parse_str_decodes_json_string_arguments_for_exec_command() {
        let result = parse_str(SESSION_PATH, SESSION_JSONL);

        let status_call = result
            .events
            .iter()
            .find(|e| e.kind == EventKind::ToolCall && e.tool.input_summary == "git status --short")
            .expect("exec_command arguments string must be decoded to recover cmd");
        assert_eq!(status_call.tool.name, "exec_command");
    }

    #[test]
    fn parse_str_falls_back_to_serialized_arguments_for_non_cmd_tools() {
        let result = parse_str(SESSION_PATH, SESSION_JSONL);

        let mcp_call = result
            .events
            .iter()
            .find(|e| e.tool.name == "mcp__github__get_repository")
            .expect("mcp tool call present");
        assert!(mcp_call.tool.input_summary.contains("\"owner\":\"example\""));
    }

    #[test]
    fn parse_str_extracts_commit_messages_from_all_supported_patterns() {
        let result = parse_str(SESSION_PATH, SESSION_JSONL);
        let messages: Vec<&str> = result
            .events
            .iter()
            .filter(|e| e.kind == EventKind::CommitEvidence)
            .map(|e| e.tool.input_summary.as_str())
            .collect();

        assert!(messages.contains(&"hindsight-m2-codex: inline parser"));
        assert!(
            messages.contains(&"hindsight-m2-codex: heredoc parser\n\nBody from heredoc fixture.")
        );
        assert!(messages.contains(&"hindsight-m2-codex: file parser\n\nBody from file fixture."));
        assert!(
            messages.contains(&""),
            "missing -F target should emit evidence without inventing a message"
        );
    }

    #[test]
    fn parse_str_reports_gap_when_commit_message_file_is_unreadable() {
        let result = parse_str(SESSION_PATH, SESSION_JSONL);

        let gap = result
            .gaps
            .iter()
            .find(|g| g.reason.contains("unreadable commit message file"))
            .expect("missing -F target should be reported as a gap");
        assert_eq!(gap.path, SESSION_PATH);
        assert!(gap.reason.contains("missing-commit-message.txt"));
    }

    #[test]
    fn parse_str_captures_rate_limits_as_quota_event() {
        let result = parse_str(SESSION_PATH, SESSION_JSONL);

        let quota = result
            .events
            .iter()
            .find(|e| e.kind == EventKind::Quota)
            .expect("token_count.rate_limits must emit a quota event");
        assert_eq!(quota.tool.name, "rate_limits");
        assert!(quota.tool.input_summary.contains("\"limit_id\":\"codex\""));
        assert!(quota.tool.input_summary.contains("\"used_percent\":7.0"));
        assert_eq!(quota.usage.input_tokens, 120);
        assert_eq!(quota.usage.output_tokens, 15);
    }

    #[test]
    fn parse_str_populates_raw_ref_on_every_event() {
        let result = parse_str(SESSION_PATH, SESSION_JSONL);

        assert!(!result.events.is_empty());
        for event in &result.events {
            assert_eq!(event.raw_ref.path, SESSION_PATH);
            assert!(event.raw_ref.line > 0);
        }
    }

    #[test]
    fn parse_str_leaves_parent_ref_empty_for_top_level_threads() {
        let result = parse_str(SESSION_PATH, SESSION_JSONL);

        assert!(!result.events.is_empty());
        for event in &result.events {
            assert_eq!(event.parent_ref, "");
        }
    }

    #[test]
    fn parse_str_tags_subagent_guardian_threads_without_dropping_events() {
        let result = parse_str(SUBAGENT_PATH, SUBAGENT_JSONL);

        assert!(
            !result.events.is_empty(),
            "guardian-judge subagent thread events must not be dropped"
        );
        for event in &result.events {
            assert_eq!(
                event.parent_ref, "subagent:guardian",
                "every event in a thread_source:subagent session must carry the marker"
            );
        }
        assert!(result.events.iter().any(|e| e.kind == EventKind::SessionStart));
        assert!(result.events.iter().any(|e| e.kind == EventKind::ToolCall));
        assert!(result.events.iter().any(|e| e.kind == EventKind::ToolResult));
    }

    #[test]
    fn parse_str_records_malformed_lines_as_gaps_and_keeps_parsing() {
        let input = format!("not json\n{}", SESSION_JSONL.lines().next().unwrap());

        let result = parse_str("tests/fixtures/codex/malformed.jsonl", &input);

        assert_eq!(result.gaps.len(), 1);
        assert_eq!(result.gaps[0].line, 1);
        assert!(result.gaps[0].reason.contains("malformed JSON"));
        assert!(result.events.iter().any(|event| event.raw_ref.line == 2));
    }

    #[test]
    fn parse_str_gaps_records_seen_before_any_session_meta() {
        let output_only = SESSION_JSONL
            .lines()
            .nth(3)
            .expect("fixture has a function_call_output line");

        let result = parse_str("tests/fixtures/codex/orphan.jsonl", output_only);

        assert!(result.events.is_empty());
        assert_eq!(result.gaps.len(), 1);
        assert!(result.gaps[0].reason.contains("no session_meta seen"));
    }

    #[test]
    fn discover_rollout_files_walks_the_fixtures_root_for_jsonl() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex");

        let files = discover_rollout_files(&root).expect("discover fixtures");

        let names: Vec<String> = files
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
            .collect();
        assert!(names.contains(&"session.jsonl".to_string()));
        assert!(names.contains(&"subagent-guardian.jsonl".to_string()));
        // Non-transcript sidecars are excluded.
        assert!(!names.contains(&"commit-message.txt".to_string()));
    }

    #[test]
    fn discover_rollout_files_missing_root_yields_empty_not_an_error() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/codex/does-not-exist");

        let files = discover_rollout_files(&root).expect("missing root is not a fatal error");
        assert!(files.is_empty());
    }
}

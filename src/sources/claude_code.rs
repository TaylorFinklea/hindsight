//! Claude Code session JSONL parser — `~/.claude/projects/<slug>/<sessionId>.jsonl` (M1).

use crate::event::{Agent, Event, EventKind, RawRef, Repo, Source, Tool, Usage};
use crate::sources::{DiscoveryResult, log_discovery_gaps, read_dir_entries};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// A parser gap discovered while reading Claude Code transcript records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeCodeGap {
    /// Source path where the gap was discovered.
    pub path: String,
    /// 1-based source line. Metadata-file gaps use line `1` when the whole file is malformed.
    pub line: u64,
    /// Human-readable reason to surface in the recap gaps section.
    pub reason: String,
}

/// Events plus per-record gaps produced by the Claude Code parser.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeCodeParseResult {
    /// Normalized events emitted from transcript records.
    pub events: Vec<Event>,
    /// Non-fatal gaps emitted for malformed records, unresolved joins, or unreadable commit files.
    pub gaps: Vec<ClaudeCodeGap>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClaudeCodeCheckpoint {
    tool_names: HashMap<String, String>,
    session_started: bool,
    current_model: Option<String>,
}

/// One transcript payload for the pure parser core.
#[derive(Debug, Clone, Copy)]
pub struct ClaudeCodeTranscript<'a> {
    /// Display path used in each event's `raw_ref`.
    pub path: &'a str,
    /// JSONL transcript contents.
    pub contents: &'a str,
    /// Optional path to a sibling subagent metadata JSON file.
    pub meta_path: Option<&'a str>,
    /// Optional sibling subagent metadata JSON contents.
    pub meta_contents: Option<&'a str>,
}

/// Pure parser options.
#[derive(Debug, Clone, Copy, Default)]
pub struct ParseOptions<'a> {
    /// Base directory for resolving relative `git commit -F <path>` fixture paths.
    pub commit_message_base: Option<&'a Path>,
}

struct MetaJoin {
    path: String,
    line: u64,
    tool_use_id: String,
}

struct ParsedTranscript {
    events: Vec<Event>,
    gaps: Vec<ClaudeCodeGap>,
    parent_tool_use_ids: HashSet<String>,
}

struct TranscriptParser<'a> {
    path: &'a str,
    contents: &'a str,
    first_line: u64,
    parent_ref: String,
    options: ParseOptions<'a>,
    events: Vec<Event>,
    gaps: Vec<ClaudeCodeGap>,
    tool_names: HashMap<String, String>,
    parent_tool_use_ids: HashSet<String>,
    session_started: bool,
    current_model: Option<String>,
}

impl<'a> TranscriptParser<'a> {
    fn new(
        path: &'a str,
        contents: &'a str,
        parent_ref: String,
        options: ParseOptions<'a>,
    ) -> Self {
        Self::from_checkpoint(
            path,
            contents,
            1,
            parent_ref,
            options,
            ClaudeCodeCheckpoint::default(),
        )
    }

    fn from_checkpoint(
        path: &'a str,
        contents: &'a str,
        first_line: u64,
        parent_ref: String,
        options: ParseOptions<'a>,
        checkpoint: ClaudeCodeCheckpoint,
    ) -> Self {
        Self {
            path,
            contents,
            first_line,
            parent_ref,
            options,
            events: Vec::new(),
            gaps: Vec::new(),
            tool_names: checkpoint.tool_names,
            parent_tool_use_ids: HashSet::new(),
            session_started: checkpoint.session_started,
            current_model: checkpoint.current_model,
        }
    }

    fn parse(&mut self) -> ParsedTranscript {
        let contents = self.contents;
        for (index, line) in contents.lines().enumerate() {
            let line_number = one_based_line(index).saturating_add(self.first_line.saturating_sub(1));
            if line.trim().is_empty() {
                continue;
            }
            let value = match serde_json::from_str::<Value>(line) {
                Ok(value) => value,
                Err(err) => {
                    self.gap(line_number, format!("malformed JSON: {err}"));
                    continue;
                }
            };

            if !self.session_started {
                if let Some(event) = self.build_event(
                    &value,
                    line_number,
                    EventKind::SessionStart,
                    Tool {
                        name: "session".to_string(),
                        input_summary: String::new(),
                    },
                    Usage::default(),
                ) {
                    self.events.push(event);
                    self.session_started = true;
                }
            }

            self.parse_message_record(&value, line_number);
        }

        ParsedTranscript {
            events: std::mem::take(&mut self.events),
            gaps: std::mem::take(&mut self.gaps),
            parent_tool_use_ids: std::mem::take(&mut self.parent_tool_use_ids),
        }
    }

    fn checkpoint(&self) -> ClaudeCodeCheckpoint {
        ClaudeCodeCheckpoint {
            tool_names: self.tool_names.clone(),
            session_started: self.session_started,
            current_model: self.current_model.clone(),
        }
    }

    fn parse_message_record(&mut self, record: &Value, line_number: u64) {
        let Some(message) = record.get("message") else {
            return;
        };
        let usage = usage_from_message(message);
        let Some(content) = message.get("content") else {
            return;
        };

        match content {
            Value::String(text) => self.push_message_event(record, line_number, text, usage),
            Value::Array(items) => {
                let text = items
                    .iter()
                    .filter_map(|item| item.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.is_empty() {
                    self.push_message_event(record, line_number, &text, usage.clone());
                }

                for item in items {
                    match item.get("type").and_then(Value::as_str) {
                        Some("tool_use") => {
                            self.push_tool_call(record, item, line_number, usage.clone());
                        }
                        Some("tool_result") => self.push_tool_result(record, item, line_number),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn push_message_event(&mut self, record: &Value, line_number: u64, text: &str, usage: Usage) {
        if let Some(event) = self.build_event(
            record,
            line_number,
            EventKind::Message,
            Tool {
                name: "message".to_string(),
                input_summary: truncate(text),
            },
            usage,
        ) {
            self.events.push(event);
        }
    }

    fn push_tool_call(&mut self, record: &Value, item: &Value, line_number: u64, usage: Usage) {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("tool_use")
            .to_string();
        if let Some(id) = item.get("id").and_then(Value::as_str) {
            self.tool_names.insert(id.to_string(), name.clone());
            if self.parent_ref.is_empty() {
                self.parent_tool_use_ids.insert(id.to_string());
            }
        }

        let input = item.get("input");
        let input_summary = summarize_tool_input(input);
        if let Some(event) = self.build_event(
            record,
            line_number,
            EventKind::ToolCall,
            Tool {
                name,
                input_summary,
            },
            usage.clone(),
        ) {
            self.events.push(event);
        }

        if let Some(command) = input
            .and_then(|input| input.get("command"))
            .and_then(Value::as_str)
            .filter(|command| is_git_commit_command(command))
        {
            let message = self.extract_commit_message(command, line_number);
            if let Some(event) = self.build_event(
                record,
                line_number,
                EventKind::CommitEvidence,
                Tool {
                    name: "git commit".to_string(),
                    input_summary: message.as_deref().map_or_else(String::new, truncate),
                },
                usage,
            ) {
                self.events.push(event);
            }
        }
    }

    fn push_tool_result(&mut self, record: &Value, item: &Value, line_number: u64) {
        let tool_use_id = item
            .get("tool_use_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let name = self
            .tool_names
            .get(tool_use_id)
            .cloned()
            .unwrap_or_else(|| "tool_result".to_string());
        let content = item
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Some(event) = self.build_event(
            record,
            line_number,
            EventKind::ToolResult,
            Tool {
                name,
                input_summary: truncate(content),
            },
            Usage::default(),
        ) {
            self.events.push(event);
        }
    }

    fn extract_commit_message(&mut self, command: &str, line_number: u64) -> Option<String> {
        if let Some(message) = shell_flag_value(command, "-m") {
            return Some(
                heredoc_message(&message)
                    .unwrap_or_else(|| trim_commit_message(&message).to_string()),
            );
        }

        if let Some(path) = shell_flag_value(command, "-F") {
            let resolved = resolve_commit_message_path(&path, self.options.commit_message_base);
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
        record: &Value,
        line_number: u64,
        kind: EventKind,
        tool: Tool,
        usage: Usage,
    ) -> Option<Event> {
        let Some(ts) = required_str(record, "timestamp") else {
            self.gap(line_number, "missing timestamp".to_string());
            return None;
        };
        let Some(session_id) = required_str(record, "sessionId") else {
            self.gap(line_number, "missing sessionId".to_string());
            return None;
        };
        let Some(cwd) = required_str(record, "cwd") else {
            self.gap(line_number, "missing cwd".to_string());
            return None;
        };
        let model = if let Some(model) = record.pointer("/message/model").and_then(Value::as_str) {
            self.current_model = Some(model.to_string());
            model.to_string()
        } else {
            self.current_model.clone().unwrap_or_default()
        };

        Some(Event {
            ts: ts.to_string(),
            source: Source::ClaudeCode,
            kind,
            session_id: session_id.to_string(),
            parent_ref: self.parent_ref.clone(),
            agent: Agent {
                model,
                provider: "anthropic".to_string(),
                harness: "claude-code".to_string(),
                tier: None,
            },
            repo: Repo {
                cwd: cwd.to_string(),
                git_branch: record
                    .get("gitBranch")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                git_commit: None,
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
        self.gaps.push(ClaudeCodeGap {
            path: self.path.to_string(),
            line,
            reason,
        });
    }
}

/// Parse one Claude Code transcript string with default options.
#[must_use]
pub fn parse_str(path: &str, contents: &str) -> ClaudeCodeParseResult {
    parse_transcripts(
        &[ClaudeCodeTranscript {
            path,
            contents,
            meta_path: None,
            meta_contents: None,
        }],
        ParseOptions::default(),
    )
}

pub(crate) fn parse_incremental(
    path: &str,
    contents: &str,
    first_line: u64,
    checkpoint: ClaudeCodeCheckpoint,
) -> (ClaudeCodeParseResult, ClaudeCodeCheckpoint) {
    let mut parser = TranscriptParser::from_checkpoint(
        path,
        contents,
        first_line,
        String::new(),
        ParseOptions::default(),
        checkpoint,
    );
    let parsed = parser.parse();
    (
        ClaudeCodeParseResult {
            events: parsed.events,
            gaps: parsed.gaps,
        },
        parser.checkpoint(),
    )
}

/// Parse one or more Claude Code transcript strings, including optional subagent metadata joins.
#[must_use]
pub fn parse_transcripts(
    transcripts: &[ClaudeCodeTranscript<'_>],
    options: ParseOptions<'_>,
) -> ClaudeCodeParseResult {
    let mut result = ClaudeCodeParseResult::default();
    let mut parent_tool_use_ids = HashSet::new();
    let mut meta_joins = Vec::new();

    for transcript in transcripts {
        let parent_ref = parent_ref_from_meta(transcript, &mut result.gaps);
        if let Some(tool_use_id) = parent_ref.as_ref() {
            meta_joins.push(MetaJoin {
                path: transcript.meta_path.unwrap_or(transcript.path).to_string(),
                line: 1,
                tool_use_id: tool_use_id.clone(),
            });
        }

        let parsed = TranscriptParser::new(
            transcript.path,
            transcript.contents,
            parent_ref.unwrap_or_default(),
            options,
        )
        .parse();
        parent_tool_use_ids.extend(parsed.parent_tool_use_ids);
        result.events.extend(parsed.events);
        result.gaps.extend(parsed.gaps);
    }

    for join in meta_joins {
        if !parent_tool_use_ids.contains(&join.tool_use_id) {
            result.gaps.push(ClaudeCodeGap {
                path: join.path,
                line: join.line,
                reason: format!("unresolved subagent toolUseId {}", join.tool_use_id),
            });
        }
    }

    result
}

/// Discover transcript JSONL files below a Claude Code project root, skipping sidecar/noise paths.
pub fn discover_transcript_files(root: &Path) -> io::Result<Vec<PathBuf>> {
    let result = discover_transcript_files_with_gaps(root)?;
    log_discovery_gaps(&result.gaps);
    Ok(result.files)
}

pub(crate) fn discover_transcript_files_with_gaps(
    root: &Path,
) -> io::Result<DiscoveryResult> {
    let mut files = Vec::new();
    let mut gaps = Vec::new();
    visit_transcript_files(root, &mut files, &mut gaps)?;
    files.sort();
    Ok(DiscoveryResult { files, gaps })
}

/// Return whether a path is a Claude Code transcript file rather than sidecar/noise data.
#[must_use]
pub fn is_transcript_path(path: &Path) -> bool {
    if path.components().any(is_noise_component) {
        return false;
    }
    let Some(file_name) = path.file_name().and_then(OsStr::to_str) else {
        return false;
    };
    file_name != "bridge-pointer.json"
        && !file_name.ends_with(".meta.json")
        && path.extension().and_then(OsStr::to_str) == Some("jsonl")
}

fn parent_ref_from_meta(
    transcript: &ClaudeCodeTranscript<'_>,
    gaps: &mut Vec<ClaudeCodeGap>,
) -> Option<String> {
    let meta_contents = transcript.meta_contents?;
    let meta_path = transcript.meta_path.unwrap_or(transcript.path);
    match serde_json::from_str::<Value>(meta_contents) {
        Ok(value) => value
            .get("toolUseId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                gaps.push(ClaudeCodeGap {
                    path: meta_path.to_string(),
                    line: 1,
                    reason: "missing subagent toolUseId".to_string(),
                });
                None
            }),
        Err(err) => {
            gaps.push(ClaudeCodeGap {
                path: meta_path.to_string(),
                line: 1,
                reason: format!("malformed subagent meta JSON: {err}"),
            });
            None
        }
    }
}

fn visit_transcript_files(
    path: &Path,
    files: &mut Vec<PathBuf>,
    gaps: &mut Vec<crate::sources::DiscoveryGap>,
) -> io::Result<()> {
    if path.components().any(is_noise_component) {
        return Ok(());
    }
    if path.is_file() {
        if is_transcript_path(path) {
            files.push(path.to_path_buf());
        }
        return Ok(());
    }
    if !path.is_dir() {
        return Ok(());
    }

    for child in read_dir_entries(path, gaps)? {
        if let Err(err) = visit_transcript_files(&child, files, gaps) {
            gaps.push(crate::sources::DiscoveryGap {
                path: child,
                reason: format!("unreadable discovery path: {err}"),
            });
        }
    }
    Ok(())
}

fn is_noise_component(component: Component<'_>) -> bool {
    matches!(
        component,
        Component::Normal(name) if name == OsStr::new("memory") || name == OsStr::new("tool-results")
    )
}

fn required_str<'a>(record: &'a Value, field: &str) -> Option<&'a str> {
    record.get(field).and_then(Value::as_str)
}

fn usage_from_message(message: &Value) -> Usage {
    let usage = message.get("usage");
    Usage {
        input_tokens: usage
            .and_then(|usage| usage.get("input_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        output_tokens: usage
            .and_then(|usage| usage.get("output_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        cost_usd: None,
    }
}

fn summarize_tool_input(input: Option<&Value>) -> String {
    let Some(input) = input else {
        return String::new();
    };
    for key in ["command", "description", "prompt"] {
        if let Some(value) = input.get(key).and_then(Value::as_str) {
            return truncate(value);
        }
    }
    serde_json::to_string(input).map_or_else(|_| String::new(), |json| truncate(&json))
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

fn resolve_commit_message_path(path: &str, base: Option<&Path>) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.map_or_else(|| path.to_path_buf(), |base| base.join(path))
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
    use std::path::Path;

    const PARENT_PATH: &str = "tests/fixtures/claude-code/parent.jsonl";
    const SUBAGENT_PATH: &str = "tests/fixtures/claude-code/subagents/agent-sanitized.jsonl";
    const SUBAGENT_META_PATH: &str =
        "tests/fixtures/claude-code/subagents/agent-sanitized.meta.json";
    const PARENT_JSONL: &str = include_str!("../../tests/fixtures/claude-code/parent.jsonl");
    const SUBAGENT_JSONL: &str =
        include_str!("../../tests/fixtures/claude-code/subagents/agent-sanitized.jsonl");
    const SUBAGENT_META: &str =
        include_str!("../../tests/fixtures/claude-code/subagents/agent-sanitized.meta.json");

    fn parse_fixture_set() -> ClaudeCodeParseResult {
        parse_transcripts(
            &[
                ClaudeCodeTranscript {
                    path: PARENT_PATH,
                    contents: PARENT_JSONL,
                    meta_path: None,
                    meta_contents: None,
                },
                ClaudeCodeTranscript {
                    path: SUBAGENT_PATH,
                    contents: SUBAGENT_JSONL,
                    meta_path: Some(SUBAGENT_META_PATH),
                    meta_contents: Some(SUBAGENT_META),
                },
            ],
            ParseOptions {
                commit_message_base: Some(Path::new("tests/fixtures/claude-code")),
            },
        )
    }

    #[test]
    fn parse_transcripts_emits_claude_code_core_event_kinds() {
        let result = parse_fixture_set();

        assert_eq!(
            result.gaps.len(),
            1,
            "only the unreadable -F fixture should be a gap"
        );
        assert!(
            result
                .events
                .iter()
                .any(|e| e.kind == EventKind::SessionStart)
        );
        assert!(result.events.iter().any(|e| e.kind == EventKind::Message));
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
        assert!(result.events.iter().all(|e| e.source == Source::ClaudeCode));
    }

    #[test]
    fn parse_transcripts_carries_cwd_and_branch_on_every_event() {
        let result = parse_fixture_set();

        assert!(!result.events.is_empty());
        for event in result.events {
            assert_eq!(event.repo.cwd, "/Users/tfinklea/git/hindsight-fixture");
            assert_eq!(event.repo.git_branch.as_deref(), Some("fixture-branch"));
        }
    }

    #[test]
    fn parse_transcripts_populates_raw_ref_on_every_event() {
        let result = parse_fixture_set();

        assert!(!result.events.is_empty());
        for event in result.events {
            assert!(!event.raw_ref.path.is_empty());
            assert!(event.raw_ref.line > 0);
        }
    }

    #[test]
    fn parse_transcripts_extracts_commit_messages_from_all_supported_patterns() {
        let result = parse_fixture_set();
        let messages: Vec<&str> = result
            .events
            .iter()
            .filter(|e| e.kind == EventKind::CommitEvidence)
            .map(|e| e.tool.input_summary.as_str())
            .collect();

        assert!(messages.contains(&"hindsight-m1: inline parser"));
        assert!(messages.contains(&"hindsight-m1: heredoc parser\n\nBody from heredoc fixture."));
        assert!(messages.contains(&"hindsight-m1: file parser\n\nBody from file fixture."));
        assert!(
            messages.contains(&""),
            "missing -F target should emit evidence without inventing a message"
        );
    }

    #[test]
    fn parse_transcripts_reports_gap_when_commit_message_file_is_unreadable() {
        let result = parse_fixture_set();

        assert_eq!(result.gaps.len(), 1);
        let gap = &result.gaps[0];
        assert_eq!(gap.path, PARENT_PATH);
        assert_eq!(gap.line, 8);
        assert!(gap.reason.contains("unreadable commit message file"));
        assert!(gap.reason.contains("missing-message.txt"));
    }

    #[test]
    fn parse_transcripts_joins_subagent_events_to_parent_tool_use() {
        let result = parse_fixture_set();

        assert!(result.events.iter().any(|event| {
            event.kind == EventKind::ToolCall
                && event.tool.name == "Task"
                && event
                    .tool
                    .input_summary
                    .contains("Run sanitized parser review")
        }));

        let subagent_events: Vec<_> = result
            .events
            .iter()
            .filter(|event| event.raw_ref.path == SUBAGENT_PATH)
            .collect();
        assert!(!subagent_events.is_empty());
        for event in subagent_events {
            assert_eq!(event.parent_ref, "toolu_fixture_subagent_parent");
        }
    }

    #[test]
    fn parse_str_records_malformed_lines_as_gaps_and_keeps_parsing() {
        let input = format!("not json\n{}", PARENT_JSONL.lines().next().unwrap());

        let result = parse_str("tests/fixtures/claude-code/malformed.jsonl", &input);

        assert_eq!(result.gaps.len(), 1);
        assert_eq!(result.gaps[0].line, 1);
        assert!(result.gaps[0].reason.contains("malformed JSON"));
        assert!(result.events.iter().any(|event| event.raw_ref.line == 2));
    }

    #[test]
    fn transcript_path_filter_skips_non_transcript_noise() {
        assert!(is_transcript_path(Path::new("session.jsonl")));
        assert!(is_transcript_path(Path::new(
            "subagents/agent-sanitized.jsonl"
        )));
        assert!(!is_transcript_path(Path::new("memory/anything.jsonl")));
        assert!(!is_transcript_path(Path::new("tool-results/result.jsonl")));
        assert!(!is_transcript_path(Path::new("bridge-pointer.json")));
        assert!(!is_transcript_path(Path::new(
            "subagents/agent-sanitized.meta.json"
        )));
    }
}

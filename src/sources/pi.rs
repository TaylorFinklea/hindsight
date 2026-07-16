//! pi session + observability JSONL parsers — `~/.pi/agent/{sessions,logs}/**` (M2b).
//!
//! Per `decisions.md` (2026-07-02 "Module layout: pi.rs + guardian.rs supersede
//! the spec's `pi_session.rs/pi_observability.rs`"), this single module owns both
//! pi-session and pi-observability parsing; `guardian.rs` owns and is delegated
//! the full `guardian_decision` schema. The two halves below are kept as separate
//! parsers/result types (mirroring the per-source `XGap`/`XParseResult`
//! convention used by `codex.rs`/`claude_code.rs`), sharing only the small
//! shell/heredoc/truncate helpers at the bottom of the file.
//!
//! ## pi-session (`~/.pi/agent/sessions/<slug>/<ts>_<id>.jsonl`)
//!
//! Record shape verified live 2026-07-01 against real `~/.pi/agent/sessions` files
//! (never read in this module's unit tests — see `tests/fixtures/pi-session/`):
//! every line is `{"type": "...", "timestamp": "...", ...}`. Observed top-level
//! `type` values: `session, model_change, thinking_level_change, session_info,
//! message`. `session_info` (and any other unrecognized type) is intentionally
//! not modeled — recognized without erroring, no event emitted.
//!
//! `session` carries the session's identity (`id`) and `cwd` **once**, at the
//! top of the file; unlike Claude Code these do not repeat per record, so
//! they are captured as parser state and carried forward, mirroring how
//! `codex.rs`'s `session_meta` establishes state for the rest of the file.
//! `model_change` similarly updates parser state (`provider`/`modelId`) rather
//! than emitting its own event — there is no `EventKind` for a bare model
//! switch, matching how `codex.rs`'s `turn_context` updates state without
//! emitting an event.
//!
//! **pi has no git fields anywhere in this source** — every emitted event's
//! `repo.git_branch`/`repo.git_commit` stay `None`; correlation to a commit is
//! cwd-only (see the shared ingestion event model's coverage-gaps ledger,
//! item 3).
//!
//! `message.content` items carry a `type` (`text`, `thinking`, `toolCall`).
//! Only items with a `text` field feed a `Message` event's summary — this
//! naturally excludes `thinking` items (their payload lives under a `thinking`
//! key, not `text`) without an explicit type check, mirroring
//! `claude_code.rs`'s generic `item.get("text")` filter. `toolCall` items
//! decode `name`/`arguments` directly (no JSON-string decoding, unlike
//! Codex's `function_call.arguments`).
//!
//! `commit_evidence` is best-effort from a `bash` toolCall's
//! `arguments.command` string, reusing the same three extraction patterns
//! (inline `-m`, heredoc `-m "$(cat <<EOF ...)"`, `-F <path>`) as
//! `claude_code.rs`/`codex.rs`. Unlike Codex's `function_call`, pi's bash
//! toolCall arguments carry only `command`/`timeout` — no per-call `workdir`
//! — so a relative `-F <path>` is resolved against the caller-supplied
//! [`SessionParseOptions::commit_message_base`] (test-only override; mirrors
//! `claude_code.rs`'s identical mechanism) rather than a per-call cwd.
//!
//! ## pi-observability (`~/.pi/agent/logs/session-<id>.jsonl`)
//!
//! Record shape verified live 2026-07-01: every line is `{"ts", "runId",
//! "sessionId", "event", ...}` — unlike pi-session/codex, **every record
//! carries its own `sessionId` inline**, so this parser does not need a
//! "no session record seen yet" gate the way `pi-session`/`codex` do; it only
//! gates on the per-record `ts`/`sessionId` fields actually being present.
//! `session_start` additionally carries `cwd`/`model`/`sessionFile` once, used
//! to enrich later records' `repo.cwd`/`agent.model` as parser state (same
//! carried-forward-state pattern as pi-session's `session`/`model_change`).
//!
//! `provider_request` is recognized but emits nothing (no data worth
//! surfacing). `provider_response` emits a [`crate::event::EventKind::Quota`]
//! event only when it carries non-empty rate-limit `headers`, mirroring
//! `codex.rs`'s `token_count.rate_limits` handling exactly (absent/empty
//! headers is not a gap).
//!
//! `guardian_decision` records are delegated to `guardian.rs`, which emits the
//! full schema (`mode`, `category`, `decision`, `outcome`, `target`) on the
//! [`crate::event::EventKind::Decision`]/[`crate::event::Source::Guardian`]
//! event and truncates `target` to the 200-char cap at parse time. This module
//! supplies the surrounding pi-observability context (`cwd`/model/provider).
//!
//! ## `sessionFile` join
//!
//! `session_start.sessionFile` is resolved (best-effort — invariant #8) and,
//! when readable, parsed via this module's own pi-session parser and merged
//! into the observability parse result (events + gaps). An unreadable or
//! missing `sessionFile` yields a gap, never a fatal error.

use crate::event::{Agent, Event, EventKind, RawRef, Repo, Source, Tool, Usage};
use crate::sources::{DiscoveryResult, log_discovery_gaps, read_dir_entries};
use crate::sources::guardian::{self, GuardianContext};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// A parser gap discovered while reading a pi session or observability transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiGap {
    /// Source path where the gap was discovered.
    pub path: String,
    /// 1-based source line.
    pub line: u64,
    /// Human-readable reason to surface in the recap gaps section.
    pub reason: String,
}

// ---------------------------------------------------------------------------
// pi-session
// ---------------------------------------------------------------------------

/// Events plus per-record gaps produced by the pi session parser.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PiSessionParseResult {
    /// Normalized events emitted from session records.
    pub events: Vec<Event>,
    /// Non-fatal gaps emitted for malformed records, missing session context,
    /// or unreadable commit message files.
    pub gaps: Vec<PiGap>,
}

/// Pure parser options for the pi-session parser.
#[derive(Debug, Clone, Copy, Default)]
pub struct SessionParseOptions<'a> {
    /// Base directory for resolving relative `git commit -F <path>` fixture
    /// paths (pi's bash toolCall arguments carry no per-call cwd).
    pub commit_message_base: Option<&'a Path>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingCommit {
    timestamp: String,
    line_number: u64,
    message: Option<String>,
    usage: Usage,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PiSessionCheckpoint {
    session_id: Option<String>,
    cwd: Option<String>,
    current_provider: Option<String>,
    current_model: Option<String>,
    pending_commits: HashMap<String, PendingCommit>,
}

struct SessionParser<'a> {
    path: &'a str,
    contents: &'a str,
    first_line: u64,
    options: SessionParseOptions<'a>,
    events: Vec<Event>,
    gaps: Vec<PiGap>,
    session_id: Option<String>,
    cwd: Option<String>,
    current_provider: Option<String>,
    current_model: Option<String>,
    pending_commits: HashMap<String, PendingCommit>,
}

impl<'a> SessionParser<'a> {
    fn new(path: &'a str, contents: &'a str, options: SessionParseOptions<'a>) -> Self {
        Self::from_checkpoint(path, contents, 1, options, PiSessionCheckpoint::default())
    }

    fn from_checkpoint(
        path: &'a str,
        contents: &'a str,
        first_line: u64,
        options: SessionParseOptions<'a>,
        checkpoint: PiSessionCheckpoint,
    ) -> Self {
        Self {
            path,
            contents,
            first_line,
            options,
            events: Vec::new(),
            gaps: Vec::new(),
            session_id: checkpoint.session_id,
            cwd: checkpoint.cwd,
            current_provider: checkpoint.current_provider,
            current_model: checkpoint.current_model,
            pending_commits: checkpoint.pending_commits,
        }
    }

    fn parse(&mut self) -> PiSessionParseResult {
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

            match record_type {
                "session" => self.handle_session(&record, line_number),
                "model_change" => self.handle_model_change(&record),
                "message" => self.handle_message(&record, line_number),
                _ => {}
            }
        }

        PiSessionParseResult {
            events: std::mem::take(&mut self.events),
            gaps: std::mem::take(&mut self.gaps),
        }
    }

    fn checkpoint(&self) -> PiSessionCheckpoint {
        PiSessionCheckpoint {
            session_id: self.session_id.clone(),
            cwd: self.cwd.clone(),
            current_provider: self.current_provider.clone(),
            current_model: self.current_model.clone(),
            pending_commits: self.pending_commits.clone(),
        }
    }

    fn handle_session(&mut self, record: &Value, line_number: u64) {
        let Some(id) = record.get("id").and_then(Value::as_str) else {
            self.gap(line_number, "session record missing id".to_string());
            return;
        };
        let Some(timestamp) = record.get("timestamp").and_then(Value::as_str) else {
            self.gap(line_number, "session record missing timestamp".to_string());
            return;
        };
        let Some(cwd) = record.get("cwd").and_then(Value::as_str) else {
            self.gap(line_number, "session record missing cwd".to_string());
            return;
        };

        self.session_id = Some(id.to_string());
        self.cwd = Some(cwd.to_string());

        if let Some(event) = self.build_event(
            timestamp,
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

    fn handle_model_change(&mut self, record: &Value) {
        if let Some(provider) = record.get("provider").and_then(Value::as_str) {
            self.current_provider = Some(provider.to_string());
        }
        if let Some(model_id) = record.get("modelId").and_then(Value::as_str) {
            self.current_model = Some(model_id.to_string());
        }
    }

    fn handle_message(&mut self, record: &Value, line_number: u64) {
        let Some(timestamp) = record.get("timestamp").and_then(Value::as_str) else {
            self.gap(line_number, "message record missing timestamp".to_string());
            return;
        };
        let Some(message) = record.get("message") else {
            self.gap(line_number, "message record missing message payload".to_string());
            return;
        };

        match message.get("role").and_then(Value::as_str) {
            Some("user" | "assistant") => self.handle_turn(message, timestamp, line_number),
            Some("toolResult") => self.handle_tool_result(message, timestamp, line_number),
            _ => {}
        }
    }

    fn handle_turn(&mut self, message: &Value, timestamp: &str, line_number: u64) {
        if let Some(model) = message.get("model").and_then(Value::as_str) {
            self.current_model = Some(model.to_string());
        }
        if let Some(provider) = message.get("provider").and_then(Value::as_str) {
            self.current_provider = Some(provider.to_string());
        }
        let usage = usage_from_pi_message(message);

        let Some(items) = message.get("content").and_then(Value::as_array) else {
            return;
        };

        let text = items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            self.push_message_event(timestamp, line_number, &text, usage.clone());
        }

        for item in items {
            if item.get("type").and_then(Value::as_str) == Some("toolCall") {
                self.push_tool_call(item, timestamp, line_number, usage.clone());
            }
        }
    }

    fn handle_tool_result(&mut self, message: &Value, timestamp: &str, line_number: u64) {
        let pending_commit = message
            .get("toolCallId")
            .and_then(Value::as_str)
            .and_then(|id| self.pending_commits.remove(id));
        let succeeded = tool_result_succeeded(message);
        let name = message
            .get("toolName")
            .and_then(Value::as_str)
            .unwrap_or("toolResult")
            .to_string();
        let text = message
            .get("content")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();

        if let Some(event) = self.build_event(
            timestamp,
            line_number,
            EventKind::ToolResult,
            Tool {
                name,
                input_summary: truncate(&text),
            },
            Usage::default(),
        ) {
            self.events.push(event);
        }

        if succeeded {
            if let Some(pending) = pending_commit {
                if let Some(event) = self.build_event(
                    &pending.timestamp,
                    pending.line_number,
                    EventKind::CommitEvidence,
                    Tool {
                        name: "git commit".to_string(),
                        input_summary: pending
                            .message
                            .as_deref()
                            .map_or_else(String::new, truncate),
                    },
                    pending.usage,
                ) {
                    self.events.push(event);
                }
            }
        }
    }

    fn push_message_event(&mut self, timestamp: &str, line_number: u64, text: &str, usage: Usage) {
        if let Some(event) = self.build_event(
            timestamp,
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

    fn push_tool_call(&mut self, item: &Value, timestamp: &str, line_number: u64, usage: Usage) {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("toolCall")
            .to_string();
        let arguments = item.get("arguments");
        let input_summary = summarize_tool_input(arguments);

        if let Some(event) = self.build_event(
            timestamp,
            line_number,
            EventKind::ToolCall,
            Tool {
                name: name.clone(),
                input_summary,
            },
            usage.clone(),
        ) {
            self.events.push(event);
        }

        if name != "bash" {
            return;
        }
        let Some(command) = arguments
            .and_then(|arguments| arguments.get("command"))
            .and_then(Value::as_str)
            .filter(|command| is_git_commit_command(command))
        else {
            return;
        };

        let Some(tool_call_id) = item.get("id").and_then(Value::as_str) else {
            return;
        };
        let message = self.extract_commit_message(command, line_number);
        self.pending_commits.insert(
            tool_call_id.to_string(),
            PendingCommit {
                timestamp: timestamp.to_string(),
                line_number,
                message,
                usage,
            },
        );
    }

    fn extract_commit_message(&mut self, command: &str, line_number: u64) -> Option<String> {
        if let Some(message) = shell_flag_value(command, "-m") {
            return Some(
                heredoc_message(&message)
                    .unwrap_or_else(|| trim_commit_message(&message).to_string()),
            );
        }

        if let Some(path) = shell_flag_value(command, "-F") {
            let resolved = resolve_relative_path(&path, self.options.commit_message_base);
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
                "no session record seen before this record".to_string(),
            );
            return None;
        };
        let cwd = self.cwd.clone().unwrap_or_default();

        Some(Event {
            ts: ts.to_string(),
            source: Source::PiSession,
            kind,
            session_id,
            parent_ref: String::new(),
            agent: Agent {
                model: self.current_model.clone().unwrap_or_default(),
                provider: self.current_provider.clone().unwrap_or_default(),
                harness: "pi".to_string(),
                tier: None,
            },
            repo: Repo {
                cwd,
                git_branch: None,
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
        self.gaps.push(PiGap {
            path: self.path.to_string(),
            line,
            reason,
        });
    }
}

/// Parse one pi session transcript string with default options.
#[must_use]
pub fn parse_session_str(path: &str, contents: &str) -> PiSessionParseResult {
    parse_session(path, contents, SessionParseOptions::default())
}

/// Parse one pi session transcript string.
#[must_use]
pub fn parse_session(
    path: &str,
    contents: &str,
    options: SessionParseOptions<'_>,
) -> PiSessionParseResult {
    let mut parser = SessionParser::new(path, contents, options);
    parser.parse()
}

pub(crate) fn parse_session_incremental(
    path: &str,
    contents: &str,
    first_line: u64,
    checkpoint: PiSessionCheckpoint,
) -> (PiSessionParseResult, PiSessionCheckpoint) {
    let mut parser = SessionParser::from_checkpoint(
        path,
        contents,
        first_line,
        SessionParseOptions::default(),
        checkpoint,
    );
    let parsed = parser.parse();
    (parsed, parser.checkpoint())
}

fn usage_from_pi_message(message: &Value) -> Usage {
    let usage = message.get("usage");
    Usage {
        input_tokens: usage
            .and_then(|usage| usage.get("input"))
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        output_tokens: usage
            .and_then(|usage| usage.get("output"))
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        cost_usd: usage
            .and_then(|usage| usage.get("cost"))
            .and_then(|cost| cost.get("total"))
            .map(Value::to_string),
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

// ---------------------------------------------------------------------------
// pi-observability
// ---------------------------------------------------------------------------

/// Events plus per-record gaps produced by the pi observability parser.
///
/// When the `session_start.sessionFile` join resolves, the joined
/// pi-session's events/gaps are merged in here too (see [`parse_observability`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PiObservabilityParseResult {
    /// Normalized events emitted from observability records (plus any joined
    /// pi-session events — see [`parse_observability`]).
    pub events: Vec<Event>,
    /// Non-fatal gaps emitted for malformed records, missing fields, or an
    /// unresolved `sessionFile` join.
    pub gaps: Vec<PiGap>,
}

/// Pure parser options for the pi-observability parser.
#[derive(Debug, Clone, Copy, Default)]
pub struct ObservabilityParseOptions<'a> {
    /// Base directory for resolving a relative `session_start.sessionFile`
    /// path when joining back to the matching pi-session transcript.
    pub session_files_base: Option<&'a Path>,
}

struct ParsedObservability {
    events: Vec<Event>,
    gaps: Vec<PiGap>,
    session_file: Option<String>,
    session_file_line: u64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PiObservabilityCheckpoint {
    cwd: Option<String>,
    current_model: Option<String>,
    current_provider: Option<String>,
    session_file: Option<String>,
    session_file_line: u64,
}

struct ObservabilityParser<'a> {
    path: &'a str,
    contents: &'a str,
    first_line: u64,
    events: Vec<Event>,
    gaps: Vec<PiGap>,
    cwd: Option<String>,
    current_model: Option<String>,
    current_provider: Option<String>,
    session_file: Option<String>,
    session_file_line: u64,
}

impl<'a> ObservabilityParser<'a> {
    fn new(path: &'a str, contents: &'a str) -> Self {
        Self::from_checkpoint(path, contents, 1, PiObservabilityCheckpoint::default())
    }

    fn from_checkpoint(
        path: &'a str,
        contents: &'a str,
        first_line: u64,
        checkpoint: PiObservabilityCheckpoint,
    ) -> Self {
        Self {
            path,
            contents,
            first_line,
            events: Vec::new(),
            gaps: Vec::new(),
            cwd: checkpoint.cwd,
            current_model: checkpoint.current_model,
            current_provider: checkpoint.current_provider,
            session_file: checkpoint.session_file,
            session_file_line: checkpoint.session_file_line,
        }
    }

    fn parse(&mut self) -> ParsedObservability {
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

            let Some(event_type) = record.get("event").and_then(Value::as_str) else {
                self.gap(line_number, "missing event type".to_string());
                continue;
            };

            match event_type {
                "session_start" => self.handle_session_start(&record, line_number),
                "provider_response" => self.handle_provider_response(&record, line_number),
                "tool_call" => self.handle_tool_call(&record, line_number),
                "tool_result" => self.handle_tool_result(&record, line_number),
                "assistant_message" => self.handle_assistant_message(&record, line_number),
                "agent_end" => self.handle_agent_end(&record, line_number),
                "guardian_decision" => self.handle_guardian_decision(&record, line_number),
                _ => {}
            }
        }

        ParsedObservability {
            events: std::mem::take(&mut self.events),
            gaps: std::mem::take(&mut self.gaps),
            session_file: self.session_file.clone(),
            session_file_line: self.session_file_line,
        }
    }

    fn checkpoint(&self) -> PiObservabilityCheckpoint {
        PiObservabilityCheckpoint {
            cwd: self.cwd.clone(),
            current_model: self.current_model.clone(),
            current_provider: self.current_provider.clone(),
            session_file: self.session_file.clone(),
            session_file_line: self.session_file_line,
        }
    }

    fn handle_session_start(&mut self, record: &Value, line_number: u64) {
        if let Some(cwd) = record.get("cwd").and_then(Value::as_str) {
            self.cwd = Some(cwd.to_string());
        }
        if let Some(model) = record.get("model").and_then(Value::as_str) {
            self.current_model = Some(model.to_string());
        }
        if let Some(session_file) = record.get("sessionFile").and_then(Value::as_str) {
            self.session_file = Some(session_file.to_string());
            self.session_file_line = line_number;
        }

        if let Some(event) = self.build_event(
            record,
            line_number,
            EventKind::SessionStart,
            Tool {
                name: "session".to_string(),
                input_summary: String::new(),
            },
            Usage::default(),
            Source::PiObservability,
        ) {
            self.events.push(event);
        }
    }

    fn handle_provider_response(&mut self, record: &Value, line_number: u64) {
        let Some(headers) = record.get("headers").and_then(Value::as_object) else {
            return;
        };
        if headers.is_empty() {
            return;
        }
        let input_summary = serde_json::to_string(headers)
            .map_or_else(|_| String::new(), |json| truncate(&json));

        if let Some(event) = self.build_event(
            record,
            line_number,
            EventKind::Quota,
            Tool {
                name: "rate_limits".to_string(),
                input_summary,
            },
            Usage::default(),
            Source::PiObservability,
        ) {
            self.events.push(event);
        }
    }

    fn handle_tool_call(&mut self, record: &Value, line_number: u64) {
        let name = record
            .get("toolName")
            .and_then(Value::as_str)
            .unwrap_or("tool_call")
            .to_string();
        let input_summary = summarize_tool_input(record.get("input"));

        if let Some(event) = self.build_event(
            record,
            line_number,
            EventKind::ToolCall,
            Tool { name, input_summary },
            Usage::default(),
            Source::PiObservability,
        ) {
            self.events.push(event);
        }
    }

    fn handle_tool_result(&mut self, record: &Value, line_number: u64) {
        let name = record
            .get("toolName")
            .and_then(Value::as_str)
            .unwrap_or("tool_result")
            .to_string();
        let is_error = record.get("isError").and_then(Value::as_bool).unwrap_or(false);
        let input_summary = if is_error { "error" } else { "ok" }.to_string();

        if let Some(event) = self.build_event(
            record,
            line_number,
            EventKind::ToolResult,
            Tool { name, input_summary },
            Usage::default(),
            Source::PiObservability,
        ) {
            self.events.push(event);
        }
    }

    fn handle_assistant_message(&mut self, record: &Value, line_number: u64) {
        if let Some(model) = record.get("model").and_then(Value::as_str) {
            self.current_model = Some(model.to_string());
        }
        if let Some(provider) = record.get("provider").and_then(Value::as_str) {
            self.current_provider = Some(provider.to_string());
        }
        let usage = usage_from_pi_message(record);
        let input_summary = record
            .get("stopReason")
            .and_then(Value::as_str)
            .map(|reason| format!("stopReason={reason}"))
            .unwrap_or_default();

        if let Some(event) = self.build_event(
            record,
            line_number,
            EventKind::Message,
            Tool {
                name: "message".to_string(),
                input_summary,
            },
            usage,
            Source::PiObservability,
        ) {
            self.events.push(event);
        }
    }

    fn handle_agent_end(&mut self, record: &Value, line_number: u64) {
        let usage = usage_from_agent_end(record);
        let input_summary = record
            .get("turns")
            .and_then(Value::as_u64)
            .map(|turns| format!("turns={turns}"))
            .unwrap_or_default();

        if let Some(event) = self.build_event(
            record,
            line_number,
            EventKind::Usage,
            Tool {
                name: "agent_end".to_string(),
                input_summary,
            },
            usage,
            Source::PiObservability,
        ) {
            self.events.push(event);
        }
    }

    /// Delegate `guardian_decision` to `guardian.rs` so the full schema and
    /// target truncation invariant have one implementation.
    fn handle_guardian_decision(&mut self, record: &Value, line_number: u64) {
        let context = GuardianContext {
            cwd: self.cwd.as_deref(),
            model: self.current_model.as_deref(),
            provider: self.current_provider.as_deref(),
        };
        match guardian::event_from_record(self.path, record, line_number, context) {
            Ok(Some(event)) => self.events.push(event),
            Ok(None) => {}
            Err(gap) => self.gap(line_number, gap.reason),
        }
    }

    fn build_event(
        &mut self,
        record: &Value,
        line_number: u64,
        kind: EventKind,
        tool: Tool,
        usage: Usage,
        source: Source,
    ) -> Option<Event> {
        let Some(ts) = record.get("ts").and_then(Value::as_str) else {
            self.gap(line_number, "missing ts".to_string());
            return None;
        };
        let Some(session_id) = record.get("sessionId").and_then(Value::as_str) else {
            self.gap(line_number, "missing sessionId".to_string());
            return None;
        };

        Some(Event {
            ts: ts.to_string(),
            source,
            kind,
            session_id: session_id.to_string(),
            parent_ref: String::new(),
            agent: Agent {
                model: self.current_model.clone().unwrap_or_default(),
                provider: self.current_provider.clone().unwrap_or_default(),
                harness: "pi".to_string(),
                tier: None,
            },
            repo: Repo {
                cwd: self.cwd.clone().unwrap_or_default(),
                git_branch: None,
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
        self.gaps.push(PiGap {
            path: self.path.to_string(),
            line,
            reason,
        });
    }
}

/// Parse one pi observability transcript string with default options (no
/// `sessionFile` join base directory — see [`parse_observability`]).
#[must_use]
pub fn parse_observability_str(path: &str, contents: &str) -> PiObservabilityParseResult {
    parse_observability(path, contents, ObservabilityParseOptions::default())
}

/// Parse one pi observability transcript string, joining `session_start`'s
/// `sessionFile` back to the matching pi-session transcript when it resolves
/// and parses (invariant #8: best-effort — an unreadable/unparseable
/// `sessionFile` is a gap, never a fatal error).
#[must_use]
pub fn parse_observability(
    path: &str,
    contents: &str,
    options: ObservabilityParseOptions<'_>,
) -> PiObservabilityParseResult {
    let mut parser = ObservabilityParser::new(path, contents);
    let parsed = parser.parse();
    let mut result = PiObservabilityParseResult {
        events: parsed.events,
        gaps: parsed.gaps,
    };

    if let Some(session_file) = parsed.session_file {
        let resolved = resolve_relative_path(&session_file, options.session_files_base);
        match fs::read_to_string(&resolved) {
            Ok(session_contents) => {
                let joined = parse_session(
                    &resolved.display().to_string(),
                    &session_contents,
                    SessionParseOptions::default(),
                );
                result.events.extend(joined.events);
                result.gaps.extend(joined.gaps);
            }
            Err(err) => {
                result.gaps.push(PiGap {
                    path: path.to_string(),
                    line: parsed.session_file_line,
                    reason: format!(
                        "unresolved sessionFile join {}: {err}",
                        resolved.display()
                    ),
                });
            }
        }
    }

    result
}

pub(crate) fn parse_observability_incremental(
    path: &str,
    contents: &str,
    first_line: u64,
    checkpoint: PiObservabilityCheckpoint,
) -> (PiObservabilityParseResult, PiObservabilityCheckpoint) {
    let mut parser = ObservabilityParser::from_checkpoint(path, contents, first_line, checkpoint);
    let parsed = parser.parse();
    (
        PiObservabilityParseResult {
            events: parsed.events,
            gaps: parsed.gaps,
        },
        parser.checkpoint(),
    )
}

/// Discover pi session JSONL files below a sessions root (recursive).
///
/// pi lays sessions out as `~/.pi/agent/sessions/<slug>/<ts>_<id>.jsonl`; a
/// recursive walk for `.jsonl` files matches that nesting. Files are returned
/// sorted for stable ordering.
pub fn discover_session_files(root: &Path) -> io::Result<Vec<PathBuf>> {
    let result = discover_session_files_with_gaps(root)?;
    log_discovery_gaps(&result.gaps);
    Ok(result.files)
}

pub(crate) fn discover_session_files_with_gaps(root: &Path) -> io::Result<DiscoveryResult> {
    let mut files = Vec::new();
    let mut gaps = Vec::new();
    visit_jsonl(root, &mut files, &mut gaps)?;
    files.sort();
    Ok(DiscoveryResult { files, gaps })
}

/// Discover pi observability JSONL files below a logs root (recursive).
///
/// Observability logs live as `~/.pi/agent/logs/session-<id>.jsonl`; a
/// recursive walk for `.jsonl` files matches. Files are returned sorted.
pub fn discover_observability_files(root: &Path) -> io::Result<Vec<PathBuf>> {
    let result = discover_observability_files_with_gaps(root)?;
    log_discovery_gaps(&result.gaps);
    Ok(result.files)
}

pub(crate) fn discover_observability_files_with_gaps(
    root: &Path,
) -> io::Result<DiscoveryResult> {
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

fn usage_from_agent_end(record: &Value) -> Usage {
    let usage = record.get("usage");
    Usage {
        input_tokens: usage
            .and_then(|usage| usage.get("input"))
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        output_tokens: usage
            .and_then(|usage| usage.get("output"))
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        cost_usd: usage.and_then(|usage| usage.get("cost")).map(Value::to_string),
    }
}

// ---------------------------------------------------------------------------
// shared helpers (pi-session + pi-observability)
// ---------------------------------------------------------------------------

fn is_git_commit_command(command: &str) -> bool {
    let words = shell_words(command);
    words.windows(2).enumerate().any(|(index, window)| {
        is_git_executable(&window[0])
            && window[1] == "commit"
            && (index == 0
                || matches!(
                    words[index - 1].as_str(),
                    "&&" | "||" | "|" | ";"
                ))
    })
}

fn is_git_executable(word: &str) -> bool {
    Path::new(word).file_name().and_then(OsStr::to_str) == Some("git")
}

fn tool_result_succeeded(result: &Value) -> bool {
    if result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return false;
    }

    match result.get("exitCode").or_else(|| result.get("exit_code")) {
        None => true,
        Some(Value::Number(code)) => code.as_i64() == Some(0),
        Some(Value::String(code)) => code == "0",
        Some(_) => false,
    }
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

fn resolve_relative_path(path: &str, base: Option<&Path>) -> PathBuf {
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

    const SESSION_PATH: &str = "tests/fixtures/pi-session/session.jsonl";
    const SESSION_JSONL: &str = include_str!("../../tests/fixtures/pi-session/session.jsonl");
    const OBS_PATH: &str = "tests/fixtures/pi-observability/session.jsonl";
    const OBS_JSONL: &str = include_str!("../../tests/fixtures/pi-observability/session.jsonl");

    fn parse_session_fixture() -> PiSessionParseResult {
        parse_session(
            SESSION_PATH,
            SESSION_JSONL,
            SessionParseOptions {
                commit_message_base: Some(Path::new("tests/fixtures/pi-session")),
            },
        )
    }

    #[test]
    fn parse_session_emits_pi_session_core_event_kinds() {
        let result = parse_session_fixture();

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
        assert!(result.events.iter().all(|e| e.source == Source::PiSession));
    }

    #[test]
    fn parse_session_ignores_unrecognized_record_types_without_a_gap() {
        let result = parse_session_fixture();

        // session_info is present in the fixture but not modeled; it must
        // not surface as a gap.
        assert!(
            result
                .gaps
                .iter()
                .all(|gap| !gap.reason.contains("session_info"))
        );
    }

    #[test]
    fn parse_session_carries_cwd_only_correlation_with_no_git_fields() {
        let result = parse_session_fixture();

        assert!(!result.events.is_empty());
        for event in &result.events {
            assert_eq!(event.repo.cwd, "/Users/tfinklea/git/hindsight-fixture");
            assert!(
                event.repo.git_branch.is_none(),
                "pi has no git fields — git_branch must stay absent"
            );
            assert!(
                event.repo.git_commit.is_none(),
                "pi has no git fields — git_commit must stay absent"
            );
        }
    }

    #[test]
    fn parse_session_carries_session_id_on_every_event() {
        let result = parse_session_fixture();

        assert!(!result.events.is_empty());
        for event in &result.events {
            assert_eq!(event.session_id, "session-fixture-pi");
        }
    }

    #[test]
    fn parse_session_picks_up_model_and_provider_from_model_change() {
        let result = parse_session_fixture();

        let session_start = result
            .events
            .iter()
            .find(|e| e.kind == EventKind::SessionStart)
            .expect("session_start event");
        // model_change follows session in the fixture, so the session_start
        // event itself predates it and carries no model yet.
        assert_eq!(session_start.agent.model, "");

        let message = result
            .events
            .iter()
            .find(|e| e.kind == EventKind::Message)
            .expect("at least one message event");
        assert_eq!(message.agent.model, "kimi-k2.7-code");
        assert_eq!(message.agent.provider, "opencode-go");
        assert_eq!(message.agent.harness, "pi");
    }

    #[test]
    fn parse_session_extracts_commit_messages_from_all_supported_patterns() {
        let result = parse_session_fixture();
        let messages: Vec<&str> = result
            .events
            .iter()
            .filter(|e| e.kind == EventKind::CommitEvidence)
            .map(|e| e.tool.input_summary.as_str())
            .collect();

        assert!(messages.contains(&"hindsight-m2-pi: inline parser"));
        assert!(messages.contains(&"hindsight-m2-pi: heredoc parser\n\nBody from heredoc fixture."));
        assert!(messages.contains(&"hindsight-m2-pi: file parser\n\nBody from file fixture."));
        assert_eq!(messages.len(), 3, "failed git commits must not emit evidence");
    }

    #[test]
    fn parse_session_ignores_embedded_git_commit_substrings() {
        let contents = session_with_bash_result(
            "printf 'git commit -m \"literal-secret\"'",
            false,
            Some(0),
        );

        let result = parse_session_str("embedded.jsonl", &contents);

        assert!(
            result
                .events
                .iter()
                .all(|event| event.kind != EventKind::CommitEvidence),
            "a non-committing command containing git commit text must not emit evidence"
        );
    }

    #[test]
    fn parse_session_ignores_failed_file_commit_even_when_message_file_is_readable() {
        let contents = session_with_bash_result("git commit -F commit-message.txt", true, Some(1));

        let result = parse_session(
            "failed-file-commit.jsonl",
            &contents,
            SessionParseOptions {
                commit_message_base: Some(Path::new("tests/fixtures/pi-session")),
            },
        );

        assert!(
            result
                .events
                .iter()
                .all(|event| event.kind != EventKind::CommitEvidence),
            "a failed git commit must not emit its -F file contents as evidence"
        );
    }

    #[test]
    fn parse_session_reports_gap_when_commit_message_file_is_unreadable() {
        let result = parse_session_fixture();

        let gap = result
            .gaps
            .iter()
            .find(|g| g.reason.contains("unreadable commit message file"))
            .expect("missing -F target should be reported as a gap");
        assert_eq!(gap.path, SESSION_PATH);
        assert!(gap.reason.contains("missing-message.txt"));
    }

    fn session_with_bash_result(command: &str, is_error: bool, exit_code: Option<i64>) -> String {
        let mut result = serde_json::json!({
            "type": "message",
            "timestamp": "2026-07-01T11:00:04.500Z",
            "message": {
                "role": "toolResult",
                "toolCallId": "call-1",
                "toolName": "bash",
                "content": [{"type": "text", "text": "result"}],
                "isError": is_error
            }
        });
        if let Some(exit_code) = exit_code {
            result["message"]["exitCode"] = serde_json::json!(exit_code);
        }

        [
            serde_json::json!({
                "type": "session",
                "id": "session-test",
                "timestamp": "2026-07-01T11:00:00.000Z",
                "cwd": "/tmp"
            }),
            serde_json::json!({
                "type": "message",
                "timestamp": "2026-07-01T11:00:04.000Z",
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "toolCall",
                        "id": "call-1",
                        "name": "bash",
                        "arguments": {"command": command}
                    }]
                }
            }),
            result,
        ]
        .into_iter()
        .map(|record| record.to_string())
        .collect::<Vec<_>>()
        .join("\n")
    }

    #[test]
    fn parse_session_does_not_surface_thinking_items_as_message_text() {
        let result = parse_session_fixture();

        assert!(
            result
                .events
                .iter()
                .filter(|e| e.kind == EventKind::Message)
                .all(|e| !e.tool.input_summary.contains("Check status before committing"))
        );
    }

    #[test]
    fn parse_session_populates_raw_ref_on_every_event() {
        let result = parse_session_fixture();

        assert!(!result.events.is_empty());
        for event in &result.events {
            assert_eq!(event.raw_ref.path, SESSION_PATH);
            assert!(event.raw_ref.line > 0);
        }
    }

    #[test]
    fn parse_session_leaves_parent_ref_empty_for_every_event() {
        let result = parse_session_fixture();

        assert!(!result.events.is_empty());
        for event in &result.events {
            assert_eq!(event.parent_ref, "");
        }
    }

    #[test]
    fn parse_session_str_records_malformed_lines_as_gaps_and_keeps_parsing() {
        let input = format!("not json\n{}", SESSION_JSONL.lines().next().unwrap());

        let result = parse_session_str("tests/fixtures/pi-session/malformed.jsonl", &input);

        assert_eq!(result.gaps.len(), 1);
        assert_eq!(result.gaps[0].line, 1);
        assert!(result.gaps[0].reason.contains("malformed JSON"));
        assert!(result.events.iter().any(|event| event.raw_ref.line == 2));
    }

    #[test]
    fn parse_session_str_gaps_records_seen_before_any_session_record() {
        let message_only = SESSION_JSONL
            .lines()
            .nth(4)
            .expect("fixture has a message line");

        let result = parse_session_str("tests/fixtures/pi-session/orphan.jsonl", message_only);

        assert!(result.events.is_empty());
        assert_eq!(result.gaps.len(), 1);
        assert!(result.gaps[0].reason.contains("no session record seen"));
    }

    fn parse_observability_fixture() -> PiObservabilityParseResult {
        parse_observability(OBS_PATH, OBS_JSONL, ObservabilityParseOptions::default())
    }

    #[test]
    fn parse_observability_emits_pi_observability_core_event_kinds() {
        let result = parse_observability_fixture();

        assert!(
            result
                .events
                .iter()
                .any(|e| e.kind == EventKind::SessionStart && e.source == Source::PiObservability)
        );
        assert!(
            result
                .events
                .iter()
                .any(|e| e.kind == EventKind::ToolCall && e.source == Source::PiObservability)
        );
        assert!(
            result
                .events
                .iter()
                .any(|e| e.kind == EventKind::ToolResult && e.source == Source::PiObservability)
        );
        assert!(
            result
                .events
                .iter()
                .any(|e| e.kind == EventKind::Message && e.source == Source::PiObservability)
        );
        assert!(
            result
                .events
                .iter()
                .any(|e| e.kind == EventKind::Usage && e.source == Source::PiObservability)
        );
        assert!(
            result
                .events
                .iter()
                .any(|e| e.kind == EventKind::Quota && e.source == Source::PiObservability)
        );
    }

    #[test]
    fn parse_observability_skips_provider_request_and_empty_provider_response_headers() {
        let result = parse_observability_fixture();

        // Only one of the two provider_response records (the one carrying
        // non-empty rate-limit headers) should produce a Quota event; the
        // empty-headers one and both provider_request lines emit nothing and
        // are not gaps.
        let quota_events = result
            .events
            .iter()
            .filter(|e| e.kind == EventKind::Quota)
            .count();
        assert_eq!(quota_events, 1);
        assert!(result.gaps.iter().all(|g| !g.reason.contains("provider")));
    }

    #[test]
    fn parse_observability_quota_event_carries_rate_limit_headers() {
        let result = parse_observability_fixture();

        let quota = result
            .events
            .iter()
            .find(|e| e.kind == EventKind::Quota)
            .expect("rate-limit headers must emit a quota event");
        assert_eq!(quota.tool.name, "rate_limits");
        assert!(quota.tool.input_summary.contains("x-ratelimit-remaining-requests"));
    }

    #[test]
    fn parse_observability_guardian_decision_carries_full_schema() {
        let result = parse_observability_fixture();

        let decisions: Vec<_> = result
            .events
            .iter()
            .filter(|e| e.kind == EventKind::Decision)
            .collect();
        assert_eq!(decisions.len(), 2, "fixture carries two guardian_decision records");
        let bash_decision = decisions
            .iter()
            .find(|event| event.tool.name == "bash")
            .expect("bash guardian decision");
        assert_eq!(bash_decision.source, Source::Guardian);
        assert_eq!(bash_decision.session_id, "session-fixture-pi");
        assert_eq!(bash_decision.parent_ref, "chatcmpl-tool-fixture-0001");
        let summary: serde_json::Value = serde_json::from_str(&bash_decision.tool.input_summary)
            .expect("guardian summary is JSON");
        assert_eq!(summary["mode"], "HEADLESS_UNARMED");
        assert_eq!(summary["category"], "bash-safe");
        assert_eq!(summary["decision"], "auto");
        assert_eq!(summary["outcome"], "auto");
        assert_eq!(summary["target"], "git status --short");
    }

    #[test]
    fn parse_observability_guardian_decision_truncates_long_target() {
        let contents =
            include_str!("../../tests/fixtures/pi-observability/guardian/long-target.jsonl");

        let result = parse_observability_str(
            "tests/fixtures/pi-observability/guardian/long-target.jsonl",
            contents,
        );

        let decision = result
            .events
            .iter()
            .find(|event| event.kind == EventKind::Decision)
            .expect("guardian decision event");
        let summary: serde_json::Value = serde_json::from_str(&decision.tool.input_summary)
            .expect("guardian summary is JSON");
        let target = summary["target"].as_str().expect("target string");
        assert_eq!(target.chars().count(), 200);
        assert!(target.ends_with('…'));
    }

    #[test]
    fn parse_observability_carries_cwd_and_model_from_session_start() {
        let result = parse_observability_fixture();

        assert!(!result.events.is_empty());
        for event in result.events.iter().filter(|e| e.source == Source::PiObservability) {
            assert_eq!(event.repo.cwd, "/Users/tfinklea/git/hindsight-fixture");
        }
    }

    #[test]
    fn parse_observability_populates_raw_ref_on_every_event() {
        let result = parse_observability_fixture();

        assert!(!result.events.is_empty());
        for event in &result.events {
            assert!(!event.raw_ref.path.is_empty());
            assert!(event.raw_ref.line > 0);
        }
    }

    #[test]
    fn parse_observability_str_records_malformed_lines_as_gaps_and_keeps_parsing() {
        let input = format!("not json\n{}", OBS_JSONL.lines().next().unwrap());

        let result = parse_observability_str("tests/fixtures/pi-observability/malformed.jsonl", &input);

        // The surviving session_start line still joins its sessionFile with
        // default (no base dir) options, so the joined session's own
        // relative `-F` commit-message gaps also show up here — this test
        // only asserts the malformed line itself fails closed, not the
        // total gap count (see parse_session_reports_gap_when_commit_message_file_is_unreadable
        // for that gap in isolation, with the correct base dir supplied).
        let malformed_gap = result
            .gaps
            .iter()
            .find(|g| g.line == 1)
            .expect("malformed line must be reported as a gap");
        assert!(malformed_gap.reason.contains("malformed JSON"));
        assert!(result.events.iter().any(|event| event.raw_ref.line == 2));
    }

    #[test]
    fn parse_observability_joins_matching_session_file() {
        let result = parse_observability_fixture();

        // The fixture's session_start.sessionFile points at
        // tests/fixtures/pi-session/session.jsonl, which exists — the join
        // must succeed and merge that file's pi-session events in, with no
        // join-related gap.
        assert!(
            result
                .events
                .iter()
                .any(|e| e.source == Source::PiSession && e.kind == EventKind::SessionStart),
            "joined pi-session events must be present when sessionFile resolves"
        );
        assert!(
            result.gaps.iter().all(|g| !g.reason.contains("sessionFile")),
            "a successful join must not leave a join-failure gap"
        );
    }

    #[test]
    fn parse_observability_missing_session_file_is_a_gap_not_an_error() {
        let broken = OBS_JSONL.replacen(
            "tests/fixtures/pi-session/session.jsonl",
            "tests/fixtures/pi-session/does-not-exist.jsonl",
            1,
        );

        let result = parse_observability_str(OBS_PATH, &broken);

        assert!(
            result.events.iter().all(|e| e.source != Source::PiSession),
            "an unresolved join must not fabricate joined pi-session events"
        );
        let gap = result
            .gaps
            .iter()
            .find(|g| g.reason.contains("unresolved sessionFile join"))
            .expect("missing sessionFile target must be reported as a gap, not fail the parse");
        assert!(gap.reason.contains("does-not-exist.jsonl"));
        // Observability's own events must still be present — the join
        // failure is scoped to the gap, not a fatal error for the file.
        assert!(
            result
                .events
                .iter()
                .any(|e| e.kind == EventKind::SessionStart && e.source == Source::PiObservability)
        );
    }

    #[test]
    fn discover_session_files_walks_the_fixtures_root_for_jsonl() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pi-session");

        let files = discover_session_files(&root).expect("discover fixtures");

        let names: Vec<String> = files
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
            .collect();
        assert!(names.contains(&"session.jsonl".to_string()));
        assert!(!names.contains(&"commit-message.txt".to_string()));
    }

    #[test]
    fn discover_observability_files_walks_the_fixtures_root_for_jsonl() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pi-observability");

        let files = discover_observability_files(&root).expect("discover fixtures");

        let names: Vec<String> = files
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
            .collect();
        assert!(names.contains(&"session.jsonl".to_string()));
    }

    #[test]
    fn discover_session_files_missing_root_yields_empty_not_an_error() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pi-session/missing");

        let files = discover_session_files(&root).expect("missing root is not a fatal error");
        assert!(files.is_empty());
    }
}

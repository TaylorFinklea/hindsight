//! Canonical normalized event shared by every Afterfact parser and consumed
//! by recap and downstream evidence tools.
//!
//! Shape is the shared Guildhall ingestion event model verbatim
//! (`~/git/guildhall/.docs/ai/phases/ingestion-event-model.md` § "Normalized
//! event (v1)"). Invariant #1 (sparse, never invented) is enforced by
//! `#[serde(skip_serializing_if = "Option::is_none")]` on every field that
//! the source may omit; invariant #2 (`raw_ref` always populated) is
//! enforced by leaving `RawRef` non-optional.

use serde::{Deserialize, Serialize};

/// Closed roster of substrate sources per the shared ingestion event model.
///
/// Serde uses kebab-case to match the model (`claude-code`, `pi-session`, …).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    /// `~/.claude/projects/<slug>/<sessionId>.jsonl` — Claude Code session JSONL.
    ClaudeCode,
    /// `~/.pi/agent/sessions/<slug>/<ts>_<id>.jsonl` — pi session JSONL.
    PiSession,
    /// `~/.pi/agent/logs/session-<id>.jsonl` — pi observability JSONL.
    PiObservability,
    /// Same files as [`Source::PiObservability`], `event:"guardian_decision"`.
    Guardian,
    /// `~/.codex/sessions/YYYY/MM/DD/rollout-<ts>-<uuid>.jsonl` — Codex rollout JSONL.
    Codex,
    /// `~/.gemini/antigravity-cli/log/cli-<ts>.log` — agy glog text.
    Agy,
    /// `~/.harness/reports/<project>/<run>/report.json` — harness-deck report.
    HarnessDeck,
    /// `<repo>/.beads/interactions.jsonl` — beads field-change JSONL.
    Beads,
}

/// Closed roster of event kinds per the shared ingestion event model.
///
/// Serde uses `snake_case` to match the model (`session_start`, `tool_call`, …).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    /// A session started (first record of a transcript).
    SessionStart,
    /// A model message (assistant or user turn).
    Message,
    /// A tool invocation (`Bash`, `Read`, `Write`, …).
    ToolCall,
    /// The result of a tool invocation.
    ToolResult,
    /// A `git commit` execution was observed — load-bearing for provenance.
    CommitEvidence,
    /// A policy decision (guardian / cautionlight).
    Decision,
    /// Token / cost accounting event.
    Usage,
    /// Provider quota window event (musterroll feed).
    Quota,
    /// A harness-deck report was published.
    Report,
    /// A beads `field_change` record.
    FieldChange,
}

/// Agent metadata for a transcript event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    /// The model name (e.g. `gpt-5.4`, `claude-sonnet-5`).
    pub model: String,
    /// The provider name (e.g. `openai`, `anthropic`, `opencode-go`).
    pub provider: String,
    /// The harness that emitted the record (e.g. `claude-code`, `pi`, `codex`).
    pub harness: String,
    /// Optional capability tier (`lead|senior|junior`) from orchestration evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
}

/// Repository / cwd context for a transcript event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repo {
    /// Working directory at the time of the event.
    pub cwd: String,
    /// `git rev-parse --abbrev-ref HEAD` at the time of the event (when the
    /// source carries it; pi lacks git fields entirely).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    /// `git rev-parse HEAD` at the time of the event (when the source carries it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
}

/// Tool invocation summary.
///
/// `input_summary` is the load-bearing field for tooling: a short
/// human-readable preview of the tool's input (truncated to ≤200 chars by
/// the source — see invariant #7 for guardian's stricter cap).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tool {
    /// The tool name (e.g. `Bash`, `Read`, `Edit`).
    pub name: String,
    /// Short human-readable preview of the tool's input.
    pub input_summary: String,
}

/// Return the safe-to-persist form of a tool input summary.
///
/// Commit evidence is already public through `git log` and remains available
/// for provenance correlation. Every other event kind defaults to an empty
/// summary because it may carry commands, prompts, or file contents.
#[must_use]
pub fn redacted_tool_summary(kind: EventKind, input_summary: &str) -> String {
    if kind == EventKind::CommitEvidence {
        input_summary.to_string()
    } else {
        String::new()
    }
}

/// Token / cost accounting.
///
/// `input_tokens` and `output_tokens` default to `0` per the shared model
/// (the schema shows the literal value `0`, not `?`, for these fields).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Usage {
    /// Prompt / input tokens consumed by this event (provider-reported).
    #[serde(default)]
    pub input_tokens: u64,
    /// Completion / output tokens generated by this event (provider-reported).
    #[serde(default)]
    pub output_tokens: u64,
    /// Cost in USD as a decimal string (avoid f64 round-trip drift).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<String>,
}

/// Reference back to the raw source record.
///
/// Invariant #2: every emitted event carries `{path, line}` pointing at the
/// exact source file and line it came from — no exceptions, including
/// synthetic events like `commit_evidence` (point at the tool-call record's
/// line, not an invented location).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawRef {
    /// Path to the source file (JSONL, glog, etc.) the event came from.
    pub path: String,
    /// 1-based line number within the source file.
    pub line: u64,
}

/// The normalized event — one flat record per interesting moment, sparse
/// (`Option`/skip-serialized fields the source didn't carry are absent, never
/// invented; `raw_ref` always populated).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// RFC3339 timestamp. JSONL sources pass through verbatim; agy glog
    /// splices filename date with line time (see spec § Ground truth).
    pub ts: String,
    /// Which substrate the event came from.
    pub source: Source,
    /// What happened.
    pub kind: EventKind,
    /// Session identifier (one transcript / one rollout / one agy invocation).
    pub session_id: String,
    /// Parent reference (subagent `toolUseId` for Claude, sub-thread for
    /// Codex, `sessionFile` for pi-observability join; empty for top-level).
    pub parent_ref: String,
    /// Model / provider / harness identity for the actor that produced the event.
    pub agent: Agent,
    /// Repository / working-directory context for the event.
    pub repo: Repo,
    /// Tool invocation summary (name + short input preview).
    pub tool: Tool,
    /// Token / cost accounting for the event.
    pub usage: Usage,
    /// Back-reference to the source file and line the event was derived from
    /// (always populated per invariant #2).
    pub raw_ref: RawRef,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn full_event() -> Event {
        Event {
            ts: "2026-07-01T18:58:52.901814Z".to_string(),
            source: Source::ClaudeCode,
            kind: EventKind::ToolCall,
            session_id: "sess-1234".to_string(),
            parent_ref: "tool_use_abc".to_string(),
            agent: Agent {
                model: "claude-sonnet-5".to_string(),
                provider: "anthropic".to_string(),
                harness: "claude-code".to_string(),
                tier: Some("senior".to_string()),
            },
            repo: Repo {
                cwd: "/Users/tfinklea/git/afterfact".to_string(),
                git_branch: Some("main".to_string()),
                git_commit: Some("cb12723".to_string()),
            },
            tool: Tool {
                name: "Bash".to_string(),
                input_summary: "git commit -m \"afterfact-m0: bootstrap\"".to_string(),
            },
            usage: Usage {
                input_tokens: 12_345,
                output_tokens: 678,
                cost_usd: Some("0.0123".to_string()),
            },
            raw_ref: RawRef {
                path: "/Users/tfinklea/.claude/projects/-Users-tfinklea-git-afterfact/abc.jsonl"
                    .to_string(),
                line: 42,
            },
        }
    }

    #[test]
    fn event_round_trips_through_serde_with_all_fields_present() {
        let original = full_event();
        let serialized = serde_json::to_string(&original).expect("serialize");
        let parsed: Event = serde_json::from_str(&serialized).expect("deserialize");
        assert_eq!(parsed, original);
    }

    #[test]
    fn event_round_trip_omits_optional_fields_when_none() {
        let mut e = full_event();
        e.agent.tier = None;
        e.repo.git_branch = None;
        e.repo.git_commit = None;
        e.usage.cost_usd = None;
        let v: serde_json::Value = serde_json::to_value(&e).expect("to value");
        // Required fields present
        assert_eq!(v["ts"], "2026-07-01T18:58:52.901814Z");
        assert_eq!(v["source"], "claude-code");
        assert_eq!(v["kind"], "tool_call");
        assert_eq!(v["session_id"], "sess-1234");
        assert_eq!(v["parent_ref"], "tool_use_abc");
        assert_eq!(v["agent"]["model"], "claude-sonnet-5");
        assert_eq!(v["repo"]["cwd"], "/Users/tfinklea/git/afterfact");
        assert_eq!(v["tool"]["name"], "Bash");
        assert_eq!(v["usage"]["input_tokens"], 12_345);
        assert_eq!(v["usage"]["output_tokens"], 678);
        assert_eq!(v["raw_ref"]["path"], e.raw_ref.path);
        assert_eq!(v["raw_ref"]["line"], 42);
        // Optional fields absent (skip_serializing_if is None)
        assert!(
            v["agent"].get("tier").is_none(),
            "tier must be skipped when None"
        );
        assert!(
            v["repo"].get("git_branch").is_none(),
            "git_branch must be skipped when None"
        );
        assert!(
            v["repo"].get("git_commit").is_none(),
            "git_commit must be skipped when None"
        );
        assert!(
            v["usage"].get("cost_usd").is_none(),
            "cost_usd must be skipped when None"
        );
        // Round-trip equality preserved.
        let parsed: Event = serde_json::from_value(v).expect("from value");
        assert_eq!(parsed, e);
    }

    #[test]
    fn event_deserializes_from_canonical_shared_spec_shape() {
        let v = json!({"ts":"2026-07-01T18:58:52.901814Z","source":"pi-observability","kind":"decision","session_id":"ses_xyz","parent_ref":"","agent":{"model":"kimi-k2.7-code","provider":"opencode-go","harness":"pi","tier":"senior"},"repo":{"cwd":"/x","git_branch":"main","git_commit":"deadbeef"},"tool":{"name":"Bash","input_summary":"x"},"usage":{"input_tokens":100,"output_tokens":50,"cost_usd":"0.001"},"raw_ref":{"path":"/x","line":17}});
        let e: Event = serde_json::from_value(v).expect("deserialize");
        assert_eq!(e.source, Source::PiObservability);
        assert_eq!(e.kind, EventKind::Decision);
        assert_eq!(e.agent.tier.as_deref(), Some("senior"));
        assert_eq!(e.repo.git_branch.as_deref(), Some("main"));
        assert_eq!(e.usage.cost_usd.as_deref(), Some("0.001"));
        assert_eq!(e.raw_ref.line, 17);
    }

    #[test]
    fn source_enum_serializes_to_kebab_case() {
        let pairs = [
            (Source::ClaudeCode, "\"claude-code\""),
            (Source::PiSession, "\"pi-session\""),
            (Source::PiObservability, "\"pi-observability\""),
            (Source::HarnessDeck, "\"harness-deck\""),
        ];
        for (variant, expected) in pairs {
            assert_eq!(serde_json::to_string(&variant).unwrap(), expected);
        }
    }

    #[test]
    fn event_kind_enum_serializes_to_snake_case() {
        let pairs = [
            (EventKind::SessionStart, "\"session_start\""),
            (EventKind::ToolCall, "\"tool_call\""),
            (EventKind::ToolResult, "\"tool_result\""),
            (EventKind::CommitEvidence, "\"commit_evidence\""),
            (EventKind::FieldChange, "\"field_change\""),
        ];
        for (variant, expected) in pairs {
            assert_eq!(serde_json::to_string(&variant).unwrap(), expected);
        }
    }

    #[test]
    fn source_enum_round_trips_for_every_variant() {
        for variant in [
            Source::ClaudeCode,
            Source::PiSession,
            Source::PiObservability,
            Source::Guardian,
            Source::Codex,
            Source::Agy,
            Source::HarnessDeck,
            Source::Beads,
        ] {
            let s = serde_json::to_string(&variant).unwrap();
            let back: Source = serde_json::from_str(&s).unwrap();
            assert_eq!(back, variant);
        }
    }

    #[test]
    fn event_kind_enum_round_trips_for_every_variant() {
        for variant in [
            EventKind::SessionStart,
            EventKind::Message,
            EventKind::ToolCall,
            EventKind::ToolResult,
            EventKind::CommitEvidence,
            EventKind::Decision,
            EventKind::Usage,
            EventKind::Quota,
            EventKind::Report,
            EventKind::FieldChange,
        ] {
            let s = serde_json::to_string(&variant).unwrap();
            let back: EventKind = serde_json::from_str(&s).unwrap();
            assert_eq!(back, variant);
        }
    }

    #[test]
    fn source_enum_rejects_unknown_value() {
        let res: Result<Source, _> = serde_json::from_str("\"nope\"");
        assert!(res.is_err());
    }

    #[test]
    fn event_kind_enum_rejects_unknown_value() {
        let res: Result<EventKind, _> = serde_json::from_str("\"nope\"");
        assert!(res.is_err());
    }

    #[test]
    fn usage_defaults_to_zero_zero_none() {
        let u = Usage::default();
        assert_eq!(u.input_tokens, 0);
        assert_eq!(u.output_tokens, 0);
        assert_eq!(u.cost_usd, None);
    }

    #[test]
    fn usage_deserializes_partial_object_with_defaults() {
        let u: Usage = serde_json::from_str("{}").expect("partial deserialize");
        assert_eq!(u, Usage::default());
    }
}

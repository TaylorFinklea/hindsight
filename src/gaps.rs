//! Coverage gaps — the shared six-item ledger + dynamic gap appenders.
//!
//! Per the shared ingestion event model
//! (`~/git/guildhall/.docs/ai/phases/ingestion-event-model.md` § "Coverage
//! gaps ledger"), six fleet-wide gaps appear in EVERY recap report
//! (invariant #4). This module owns the [`GapNote`] type, the fixed ledger
//! ([`fixed_ledger`]), and appenders for dynamically discovered gaps (missing
//! source root, parse failure, unresolved join, unreadable commit-message
//! file). The M3 scope gap — agy/guardian sources not yet wired — is
//! [`sources_not_wired`]; it is reported (never silently omitted) until M4
//! lands those parsers.

use crate::event::{RawRef, Source};
use std::path::Path;

/// Stable codes for coverage gaps — the six shared-ledger entries, the M3
/// scope gap, and dynamically discovered gap categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GapCode {
    /// `ralph`: zero durable logs — iterations reconstructable only via backend transcripts + git.
    Ralph,
    /// `orchestra verify/audit`: stdout-only, no audit file.
    Orchestra,
    /// `pi`: no git fields — weakest commit correlation.
    PiNoGit,
    /// `codex sqlite stores`: unexplored; may duplicate/extend rollouts.
    CodexSqlite,
    /// `retention`: unbounded everywhere; plan for backfill, never assume a window.
    UnboundedRetention,
    /// `agy`: glog text only; conversation DBs unparsed in v1.
    AgyGlogOnly,
    /// M3 scope: agy + full guardian parsing land in M4; their absence is reported.
    SourcesNotWired,
    /// Dynamically discovered: a source root was missing/unreadable.
    MissingSourceRoot,
    /// Dynamically discovered: a record failed to parse.
    ParseFailure,
    /// Dynamically discovered: a join could not be resolved.
    UnresolvedJoin,
    /// Dynamically discovered: a `git commit -F <path>` target was unreadable.
    UnreadableCommitFile,
}

/// Pill severity for a gap (maps to the harness-deck card pill `level`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapLevel {
    /// Informational — no pill color.
    Info,
    /// Warning — amber.
    Warn,
    /// Error — red.
    Err,
}

impl GapLevel {
    /// harness-deck pill `level` string (`""` | `ok` | `warn` | `err`).
    #[must_use]
    pub fn as_pill_level(self) -> &'static str {
        match self {
            GapLevel::Info => "",
            GapLevel::Warn => "warn",
            GapLevel::Err => "err",
        }
    }
}

/// One coverage gap — a fixed ledger entry or a dynamically discovered gap.
///
/// Carried in every recap; the report builder (`deck.rs`) renders the gaps
/// section as a harness-deck `card-grid` (one card per [`GapNote`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GapNote {
    /// Stable machine code for the gap.
    pub code: GapCode,
    /// Which substrate source the gap pertains to (`None` for fleet-wide ledger gaps).
    pub source: Option<Source>,
    /// Short human-readable label (card title).
    pub title: String,
    /// Markdown detail (card body).
    pub detail: String,
    /// Pill severity.
    pub level: GapLevel,
    /// Where the gap was discovered (`None` for fixed ledger / dir-level gaps).
    pub raw_ref: Option<RawRef>,
}

impl GapNote {
    /// Short pill tag — the source name when the gap is source-scoped, else a
    /// category tag derived from the code (used as the card pill text).
    #[must_use]
    pub fn pill_tag(&self) -> String {
        if let Some(source) = self.source {
            return source_label(source).to_string();
        }
        match self.code {
            GapCode::SourcesNotWired => "M4".to_string(),
            GapCode::MissingSourceRoot => "missing".to_string(),
            GapCode::ParseFailure => "parse".to_string(),
            GapCode::UnresolvedJoin => "join".to_string(),
            GapCode::UnreadableCommitFile => "commit".to_string(),
            _ => "fleet".to_string(),
        }
    }
}

/// The shared ingestion event model's fixed six-item coverage-gaps ledger.
///
/// Appears in every recap report (invariant #4: "Gaps are reported, not
/// swallowed"). The six entries are returned in the shared spec's documented
/// order (ralph, orchestra, pi-no-git, codex-sqlite, unbounded-retention,
/// agy-glog-only).
#[must_use]
pub fn fixed_ledger() -> Vec<GapNote> {
    vec![
        GapNote {
            code: GapCode::Ralph,
            source: None,
            title: "ralph: zero durable logs".to_string(),
            detail: "ralph loops coding harnesses but writes no audit file; iterations are reconstructable only via backend transcripts + git. Fix is a chezmoi-territory handoff item.".to_string(),
            level: GapLevel::Warn,
            raw_ref: None,
        },
        GapNote {
            code: GapCode::Orchestra,
            source: None,
            title: "orchestra verify/audit: stdout-only".to_string(),
            detail: "The orchestra driver emits verify/audit results to stdout only — no audit file is written, so orchestration runs leave no durable trail beyond terminal scrollback.".to_string(),
            level: GapLevel::Warn,
            raw_ref: None,
        },
        GapNote {
            code: GapCode::PiNoGit,
            source: Some(Source::PiSession),
            title: "pi: no git fields".to_string(),
            detail: "pi transcripts carry no git branch/commit anywhere; commit correlation is cwd-only — the weakest commit provenance of any source.".to_string(),
            level: GapLevel::Warn,
            raw_ref: None,
        },
        GapNote {
            code: GapCode::CodexSqlite,
            source: Some(Source::Codex),
            title: "codex sqlite stores: unexplored".to_string(),
            detail: "`~/.codex/logs_2.sqlite` (and any sibling sqlite stores) are unexplored and may duplicate or extend the rollout JSONL hindsight parses; flagged, not parsed in v1.".to_string(),
            level: GapLevel::Info,
            raw_ref: None,
        },
        GapNote {
            code: GapCode::UnboundedRetention,
            source: None,
            title: "retention: unbounded everywhere".to_string(),
            detail: "Every substrate source retains transcripts without bound; plan for backfill and never assume a recap window is complete just because older files are absent.".to_string(),
            level: GapLevel::Warn,
            raw_ref: None,
        },
        GapNote {
            code: GapCode::AgyGlogOnly,
            source: Some(Source::Agy),
            title: "agy: glog text only".to_string(),
            detail: "agy emits glog text logs; its conversation SQLite stores under `~/.gemini/antigravity-cli/conversations/` are unparsed in v1, so agy coverage is lifecycle + quota only even once wired.".to_string(),
            level: GapLevel::Warn,
            raw_ref: None,
        },
    ]
}

/// M3 scope gap: agy + full guardian parsing land in M4. Until then their
/// absence is reported, never silently omitted.
#[must_use]
pub fn sources_not_wired() -> GapNote {
    GapNote {
        code: GapCode::SourcesNotWired,
        source: None,
        title: "agy/guardian sources not yet wired (M4)".to_string(),
        detail: "The agy lifecycle+quota glog parser and the full guardian_decision schema (mode/category/decision/outcome/target with the 200-char truncation invariant) land in M4. Until then these sources contribute zero events to the recap; pi-observability's minimal guardian_decision pass-through events are present but carry only ts/session/event.".to_string(),
        level: GapLevel::Warn,
        raw_ref: None,
    }
}

/// A configured source root was missing or not a directory.
#[must_use]
pub fn missing_source_root(source: Option<Source>, root: &Path) -> GapNote {
    GapNote {
        code: GapCode::MissingSourceRoot,
        source,
        title: format!(
            "missing source root: {}",
            source.map_or("source", source_label)
        ),
        detail: format!(
            "Source root `{}` is absent or not a directory; no files were scanned for this source. Events from it are necessarily absent from this recap.",
            root.display()
        ),
        level: GapLevel::Warn,
        raw_ref: None,
    }
}

/// A record failed to parse (malformed JSON, missing required field, …).
#[must_use]
pub fn parse_failure(source: Source, path: &str, line: u64, reason: &str) -> GapNote {
    GapNote {
        code: GapCode::ParseFailure,
        source: Some(source),
        title: "parse failure".to_string(),
        detail: format!("`{path}:{line}` — {reason}"),
        level: GapLevel::Warn,
        raw_ref: Some(RawRef {
            path: path.to_string(),
            line,
        }),
    }
}

/// A best-effort join could not be resolved (pi-observability `sessionFile`,
/// Claude subagent `toolUseId`, …).
#[must_use]
pub fn unresolved_join(source: Source, path: &str, line: u64, reason: &str) -> GapNote {
    GapNote {
        code: GapCode::UnresolvedJoin,
        source: Some(source),
        title: "unresolved join".to_string(),
        detail: format!("`{path}:{line}` — {reason}"),
        level: GapLevel::Warn,
        raw_ref: Some(RawRef {
            path: path.to_string(),
            line,
        }),
    }
}

/// A `git commit -F <path>` target was unreadable (ephemeral scratch file).
#[must_use]
pub fn unreadable_commit_file(source: Source, path: &str, line: u64, reason: &str) -> GapNote {
    GapNote {
        code: GapCode::UnreadableCommitFile,
        source: Some(source),
        title: "unreadable commit message file".to_string(),
        detail: format!("`{path}:{line}` — {reason}"),
        level: GapLevel::Info,
        raw_ref: Some(RawRef {
            path: path.to_string(),
            line,
        }),
    }
}

/// Classify a per-source record gap (`{path, line, reason}`) into a [`GapNote`]
/// by inspecting the reason text.
///
/// Used by the recap orchestrator to convert each source parser's own gap
/// type (`ClaudeCodeGap` / `CodexGap` / `PiGap`) into the shared [`GapNote`]
/// shape without the orchestrator needing to know each parser's gap enum.
#[must_use]
pub fn from_record_gap(source: Source, path: &str, line: u64, reason: &str) -> GapNote {
    if reason.contains("unreadable commit message file") {
        unreadable_commit_file(source, path, line, reason)
    } else if reason.contains("unresolved sessionFile join")
        || reason.contains("unresolved subagent")
    {
        unresolved_join(source, path, line, reason)
    } else {
        parse_failure(source, path, line, reason)
    }
}

/// kebab-case label for a [`Source`], mirroring its serde representation.
#[must_use]
pub fn source_label(source: Source) -> &'static str {
    match source {
        Source::ClaudeCode => "claude-code",
        Source::PiSession => "pi-session",
        Source::PiObservability => "pi-observability",
        Source::Guardian => "guardian",
        Source::Codex => "codex",
        Source::Agy => "agy",
        Source::HarnessDeck => "harness-deck",
        Source::Beads => "beads",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn fixed_ledger_has_exactly_the_six_shared_spec_entries_in_order() {
        let ledger = fixed_ledger();
        assert_eq!(ledger.len(), 6, "the shared ledger is six entries");
        let codes: Vec<GapCode> = ledger.iter().map(|g| g.code).collect();
        assert_eq!(
            codes,
            vec![
                GapCode::Ralph,
                GapCode::Orchestra,
                GapCode::PiNoGit,
                GapCode::CodexSqlite,
                GapCode::UnboundedRetention,
                GapCode::AgyGlogOnly,
            ]
        );
    }

    #[test]
    fn fixed_ledger_entries_have_nonempty_title_and_detail() {
        for gap in fixed_ledger() {
            assert!(!gap.title.is_empty(), "title must be non-empty");
            assert!(!gap.detail.is_empty(), "detail must be non-empty");
            assert!(gap.raw_ref.is_none(), "ledger gaps carry no raw_ref");
        }
    }

    #[test]
    fn sources_not_wired_is_the_m4_scope_gap() {
        let gap = sources_not_wired();
        assert_eq!(gap.code, GapCode::SourcesNotWired);
        assert_eq!(gap.level, GapLevel::Warn);
        assert!(gap.title.contains("agy/guardian"));
        assert!(gap.detail.contains("M4"));
        assert!(gap.source.is_none());
    }

    #[test]
    fn from_record_gap_classifies_unreadable_commit_files() {
        let gap = from_record_gap(
            Source::ClaudeCode,
            "x.jsonl",
            8,
            "unreadable commit message file /tmp/missing.txt: not found",
        );
        assert_eq!(gap.code, GapCode::UnreadableCommitFile);
        assert_eq!(gap.source, Some(Source::ClaudeCode));
        assert_eq!(
            gap.raw_ref,
            Some(RawRef {
                path: "x.jsonl".to_string(),
                line: 8,
            })
        );
    }

    #[test]
    fn from_record_gap_classifies_unresolved_sessionfile_joins() {
        let gap = from_record_gap(
            Source::PiObservability,
            "obs.jsonl",
            3,
            "unresolved sessionFile join missing.jsonl: not found",
        );
        assert_eq!(gap.code, GapCode::UnresolvedJoin);
    }

    #[test]
    fn from_record_gap_classifies_unresolved_subagent_joins() {
        let gap = from_record_gap(
            Source::ClaudeCode,
            "agent.jsonl",
            1,
            "unresolved subagent toolUseId toolu_xyz",
        );
        assert_eq!(gap.code, GapCode::UnresolvedJoin);
    }

    #[test]
    fn from_record_gap_defaults_to_parse_failure() {
        let gap = from_record_gap(Source::Codex, "rollout.jsonl", 1, "malformed JSON: eof");
        assert_eq!(gap.code, GapCode::ParseFailure);
        assert!(gap.detail.contains("rollout.jsonl:1"));
        assert!(gap.detail.contains("malformed JSON"));
    }

    #[test]
    fn missing_source_root_mentions_the_root_path() {
        let gap = missing_source_root(Some(Source::Agy), Path::new("/home/u/.gemini/missing"));
        assert_eq!(gap.code, GapCode::MissingSourceRoot);
        assert_eq!(gap.source, Some(Source::Agy));
        assert!(gap.detail.contains("/home/u/.gemini/missing"));
        assert!(gap.raw_ref.is_none());
    }

    #[test]
    fn gap_level_maps_to_harness_deck_pill_levels() {
        assert_eq!(GapLevel::Info.as_pill_level(), "");
        assert_eq!(GapLevel::Warn.as_pill_level(), "warn");
        assert_eq!(GapLevel::Err.as_pill_level(), "err");
    }

    #[test]
    fn pill_tag_uses_source_label_for_source_scoped_gaps() {
        let gap = parse_failure(Source::Codex, "x", 1, "bad");
        assert_eq!(gap.pill_tag(), "codex");
    }

    #[test]
    fn pill_tag_uses_category_for_fleet_and_scope_gaps() {
        assert_eq!(sources_not_wired().pill_tag(), "M4");
        assert_eq!(fixed_ledger()[0].pill_tag(), "fleet");
    }
}

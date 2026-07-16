//! agy glog parser — `~/.gemini/antigravity-cli/log/cli-*.log` (M4, lifecycle+quota only).

use crate::event::{Agent, Event, EventKind, RawRef, Repo, Source, Tool, Usage};
use crate::sources::{DiscoveryResult, log_discovery_gaps, read_dir_entries};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

/// A parser gap discovered while reading an agy glog file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyGap {
    /// Source path where the gap was discovered.
    pub path: String,
    /// 1-based source line.
    pub line: u64,
    /// Human-readable reason to surface in the recap gaps section.
    pub reason: String,
}

/// Events plus per-record gaps produced by the agy glog parser.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgyParseResult {
    /// Normalized lifecycle/quota events emitted from recognized glog lines.
    pub events: Vec<Event>,
    /// Non-fatal gaps emitted for date mismatches or malformed recognized lines.
    pub gaps: Vec<AgyGap>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgyCheckpoint {
    cwd: Option<String>,
    current_model: Option<String>,
}

struct AgyParser<'a> {
    path: &'a str,
    contents: &'a str,
    first_line: u64,
    session_id: String,
    filename_date: Option<FilenameDate<'a>>,
    events: Vec<Event>,
    gaps: Vec<AgyGap>,
    cwd: Option<String>,
    current_model: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct FilenameDate<'a> {
    year: &'a str,
    month: &'a str,
    day: &'a str,
    mmdd: &'a str,
}

#[derive(Debug, Clone, Copy)]
struct GlogPrefix<'a> {
    mmdd: &'a str,
    time: &'a str,
}

impl<'a> AgyParser<'a> {
    fn new(path: &'a str, contents: &'a str) -> Self {
        Self::from_checkpoint(path, contents, 1, AgyCheckpoint::default())
    }

    fn from_checkpoint(
        path: &'a str,
        contents: &'a str,
        first_line: u64,
        checkpoint: AgyCheckpoint,
    ) -> Self {
        Self {
            path,
            contents,
            first_line,
            session_id: session_id_from_path(path),
            filename_date: filename_date(path),
            events: Vec::new(),
            gaps: Vec::new(),
            cwd: checkpoint.cwd,
            current_model: checkpoint.current_model,
        }
    }

    fn parse(&mut self) -> AgyParseResult {
        let contents = self.contents;
        for (index, line) in contents.lines().enumerate() {
            let line_number = one_based_line(index).saturating_add(self.first_line.saturating_sub(1));
            if line.trim().is_empty() {
                continue;
            }
            let Some(prefix) = glog_prefix(line) else {
                continue;
            };
            let Some(ts) = self.timestamp(prefix, line_number) else {
                continue;
            };

            if line.contains("Creating CLI server backend") {
                self.handle_session_start(line, line_number, &ts);
            } else if line.contains("model_config_manager.go:157]")
                && line.contains("Propagating selected model override to backend")
            {
                self.handle_model_selection(line, line_number, &ts);
            } else if line.contains("RESOURCE_EXHAUSTED") {
                self.handle_resource_exhausted(line, line_number, &ts);
            }
        }

        AgyParseResult {
            events: std::mem::take(&mut self.events),
            gaps: std::mem::take(&mut self.gaps),
        }
    }

    fn checkpoint(&self) -> AgyCheckpoint {
        AgyCheckpoint {
            cwd: self.cwd.clone(),
            current_model: self.current_model.clone(),
        }
    }

    fn timestamp(&mut self, prefix: GlogPrefix<'_>, line_number: u64) -> Option<String> {
        let Some(filename_date) = self.filename_date else {
            self.gap(
                line_number,
                "filename does not contain a cli-YYYYMMDD timestamp".to_string(),
            );
            return None;
        };
        if prefix.mmdd != filename_date.mmdd {
            self.gap(
                line_number,
                format!(
                    "glog MMDD {} disagrees with filename MMDD {}; skipped to avoid wrong date",
                    prefix.mmdd, filename_date.mmdd
                ),
            );
            return None;
        }
        Some(format!(
            "{}-{}-{}T{}Z",
            filename_date.year, filename_date.month, filename_date.day, prefix.time
        ))
    }

    fn handle_session_start(&mut self, line: &str, line_number: u64, ts: &str) {
        if let Some(cwd) = workspace_dir(line) {
            self.cwd = Some(cwd.to_string());
        }
        let event = self.build_event(
            ts,
            line_number,
            EventKind::SessionStart,
            Tool {
                name: "session".to_string(),
                input_summary: String::new(),
            },
        );
        self.events.push(event);
    }

    fn handle_model_selection(&mut self, line: &str, line_number: u64, ts: &str) {
        let Some(label) = selected_model_label(line) else {
            self.gap(
                line_number,
                "model-selection line missing label".to_string(),
            );
            return;
        };
        self.current_model = Some(label.to_string());
        let event = self.build_event(
            ts,
            line_number,
            EventKind::SessionStart,
            Tool {
                name: "model_selection".to_string(),
                input_summary: label.to_string(),
            },
        );
        self.events.push(event);
    }

    fn handle_resource_exhausted(&mut self, line: &str, line_number: u64, ts: &str) {
        let input_summary = quota_reset_duration(line).map_or_else(
            || "RESOURCE_EXHAUSTED".to_string(),
            |duration| format!("Resets in {duration}"),
        );
        let event = self.build_event(
            ts,
            line_number,
            EventKind::Quota,
            Tool {
                name: "RESOURCE_EXHAUSTED".to_string(),
                input_summary,
            },
        );
        self.events.push(event);
    }

    fn build_event(&self, ts: &str, line_number: u64, kind: EventKind, tool: Tool) -> Event {
        Event {
            ts: ts.to_string(),
            source: Source::Agy,
            kind,
            session_id: self.session_id.clone(),
            parent_ref: String::new(),
            agent: Agent {
                model: self.current_model.clone().unwrap_or_default(),
                provider: "google".to_string(),
                harness: "agy".to_string(),
                tier: None,
            },
            repo: Repo {
                cwd: self.cwd.clone().unwrap_or_default(),
                git_branch: None,
                git_commit: None,
            },
            tool,
            usage: Usage::default(),
            raw_ref: RawRef {
                path: self.path.to_string(),
                line: line_number,
            },
        }
    }

    fn gap(&mut self, line: u64, reason: String) {
        self.gaps.push(AgyGap {
            path: self.path.to_string(),
            line,
            reason,
        });
    }
}

/// Parse one agy glog string.
#[must_use]
pub fn parse_str(path: &str, contents: &str) -> AgyParseResult {
    let mut parser = AgyParser::new(path, contents);
    parser.parse()
}

pub(crate) fn parse_incremental(
    path: &str,
    contents: &str,
    first_line: u64,
    checkpoint: AgyCheckpoint,
) -> (AgyParseResult, AgyCheckpoint) {
    let mut parser = AgyParser::from_checkpoint(path, contents, first_line, checkpoint);
    let parsed = parser.parse();
    (parsed, parser.checkpoint())
}

/// Discover agy CLI glog files below a log root (recursive).
///
/// agy writes one `cli-<timestamp>.log` file per invocation. Files are
/// returned sorted for stable ordering.
pub fn discover_log_files(root: &Path) -> io::Result<Vec<PathBuf>> {
    let result = discover_log_files_with_gaps(root)?;
    log_discovery_gaps(&result.gaps);
    Ok(result.files)
}

pub(crate) fn discover_log_files_with_gaps(root: &Path) -> io::Result<DiscoveryResult> {
    let mut files = Vec::new();
    let mut gaps = Vec::new();
    visit_log_files(root, &mut files, &mut gaps)?;
    files.sort();
    Ok(DiscoveryResult { files, gaps })
}

fn visit_log_files(
    path: &Path,
    files: &mut Vec<PathBuf>,
    gaps: &mut Vec<crate::sources::DiscoveryGap>,
) -> io::Result<()> {
    if path.is_file() {
        if path.extension().and_then(OsStr::to_str) == Some("log")
            && path
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| name.starts_with("cli-"))
        {
            files.push(path.to_path_buf());
        }
        return Ok(());
    }
    if !path.is_dir() {
        return Ok(());
    }
    for child in read_dir_entries(path, gaps)? {
        if let Err(err) = visit_log_files(&child, files, gaps) {
            gaps.push(crate::sources::DiscoveryGap {
                path: child,
                reason: format!("unreadable discovery path: {err}"),
            });
        }
    }
    Ok(())
}

fn filename_date(path: &str) -> Option<FilenameDate<'_>> {
    let file_name = Path::new(path).file_name()?.to_str()?;
    let rest = file_name.strip_prefix("cli-")?;
    let date = rest.get(..8)?;
    if !date.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(FilenameDate {
        year: &date[0..4],
        month: &date[4..6],
        day: &date[6..8],
        mmdd: &date[4..8],
    })
}

fn session_id_from_path(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .and_then(OsStr::to_str)
        .and_then(|stem| stem.strip_prefix("cli-"))
        .unwrap_or(path)
        .to_string()
}

fn glog_prefix(line: &str) -> Option<GlogPrefix<'_>> {
    let mmdd = line.get(1..5)?;
    let time = line.get(6..21)?;
    if line.get(5..6) != Some(" ") || line.get(21..22) != Some(" ") {
        return None;
    }
    if !mmdd.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if !is_glog_time(time) {
        return None;
    }
    Some(GlogPrefix { mmdd, time })
}

fn is_glog_time(time: &str) -> bool {
    let bytes = time.as_bytes();
    bytes.len() == 15
        && bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && bytes[2] == b':'
        && bytes[3].is_ascii_digit()
        && bytes[4].is_ascii_digit()
        && bytes[5] == b':'
        && bytes[6].is_ascii_digit()
        && bytes[7].is_ascii_digit()
        && bytes[8] == b'.'
        && bytes[9..].iter().all(u8::is_ascii_digit)
}

fn workspace_dir(line: &str) -> Option<&str> {
    let start = line.find("workspaceDirs=[")? + "workspaceDirs=[".len();
    let rest = &line[start..];
    let end = rest.find(']')?;
    rest[..end]
        .split(',')
        .map(str::trim)
        .map(|path| path.trim_matches('"'))
        .find(|path| !path.is_empty())
}

fn selected_model_label(line: &str) -> Option<&str> {
    let start = line.find("label=\"")? + "label=\"".len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn quota_reset_duration(line: &str) -> Option<&str> {
    let start = line.find("Resets in ")? + "Resets in ".len();
    let rest = &line[start..];
    let end = rest
        .find(|ch: char| !(ch.is_ascii_digit() || matches!(ch, 'h' | 'm' | 's')))
        .unwrap_or(rest.len());
    (end > 0).then_some(&rest[..end])
}

fn one_based_line(index: usize) -> u64 {
    u64::try_from(index).map_or(u64::MAX, |line| line.saturating_add(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{EventKind, Source};
    use std::path::Path;

    const NORMAL_PATH: &str = "tests/fixtures/agy/cli-20260701_185852.log";
    const NORMAL_LOG: &str = include_str!("../../tests/fixtures/agy/cli-20260701_185852.log");
    const QUOTA_PATH: &str = "tests/fixtures/agy/cli-20260701_190000.log";
    const QUOTA_LOG: &str = include_str!("../../tests/fixtures/agy/cli-20260701_190000.log");
    const ROLLOVER_PATH: &str = "tests/fixtures/agy/cli-20260701_235959.log";
    const ROLLOVER_LOG: &str = include_str!("../../tests/fixtures/agy/cli-20260701_235959.log");

    #[test]
    fn parse_str_emits_session_start_and_model_selection_only() {
        let result = parse_str(NORMAL_PATH, NORMAL_LOG);

        assert!(result.gaps.is_empty(), "normal fixture should be gap-free");
        assert_eq!(
            result.events.len(),
            2,
            "noisy glog lines must not be modeled"
        );
        assert!(
            result
                .events
                .iter()
                .all(|event| event.source == Source::Agy)
        );
        assert!(
            result
                .events
                .iter()
                .all(|event| event.kind == EventKind::SessionStart)
        );
        assert!(
            result
                .events
                .iter()
                .all(|event| event.session_id == "20260701_185852")
        );

        let start = result
            .events
            .iter()
            .find(|event| event.tool.name == "session")
            .expect("session lifecycle event");
        assert_eq!(start.ts, "2026-07-01T18:58:52.901814Z");
        assert_eq!(start.repo.cwd, "/Users/tfinklea/git/hindsight-fixture");
        assert_eq!(start.raw_ref.line, 1);

        let model = result
            .events
            .iter()
            .find(|event| event.tool.name == "model_selection")
            .expect("model-selection lifecycle event");
        assert_eq!(model.ts, "2026-07-01T18:58:53.001000Z");
        assert_eq!(model.agent.model, "Gemini 3.5 Flash (Medium)");
        assert_eq!(model.tool.input_summary, "Gemini 3.5 Flash (Medium)");
        assert_eq!(model.raw_ref.line, 2);
    }

    #[test]
    fn parse_str_emits_resource_exhausted_quota_with_relative_reset_duration() {
        let result = parse_str(QUOTA_PATH, QUOTA_LOG);

        let quota = result
            .events
            .iter()
            .find(|event| event.kind == EventKind::Quota)
            .expect("RESOURCE_EXHAUSTED quota event");
        assert_eq!(quota.ts, "2026-07-01T19:00:01.123456Z");
        assert_eq!(quota.tool.name, "RESOURCE_EXHAUSTED");
        assert_eq!(quota.tool.input_summary, "Resets in 110h25m4s");
        assert_eq!(quota.raw_ref.line, 2);
    }

    #[test]
    fn parse_str_flags_midnight_rollover_mmdd_mismatch_as_gap_not_wrong_date() {
        let result = parse_str(ROLLOVER_PATH, ROLLOVER_LOG);

        assert!(
            result.events.is_empty(),
            "mismatched MMDD must not emit a wrong-date event"
        );
        assert_eq!(result.gaps.len(), 1);
        assert_eq!(result.gaps[0].path, ROLLOVER_PATH);
        assert_eq!(result.gaps[0].line, 1);
        assert!(result.gaps[0].reason.contains("MMDD"));
        assert!(result.gaps[0].reason.contains("0702"));
        assert!(result.gaps[0].reason.contains("0701"));
    }

    #[test]
    fn discover_log_files_finds_cli_logs_under_fixture_root() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/agy");

        let files = discover_log_files(&root).expect("discover agy fixtures");

        let names: Vec<String> = files
            .iter()
            .filter_map(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_string)
            })
            .collect();
        assert!(names.contains(&"cli-20260701_185852.log".to_string()));
        assert!(names.contains(&"cli-20260701_190000.log".to_string()));
        assert!(names.contains(&"cli-20260701_235959.log".to_string()));
    }
}

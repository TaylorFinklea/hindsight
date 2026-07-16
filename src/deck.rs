//! harness-deck report builder + atomic publisher (bin-side shell).
//!
//! Mirrors the manifest/block shapes in
//! `~/git/harness-deck/samples/postgres-audit.report.json` and the
//! `harness-deck/report@1` contract (`hdeck contract`) — typed serde structs
//! with `skip_serializing_if` matching each Go struct's `omitempty`, so the
//! strict validator (`harness-deck validate`, which uses
//! `DisallowUnknownFields`) accepts every report hindsight writes.
//!
//! Publishes to the central reports dir:
//! `~/.harness/reports/hindsight/<run-id>/report.json`, `run-id` =
//! `recap-YYYYMMDD-HHMMSS` (UTC). The write is atomic (temp file + rename),
//! mirroring conductor's `deck.rs` and the contract's recommendation.
//!
//! Time formatting is std-only (`civil_from_days`, the inverse of recap's
//! `days_from_civil`) — no `chrono`, per the spec's "no date library" rule.

use std::env;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use hindsight::event::Source;
use hindsight::gaps::{GapLevel, GapNote, source_label};
use hindsight::recap::{CommitHighlight, Recap, SourceTally};

// ---------------------------------------------------------------------------
// Manifest types — mirror harness-deck/internal/manifest (Go) field-for-field
// ---------------------------------------------------------------------------

/// `harness-deck/report@1` manifest. Optional Go fields (`agent`, `scope`,
/// `kind`, `verdict`, `tags`, `meta`, `related`, `archived`, `live`) are
/// omitted entirely when hindsight doesn't set them, which the strict decoder
/// accepts (missing known fields are fine; only unknown fields are rejected).
#[derive(serde::Serialize)]
struct Manifest {
    schema: String,
    id: String,
    project: String,
    harness: String,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    status: String,
    created: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    verdict: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    meta: Vec<Kv>,
    blocks: Vec<Block>,
}

/// Ordered key/value metadata (`manifest.KV`).
#[derive(serde::Serialize)]
struct Kv {
    key: String,
    value: String,
}

/// One content block. Internally tagged by `type`; variant names rename to the
/// kebab-case block ids (`card-grid`, …) the contract expects.
#[derive(serde::Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum Block {
    Prose(ProseBlock),
    Metrics(MetricsBlock),
    Table(TableBlock),
    Timeline(TimelineBlock),
    CardGrid(CardGridBlock),
}

#[derive(serde::Serialize)]
struct ProseBlock {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pills: Vec<Pill>,
    markdown: String,
}

#[derive(serde::Serialize)]
struct MetricsBlock {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pills: Vec<Pill>,
    metrics: Vec<Metric>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    bars: Vec<Bar>,
}

#[derive(serde::Serialize)]
struct Metric {
    label: String,
    value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delta: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    color: Option<String>,
}

#[derive(serde::Serialize)]
struct Bar {
    label: String,
    pct: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    color: Option<String>,
}

#[derive(serde::Serialize)]
struct TableBlock {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pills: Vec<Pill>,
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
}

#[derive(serde::Serialize)]
struct TimelineBlock {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pills: Vec<Pill>,
    events: Vec<TimelineEvent>,
}

#[derive(serde::Serialize)]
struct TimelineEvent {
    time: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    markdown: String,
}

#[derive(serde::Serialize)]
struct CardGridBlock {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pills: Vec<Pill>,
    cards: Vec<Card>,
}

#[derive(serde::Serialize)]
struct Card {
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    markdown: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pills: Vec<Pill>,
}

#[derive(serde::Serialize)]
struct Pill {
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    level: Option<String>,
}

// ---------------------------------------------------------------------------
// Report construction
// ---------------------------------------------------------------------------

/// Build a `harness-deck/report@1` manifest from a [`Recap`] + run metadata.
#[must_use]
pub fn build_report(recap: &Recap, run_id: &str, created: &str) -> serde_json::Value {
    let active_sources = recap
        .per_source
        .iter()
        .filter(|t| t.events > 0)
        .count();
    let n_commits = recap.commits.len();
    let n_gaps = recap.gaps.len();

    let summary = format!(
        "Recap over the **{}** window found **{}** events across **{}** active source{} and **{}** repo{}, with **{}** `commit_evidence` highlight{}.\n\n**{}** coverage gaps are reported below — the six fixed fleet-wide ledger gaps, followed by any gaps discovered while scanning this run.",
        recap.since,
        recap.total_events,
        active_sources,
        plural_s(active_sources),
        recap.per_repo.len(),
        plural_s(recap.per_repo.len()),
        n_commits,
        plural_s(n_commits),
        n_gaps,
    );

    let metrics = build_metrics_block(recap);
    let table = build_repo_table(recap);
    let gaps_block = build_gaps_card_grid(recap);
    let footer = format!(
        "Generated by **hindsight recap** · run `{run_id}` · {created}.\n\nWindow: `{}`. Sources wired: claude-code, codex, pi-session, pi-observability, guardian, agy, harness-deck, beads.",
        recap.since,
    );

    let mut blocks: Vec<Block> = Vec::new();
    blocks.push(Block::Prose(ProseBlock {
        title: Some("executive summary".to_string()),
        pills: Vec::new(),
        markdown: summary,
    }));
    blocks.push(metrics);
    blocks.push(table);
    if !recap.commits.is_empty() {
        blocks.push(build_commit_timeline(recap));
    }
    blocks.push(gaps_block);
    blocks.push(Block::Prose(ProseBlock {
        title: Some("end of report".to_string()),
        pills: vec![Pill {
            text: format!("hindsight · {run_id}"),
            level: Some("ok".to_string()),
        }],
        markdown: footer,
    }));

    let manifest = Manifest {
        schema: "harness-deck/report@1".to_string(),
        id: run_id.to_string(),
        project: "hindsight".to_string(),
        harness: "hindsight".to_string(),
        title: "hindsight recap — fleet transcript recap".to_string(),
        kind: Some("recap".to_string()),
        scope: Some(recap.since.clone()),
        status: "done".to_string(),
        created: created.to_string(),
        verdict: Some(format!(
            "{} events · {} commits · {} gaps",
            recap.total_events, n_commits, n_gaps
        )),
        tags: vec!["recap".to_string(), "fleet".to_string()],
        meta: vec![
            Kv {
                key: "window".to_string(),
                value: recap.since.clone(),
            },
            Kv {
                key: "sources".to_string(),
                value: active_sources.to_string(),
            },
            Kv {
                key: "events".to_string(),
                value: recap.total_events.to_string(),
            },
            Kv {
                key: "commits".to_string(),
                value: n_commits.to_string(),
            },
            Kv {
                key: "gaps".to_string(),
                value: n_gaps.to_string(),
            },
        ],
        blocks,
    };

    serde_json::to_value(&manifest).expect("manifest serializes")
}

fn build_metrics_block(recap: &Recap) -> Block {
    let total = recap.total_events;
    let mut metrics: Vec<Metric> = recap
        .per_source
        .iter()
        .map(source_metric)
        .collect();
    metrics.push(Metric {
        label: "total".to_string(),
        value: total.to_string(),
        unit: Some("events".to_string()),
        delta: None,
        color: if total > 0 { Some("ok".to_string()) } else { None },
    });

    let bars: Vec<Bar> = recap
        .per_source
        .iter()
        .filter(|t| t.events > 0)
        .map(|t| Bar {
            label: source_label(t.source).to_string(),
            pct: if total == 0 {
                0.0
            } else {
                (usize_to_f64(t.events) / usize_to_f64(total)) * 100.0
            },
            color: Some(bar_color(t.source).to_string()),
        })
        .collect();

    Block::Metrics(MetricsBlock {
        title: Some("activity by source".to_string()),
        pills: vec![Pill {
            text: format!("{} sources", recap.per_source.len()),
            level: None,
        }],
        metrics,
        bars,
    })
}

fn source_metric(t: &SourceTally) -> Metric {
    Metric {
        label: source_label(t.source).to_string(),
        value: t.events.to_string(),
        unit: None,
        delta: if t.commits > 0 {
            Some(format!("{} commits", t.commits))
        } else {
            None
        },
        color: None,
    }
}

fn build_repo_table(recap: &Recap) -> Block {
    let rows: Vec<Vec<String>> = recap
        .per_repo
        .iter()
        .map(|t| {
            vec![
                t.repo.clone(),
                t.events.to_string(),
                t.commits.to_string(),
            ]
        })
        .collect();
    Block::Table(TableBlock {
        title: Some("activity by repo".to_string()),
        pills: Vec::new(),
        columns: vec!["repo".to_string(), "events".to_string(), "commits".to_string()],
        rows,
    })
}

fn build_commit_timeline(recap: &Recap) -> Block {
    let events: Vec<TimelineEvent> = recap
        .commits
        .iter()
        .map(commit_timeline_event)
        .collect();
    Block::Timeline(TimelineBlock {
        title: Some("commit evidence".to_string()),
        pills: vec![Pill {
            text: format!("{} commits", recap.commits.len()),
            level: None,
        }],
        events,
    })
}

fn commit_timeline_event(c: &CommitHighlight) -> TimelineEvent {
    let message = if c.message.is_empty() {
        "*(commit message not recovered)*".to_string()
    } else {
        c.message.clone()
    };
    TimelineEvent {
        time: c.ts.clone(),
        kind: Some("ok".to_string()),
        markdown: format!("**{}** · `{}` · {}", c.repo, source_label(c.source), message),
    }
}

fn build_gaps_card_grid(recap: &Recap) -> Block {
    let cards: Vec<Card> = recap
        .gaps
        .iter()
        .map(gap_card)
        .collect();
    Block::CardGrid(CardGridBlock {
        title: Some("coverage gaps".to_string()),
        pills: vec![Pill {
            text: format!("{} gaps", recap.gaps.len()),
            level: Some("warn".to_string()),
        }],
        cards,
    })
}

fn gap_card(g: &GapNote) -> Card {
    let level = match g.level {
        GapLevel::Info => None,
        GapLevel::Warn => Some("warn".to_string()),
        GapLevel::Err => Some("err".to_string()),
    };
    Card {
        title: g.title.clone(),
        markdown: Some(g.detail.clone()),
        pills: vec![Pill {
            text: g.pill_tag(),
            level,
        }],
    }
}

fn usize_to_f64(value: usize) -> f64 {
    u32::try_from(value).map_or(f64::from(u32::MAX), f64::from)
}

fn bar_color(source: Source) -> &'static str {
    match source {
        Source::ClaudeCode | Source::Agy => "cyan",
        Source::Codex | Source::HarnessDeck => "magenta",
        Source::PiSession | Source::Beads => "yellow",
        Source::PiObservability => "green",
        Source::Guardian => "red",
    }
}

fn plural_s(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

// ---------------------------------------------------------------------------
// Run-id + created (UTC, std-only civil_from_days)
// ---------------------------------------------------------------------------

/// `recap-YYYYMMDD-HHMMSS` (UTC) from a [`SystemTime`].
#[must_use]
pub fn run_id(now: SystemTime) -> String {
    let (y, mo, d, h, mi, s) = utc_components(now);
    format!("recap-{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

/// `YYYY-MM-DDTHH:MM:SSZ` (RFC3339 UTC) from a [`SystemTime`].
#[must_use]
pub fn created(now: SystemTime) -> String {
    let (y, mo, d, h, mi, s) = utc_components(now);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

fn utc_components(now: SystemTime) -> (i64, u32, u32, u64, u64, u64) {
    let secs = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400) as u64;
    let (y, mo, d) = civil_from_days(days);
    (y, mo, d, rem / 3600, (rem % 3600) / 60, rem % 60)
}

/// Howard Hinnant's `civil_from_days` — inverse of `days_from_civil`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let month = u32::try_from(m).unwrap_or_default();
    let day = u32::try_from(d).unwrap_or_default();
    (if m <= 2 { y + 1 } else { y }, month, day)
}

// ---------------------------------------------------------------------------
// Publishing — atomic temp + rename
// ---------------------------------------------------------------------------

/// Default central reports root: `~/.harness/reports` (`None` if `$HOME` unset).
#[must_use]
pub fn default_reports_root() -> Option<PathBuf> {
    env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| Path::new(&h).join(".harness").join("reports"))
}

/// Publish a recap to `<reports_root>/hindsight/<run-id>/report.json`
/// (atomic temp + rename). Returns the final report path.
pub fn publish_to(recap: &Recap, now: SystemTime, reports_root: &Path) -> io::Result<PathBuf> {
    let run_id = run_id(now);
    let created = created(now);
    let manifest = build_report(recap, &run_id, &created);
    let json = serde_json::to_string_pretty(&manifest).map_err(io_error)?;

    let dir = reports_root.join("hindsight").join(&run_id);
    fs::create_dir_all(&dir)?;

    let tmp = dir.join(".report.json.tmp");
    let final_path = dir.join("report.json");
    fs::write(&tmp, &json)?;
    fs::rename(&tmp, &final_path)?;
    Ok(final_path)
}

/// Publish a recap to the default central reports root (`~/.harness/reports`).
pub fn publish(recap: &Recap, now: SystemTime) -> io::Result<PathBuf> {
    let root = default_reports_root().ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "HOME not set; cannot resolve reports root")
    })?;
    publish_to(recap, now, &root)
}

fn io_error(e: serde_json::Error) -> io::Error {
    io::Error::other(e)
}

impl fmt::Display for Manifest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("hindsight recap manifest")
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use hindsight::recap::{RecapRoots, rfc3339_to_epoch};
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn fixture_now() -> SystemTime {
        // 2026-07-02T13:00:00Z
        SystemTime::UNIX_EPOCH
            + Duration::from_secs(
                u64::try_from(rfc3339_to_epoch("2026-07-02T13:00:00Z").unwrap()).unwrap(),
            )
    }

    fn fixture_roots() -> RecapRoots {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        RecapRoots {
            claude_code: manifest.join("tests/fixtures/claude-code"),
            codex: manifest.join("tests/fixtures/codex"),
            pi_sessions: manifest.join("tests/fixtures/pi-session"),
            pi_observability: manifest.join("tests/fixtures/pi-observability"),
            agy: manifest.join("tests/fixtures/agy"),
            harness_deck: manifest.join("tests/fixtures/harness-deck"),
            beads: manifest.join("tests/fixtures/beads"),
            conductor: manifest.join("tests/fixtures/conductor"),
        }
    }

    fn fixture_recap() -> Recap {
        hindsight::recap::run(&fixture_roots(), "2020-01-01T00:00:00Z", fixture_now())
            .expect("fixture recap run")
    }

    fn unique_temp_root() -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!("hindsight-deck-test-{}-{n}", std::process::id()))
    }

    #[test]
    fn run_id_is_recap_prefix_plus_utc_timestamp() {
        assert_eq!(run_id(fixture_now()), "recap-20260702-130000");
    }

    #[test]
    fn created_is_rfc3339_utc() {
        assert_eq!(created(fixture_now()), "2026-07-02T13:00:00Z");
    }

    #[test]
    fn build_report_has_the_required_top_level_fields_and_schema() {
        let recap = fixture_recap();
        let v = build_report(&recap, "recap-20260702-130000", "2026-07-02T13:00:00Z");

        assert_eq!(v["schema"], "harness-deck/report@1");
        assert_eq!(v["id"], "recap-20260702-130000");
        assert_eq!(v["project"], "hindsight");
        assert_eq!(v["harness"], "hindsight");
        assert_eq!(v["status"], "done");
        assert_eq!(v["created"], "2026-07-02T13:00:00Z");
        assert!(v["blocks"].is_array());
        assert!(v["blocks"].as_array().unwrap().len() >= 5);
        // Optional fields hindsight sets.
        assert_eq!(v["kind"], "recap");
        assert!(v["meta"].is_array());
        assert!(v["tags"].is_array());
    }

    #[test]
    fn build_report_gaps_card_grid_lists_the_six_fixed_ledger_entries() {
        let recap = fixture_recap();
        let v = build_report(&recap, "recap-test", "2026-07-02T13:00:00Z");
        let blocks = v["blocks"].as_array().unwrap();
        let card_grid = blocks
            .iter()
            .find(|b| b["type"] == "card-grid")
            .expect("a card-grid gaps block is present");
        let cards = card_grid["cards"].as_array().unwrap();
        assert!(cards.len() >= 6, "at least six fixed-ledger gap cards");
        let titles: Vec<&str> = cards.iter().map(|c| c["title"].as_str().unwrap()).collect();
        assert!(titles.iter().any(|t| t.contains("ralph")));
        assert!(titles.iter().any(|t| t.contains("orchestra")));
        assert!(titles.iter().any(|t| t.contains("pi: no git")));
        assert!(titles.iter().any(|t| t.contains("codex sqlite")));
        assert!(titles.iter().any(|t| t.contains("retention")));
        assert!(titles.iter().any(|t| t.contains("agy: glog")));
    }

    #[test]
    fn build_report_copy_names_all_wired_sources_without_the_stale_scope_gap() {
        let recap = fixture_recap();
        let report = build_report(&recap, "recap-test", "2026-07-02T13:00:00Z").to_string();

        assert!(
            report.contains(
                "Sources wired: claude-code, codex, pi-session, pi-observability, guardian, agy, harness-deck, beads"
            ),
            "footer must name every wired source"
        );
        assert!(!report.contains("not-yet-wired"));
        assert!(!report.contains("arrive in M4"));
    }

    #[test]
    fn build_report_metrics_and_table_blocks_are_well_formed() {
        let recap = fixture_recap();
        let v = build_report(&recap, "recap-test", "2026-07-02T13:00:00Z");
        let blocks = v["blocks"].as_array().unwrap();

        let metrics = blocks
            .iter()
            .find(|b| b["type"] == "metrics")
            .expect("metrics block present");
        assert!(
            metrics["metrics"].as_array().unwrap().len() >= 2,
            "metrics block has at least per-source + total"
        );

        let table = blocks
            .iter()
            .find(|b| b["type"] == "table")
            .expect("table block present");
        assert_eq!(
            table["columns"].as_array().unwrap().len(),
            3,
            "repo table has three columns"
        );
        // Every row has exactly three cells (mirrors the validator's row-length check).
        for row in table["rows"].as_array().unwrap() {
            assert_eq!(row.as_array().unwrap().len(), 3);
        }
    }

    #[test]
    fn build_report_omits_timeline_when_there_are_no_commits() {
        // A recap in a far-future window has zero in-window events/commits.
        let empty = Recap {
            since: "2099".to_string(),
            total_events: 0,
            per_source: vec![hindsight::recap::SourceTally {
                source: Source::ClaudeCode,
                events: 0,
                commits: 0,
            }],
            per_repo: Vec::new(),
            commits: Vec::new(),
            gaps: hindsight::gaps::fixed_ledger(),
        };
        let v = build_report(&empty, "recap-empty", "2026-07-02T13:00:00Z");
        let types: Vec<&str> = v["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert!(
            !types.contains(&"timeline"),
            "no timeline block when there are no commits (empty timeline fails validation)"
        );
        assert!(types.contains(&"card-grid"));
        assert!(types.contains(&"metrics"));
    }

    #[test]
    fn publish_to_writes_report_json_atomically() {
        let recap = fixture_recap();
        let root = unique_temp_root();
        let path = publish_to(&recap, fixture_now(), &root).expect("publish");
        assert_eq!(path.file_name().unwrap(), "report.json");
        assert!(path.exists(), "report.json exists after rename");
        assert!(
            !root.join("hindsight/recap-20260702-130000/.report.json.tmp").exists(),
            "temp file renamed away"
        );
        // The file parses as JSON and carries the schema.
        let body = fs::read_to_string(&path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["schema"], "harness-deck/report@1");
        assert_eq!(v["id"], "recap-20260702-130000");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn published_report_validates_with_harness_deck_when_available() {
        let recap = fixture_recap();
        let root = unique_temp_root();
        let path = publish_to(&recap, fixture_now(), &root).expect("publish");

        // Skip (pass) when the harness-deck binary is not on PATH — the
        // acceptance is "validates IF available", not "available everywhere".
        let Ok(bin) = which_harness_deck() else {
            eprintln!(
                "harness-deck not on PATH; skipping strict validate (report at {})",
                path.display()
            );
            let _ = fs::remove_dir_all(&root);
            return;
        };

        let output = Command::new(bin).arg("validate").arg(&path).output();
        let _ = fs::remove_dir_all(&root);
        let output = output.expect("spawn harness-deck validate");
        assert!(
            output.status.success(),
            "harness-deck validate failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn which_harness_deck() -> io::Result<PathBuf> {
        // Prefer an explicit PATH lookup so the test is honest about availability.
        let candidates = ["harness-deck", "hdeck"];
        for c in candidates {
            let out = Command::new("sh")
                .args(["-c", &format!("command -v {c}")])
                .output()?;
            if out.status.success() {
                let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !p.is_empty() {
                    return Ok(PathBuf::from(p));
                }
            }
        }
        Err(io::Error::new(io::ErrorKind::NotFound, "harness-deck not on PATH"))
    }
}

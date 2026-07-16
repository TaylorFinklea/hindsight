//! Conductor `run@1` manifests and `event@1` run logs.

use crate::store::Store;
use rusqlite::params;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

const RUN_SCHEMA: &str = "conductor/run@1";
const EVENT_SCHEMA: &str = "conductor/event@1";

/// A validation gap found while reading a Conductor run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConductorGap {
    /// The manifest or event file containing the gap.
    pub path: String,
    /// One-based line number; manifest-level gaps use line one.
    pub line: u64,
    /// Fail-closed validation detail.
    pub reason: String,
}

/// A normalized Conductor run suitable for scorecard queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConductorRun {
    /// Stable Conductor run ID.
    pub id: String,
    /// Closed Conductor job kind.
    pub job: String,
    /// Target repository and optional Bead.
    pub target: String,
    /// Manifest creation timestamp.
    pub started_at: String,
    /// Last manifest update timestamp, for finished runs.
    pub completed_at: Option<String>,
    /// Terminal outcome, when present.
    pub outcome: Option<String>,
    /// Configured mechanical verifier.
    pub verifier_ref: Option<String>,
}

/// One normalized attempt assembled from attempt events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConductorAttempt {
    /// Stable derived attempt ID.
    pub id: String,
    /// Owning run ID.
    pub run_id: String,
    /// Opaque Bursar profile ID.
    pub profile_id: String,
    /// Job dimension copied from the run.
    pub job: String,
    /// Attempt start timestamp.
    pub started_at: String,
    /// Attempt completion timestamp, when present.
    pub completed_at: Option<String>,
    /// Worker or verifier outcome.
    pub outcome: Option<String>,
    /// Verifier result reference.
    pub verifier_ref: Option<String>,
    /// Reviewer result reference.
    pub reviewer_ref: Option<String>,
    /// Provider-reported input tokens.
    pub input_tokens: Option<i64>,
    /// Provider-reported output tokens.
    pub output_tokens: Option<i64>,
    /// Provider-reported cost as a decimal string.
    pub cost_usd: Option<String>,
    /// Optional task tier dimension.
    pub task_tier: Option<String>,
    /// Optional task complexity dimension.
    pub complexity: Option<String>,
}

/// An artifact identity; content is never copied into the derived store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConductorArtifact {
    /// Stable derived artifact row ID.
    pub id: String,
    /// Optional owning attempt.
    pub attempt_id: Option<String>,
    /// Redacted artifact category.
    pub kind: String,
    /// Canonical relative or external path from the contract.
    pub path: String,
    /// SHA-256 identity supplied by Conductor.
    pub content_hash: String,
}

/// Parsed run data and all visible validation gaps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConductorParseResult {
    /// Validated run, if the manifest was structurally usable.
    pub run: Option<ConductorRun>,
    /// Derived attempts from the event stream.
    pub attempts: Vec<ConductorAttempt>,
    /// Valid artifact identities from the manifest and event stream.
    pub artifacts: Vec<ConductorArtifact>,
    /// Schema, sequence, identity, and hash gaps.
    pub gaps: Vec<ConductorGap>,
}

/// Counts written by one Conductor run ingestion.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConductorIngestReport {
    /// Whether a new run row was written.
    pub runs_written: usize,
    /// New attempt rows written.
    pub attempts_written: usize,
    /// New artifact rows written.
    pub artifacts_written: usize,
    /// New coverage-gap rows written.
    pub gaps_written: usize,
}

/// Error returned when the store or run directory cannot be read or updated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConductorIngestError {
    message: String,
}

impl ConductorIngestError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ConductorIngestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConductorIngestError {}

impl From<rusqlite::Error> for ConductorIngestError {
    fn from(error: rusqlite::Error) -> Self {
        Self::new(error.to_string())
    }
}

#[derive(Debug, Clone, Deserialize)]
struct ArtifactRef {
    path: String,
    sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
struct Target {
    repo: String,
    bead: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct ProfileEnvelope {
    #[serde(default)]
    profiles: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct Verifier {
    mechanical: Option<String>,
    qualitative: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct Manifest {
    schema: String,
    run_id: String,
    job: String,
    target: Target,
    created_at: String,
    updated_at: String,
    approved_profiles: ProfileEnvelope,
    limits: Value,
    bursar_roster_artifact: Option<ArtifactRef>,
    verifier: Verifier,
    #[serde(default)]
    artifacts: Vec<ArtifactRef>,
    lifecycle: String,
    outcome: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct Usage {
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cost_usd: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct RunEvent {
    event_id: String,
    run_id: String,
    seq: u64,
    ts: String,
    kind: String,
    job: String,
    profile_id: Option<String>,
    target: Target,
    #[serde(default)]
    artifact_refs: Vec<ArtifactRef>,
    outcome: Option<String>,
    #[serde(default)]
    usage: Usage,
    task_tier: Option<String>,
    complexity: Option<String>,
}

struct AttemptBuilder {
    attempt: ConductorAttempt,
}

/// Parse one `<run-dir>` containing `manifest.json` and `events.jsonl`.
#[must_use]
pub fn parse_run_dir(run_dir: &Path) -> ConductorParseResult {
    let manifest_path = run_dir.join("manifest.json");
    let mut result = ConductorParseResult::default();
    let manifest = match read_json::<Manifest>(&manifest_path, &mut result.gaps) {
        Some(manifest) => manifest,
        None => return result,
    };
    if manifest.schema != RUN_SCHEMA {
        result.gaps.push(gap(
            &manifest_path,
            1,
            format!(
                "unknown schema {:?}, expected {RUN_SCHEMA:?}",
                manifest.schema
            ),
        ));
        return result;
    }
    if run_dir.file_name().and_then(|name| name.to_str()) != Some(manifest.run_id.as_str()) {
        result.gaps.push(gap(
            &manifest_path,
            1,
            "manifest run_id does not match run directory",
        ));
    }
    if !matches!(
        manifest.job.as_str(),
        "work" | "review" | "consult" | "arena"
    ) {
        result.gaps.push(gap(
            &manifest_path,
            1,
            format!("unknown job {:?}", manifest.job),
        ));
    }
    if !matches!(
        manifest.lifecycle.as_str(),
        "started" | "running" | "finished"
    ) {
        result.gaps.push(gap(
            &manifest_path,
            1,
            format!("unknown lifecycle {:?}", manifest.lifecycle),
        ));
    }
    if manifest
        .approved_profiles
        .profiles
        .iter()
        .any(|profile| profile.trim().is_empty())
    {
        result.gaps.push(gap(
            &manifest_path,
            1,
            "approved profile IDs must not be empty",
        ));
    }
    if !manifest.limits.is_object() {
        result.gaps.push(gap(&manifest_path, 1, "limits must be an object"));
    }

    let target = target_ref(&manifest.target);
    result.run = Some(ConductorRun {
        id: manifest.run_id.clone(),
        job: manifest.job.clone(),
        target,
        started_at: manifest.created_at.clone(),
        completed_at: (manifest.lifecycle == "finished").then_some(manifest.updated_at.clone()),
        outcome: manifest.outcome.clone(),
        verifier_ref: manifest
            .verifier
            .mechanical
            .clone()
            .or_else(|| manifest.verifier.qualitative.clone()),
    });

    let mut manifest_artifacts = Vec::new();
    if let Some(artifact) = manifest.bursar_roster_artifact.as_ref() {
        manifest_artifacts.push(("roster".to_string(), artifact));
    }
    for artifact in &manifest.artifacts {
        manifest_artifacts.push((artifact_kind(&artifact.path), artifact));
    }
    for (kind, artifact) in manifest_artifacts {
        if validate_artifact(run_dir, &manifest_path, artifact, &mut result.gaps) {
            result.artifacts.push(ConductorArtifact {
                id: artifact_id(&manifest.run_id, None, &kind, artifact),
                attempt_id: None,
                kind,
                path: artifact.path.clone(),
                content_hash: artifact.sha256.clone(),
            });
        }
    }

    let events_path = run_dir.join("events.jsonl");
    let bytes = match fs::read(&events_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            result
                .gaps
                .push(gap(&events_path, 1, format!("cannot read events: {error}")));
            return result;
        }
    };
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(error) => {
            result.gaps.push(gap(
                &events_path,
                1,
                format!("events are not UTF-8: {error}"),
            ));
            return result;
        }
    };
    let mut events = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line_number = index as u64 + 1;
        let value: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(error) => {
                result.gaps.push(gap(
                    &events_path,
                    line_number,
                    format!("malformed event: {error}"),
                ));
                continue;
            }
        };
        if value.get("schema").and_then(Value::as_str) != Some(EVENT_SCHEMA) {
            result.gaps.push(gap(
                &events_path,
                line_number,
                format!("unknown event schema, expected {EVENT_SCHEMA:?}"),
            ));
            continue;
        }
        let event: RunEvent = match serde_json::from_value(value) {
            Ok(event) => event,
            Err(error) => {
                result.gaps.push(gap(
                    &events_path,
                    line_number,
                    format!("invalid event: {error}"),
                ));
                continue;
            }
        };
        let expected_seq = line_number;
        if event.seq != expected_seq {
            result.gaps.push(gap(
                &events_path,
                line_number,
                format!(
                    "event sequence gap: expected {expected_seq}, found {}",
                    event.seq
                ),
            ));
        }
        if event.event_id != format!("{}-{expected_seq:06}", event.run_id) {
            result.gaps.push(gap(
                &events_path,
                line_number,
                "event_id does not match run_id and sequence",
            ));
        }
        if !matches!(
            event.kind.as_str(),
            "run_started"
                | "attempt_started"
                | "attempt_finished"
                | "verify_finished"
                | "review_finished"
                | "run_finished"
                | "coverage_gap"
        ) {
            result.gaps.push(gap(
                &events_path,
                line_number,
                format!("unknown event kind {:?}", event.kind),
            ));
        }
        if event.run_id != manifest.run_id
            || event.job != manifest.job
            || target_ref(&event.target) != target_ref(&manifest.target)
        {
            result.gaps.push(gap(
                &events_path,
                line_number,
                "event identity does not match manifest",
            ));
        }
        let mut event = event;
        event.artifact_refs.retain(|artifact| {
            validate_artifact(run_dir, &events_path, artifact, &mut result.gaps)
        });
        events.push((event, line_number));
    }
    if events
        .first()
        .is_none_or(|(event, _)| event.kind != "run_started")
    {
        result
            .gaps
            .push(gap(&events_path, 1, "first event must be run_started"));
    }
    if manifest.lifecycle == "finished"
        && events
            .last()
            .is_none_or(|(event, _)| event.kind != "run_finished")
    {
        result.gaps.push(gap(
            &events_path,
            text.lines().count() as u64,
            "finished manifest is missing run_finished",
        ));
    }
    if events
        .last()
        .is_some_and(|(event, _)| event.kind == "run_finished")
        && manifest.outcome != events.last().and_then(|(event, _)| event.outcome.clone())
    {
        result.gaps.push(gap(
            &events_path,
            text.lines().count() as u64,
            "manifest outcome does not match run_finished",
        ));
    }
    derive_attempts(&manifest, &events, run_dir, &mut result);
    result
}

/// Discover run directories below a Conductor state root.
pub fn discover_run_dirs(root: &Path) -> io::Result<Vec<PathBuf>> {
    let root = if root.join("manifest.json").is_file() {
        root.to_path_buf()
    } else if root.join("runs").is_dir() {
        root.join("runs")
    } else {
        root.to_path_buf()
    };
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut runs = Vec::new();
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if path.is_dir() && path.join("manifest.json").is_file() {
            runs.push(path);
        }
    }
    runs.sort();
    Ok(runs)
}

/// Ingest one run directory into the rebuildable Hindsight store.
pub fn ingest_run(
    run_dir: &Path,
    store: &mut Store,
) -> Result<ConductorIngestReport, ConductorIngestError> {
    let parsed = parse_run_dir(run_dir);
    let manifest_path = run_dir.join("manifest.json");
    let manifest_bytes = fs::read(&manifest_path)
        .map_err(|error| ConductorIngestError::new(format!("read manifest: {error}")))?;
    let fingerprint = sha256_hex(&manifest_bytes);
    let path = manifest_path.display().to_string();
    let transaction = store
        .connection_mut()
        .transaction()
        .map_err(|error| ConductorIngestError::new(format!("begin conductor ingest: {error}")))?;
    transaction
        .execute(
            "INSERT INTO source_files (source, path, fingerprint, size_bytes, cursor, status, updated_at) VALUES ('conductor', ?1, ?2, ?3, ?3, 'indexed', 'conductor') ON CONFLICT(path) DO UPDATE SET fingerprint=excluded.fingerprint, size_bytes=excluded.size_bytes, cursor=excluded.cursor, status=excluded.status, updated_at=excluded.updated_at",
            params![path, fingerprint, manifest_bytes.len() as i64],
        )
        .map_err(|error| ConductorIngestError::new(format!("store conductor source: {error}")))?;
    let source_id: i64 = transaction
        .query_row(
            "SELECT id FROM source_files WHERE path = ?1",
            [&path],
            |row| row.get(0),
        )
        .map_err(|error| ConductorIngestError::new(format!("read conductor source: {error}")))?;
    let mut report = ConductorIngestReport::default();
    for item in &parsed.gaps {
        let id = format!(
            "conductor-gap-{}",
            sha256_hex(format!("{}:{}:{}", item.path, item.line, item.reason).as_bytes())
        );
        report.gaps_written += transaction
            .execute(
                "INSERT OR IGNORE INTO coverage_gaps (id, source_file_id, code, level, detail, raw_path, raw_line, observed_at) VALUES (?1, ?2, 'conductor-schema', 'err', ?3, ?4, ?5, 'conductor')",
                params![id, source_id, item.reason, item.path, item.line as i64],
            )?;
    }
    let Some(run) = parsed.run.as_ref() else {
        transaction.commit().map_err(|error| {
            ConductorIngestError::new(format!("commit conductor gaps: {error}"))
        })?;
        return Ok(report);
    };
    report.runs_written += transaction
        .execute(
            "INSERT OR IGNORE INTO runs (id, job_kind, target_ref, started_at, completed_at, outcome, verifier_ref) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![run.id, run.job, run.target, run.started_at, run.completed_at, run.outcome, run.verifier_ref],
        )?;
    transaction.execute(
        "UPDATE runs SET job_kind = ?2, target_ref = ?3, started_at = ?4, completed_at = ?5, outcome = ?6, verifier_ref = ?7 WHERE id = ?1",
        params![run.id, run.job, run.target, run.started_at, run.completed_at, run.outcome, run.verifier_ref],
    )?;
    for attempt in &parsed.attempts {
        report.attempts_written += transaction
            .execute(
                "INSERT OR IGNORE INTO attempts (id, run_id, profile_id, job_kind, task_tier, complexity, started_at, completed_at, outcome, verifier_ref, reviewer_ref, input_tokens, output_tokens, cost_usd) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![attempt.id, attempt.run_id, attempt.profile_id, attempt.job, attempt.task_tier, attempt.complexity, attempt.started_at, attempt.completed_at, attempt.outcome, attempt.verifier_ref, attempt.reviewer_ref, attempt.input_tokens, attempt.output_tokens, attempt.cost_usd],
            )?;
        transaction.execute(
            "UPDATE attempts SET profile_id = ?3, job_kind = ?4, task_tier = ?5, complexity = ?6, started_at = ?7, completed_at = ?8, outcome = ?9, verifier_ref = ?10, reviewer_ref = ?11, input_tokens = ?12, output_tokens = ?13, cost_usd = ?14 WHERE id = ?1 AND run_id = ?2",
            params![attempt.id, attempt.run_id, attempt.profile_id, attempt.job, attempt.task_tier, attempt.complexity, attempt.started_at, attempt.completed_at, attempt.outcome, attempt.verifier_ref, attempt.reviewer_ref, attempt.input_tokens, attempt.output_tokens, attempt.cost_usd],
        )?;
    }
    for artifact in &parsed.artifacts {
        report.artifacts_written += transaction
            .execute(
                "INSERT OR IGNORE INTO artifacts (id, attempt_id, kind, path, content_hash, created_at) VALUES (?1, ?2, ?3, ?4, ?5, 'conductor')",
                params![artifact.id, artifact.attempt_id, artifact.kind, artifact.path, artifact.content_hash],
            )?;
    }
    transaction
        .commit()
        .map_err(|error| ConductorIngestError::new(format!("commit conductor ingest: {error}")))?;
    Ok(report)
}

fn derive_attempts(
    manifest: &Manifest,
    events: &[(RunEvent, u64)],
    run_dir: &Path,
    result: &mut ConductorParseResult,
) {
    let mut builders = Vec::<AttemptBuilder>::new();
    let mut active = HashMap::<String, usize>::new();
    for (event, line) in events {
        let profile = event.profile_id.clone();
        if event.kind == "attempt_started" {
            let Some(profile_id) = profile.clone() else {
                result.gaps.push(gap(
                    &run_dir.join("events.jsonl"),
                    *line,
                    "attempt_started is missing profile_id",
                ));
                continue;
            };
            let id = format!("{}-attempt-{:03}", manifest.run_id, builders.len() + 1);
            builders.push(AttemptBuilder {
                attempt: ConductorAttempt {
                    id: id.clone(),
                    run_id: manifest.run_id.clone(),
                    profile_id: profile_id.clone(),
                    job: manifest.job.clone(),
                    started_at: event.ts.clone(),
                    completed_at: None,
                    outcome: event.outcome.clone(),
                    verifier_ref: None,
                    reviewer_ref: None,
                    input_tokens: event.usage.input_tokens,
                    output_tokens: event.usage.output_tokens,
                    cost_usd: event.usage.cost_usd.clone(),
                    task_tier: event.task_tier.clone(),
                    complexity: event.complexity.clone(),
                },
            });
            active.insert(profile_id, builders.len() - 1);
        } else if let Some(profile_id) = profile {
            let index = active
                .get(&profile_id)
                .copied()
                .or_else(|| builders.last().map(|_| builders.len() - 1));
            match event.kind.as_str() {
                "attempt_finished" => {
                    if let Some(index) = index {
                        builders[index].attempt.completed_at = Some(event.ts.clone());
                        builders[index].attempt.outcome = event.outcome.clone();
                        builders[index].attempt.input_tokens = event
                            .usage
                            .input_tokens
                            .or(builders[index].attempt.input_tokens);
                        builders[index].attempt.output_tokens = event
                            .usage
                            .output_tokens
                            .or(builders[index].attempt.output_tokens);
                        builders[index].attempt.cost_usd = event
                            .usage
                            .cost_usd
                            .clone()
                            .or_else(|| builders[index].attempt.cost_usd.clone());
                        active.remove(&profile_id);
                    }
                }
                "verify_finished" => {
                    if let Some(index) = index {
                        builders[index].attempt.verifier_ref = event.outcome.clone();
                    }
                }
                "review_finished" => {
                    if let Some(index) = index {
                        builders[index].attempt.reviewer_ref = event.outcome.clone();
                    }
                }
                _ => {}
            }
        } else if matches!(event.kind.as_str(), "verify_finished" | "review_finished") {
            if let Some(builder) = builders.last_mut() {
                if event.kind == "verify_finished" {
                    builder.attempt.verifier_ref = event.outcome.clone();
                } else {
                    builder.attempt.reviewer_ref = event.outcome.clone();
                }
            }
        }
        if let Some(profile_id) = event.profile_id.as_deref()
            && !manifest
                .approved_profiles
                .profiles
                .iter()
                .any(|profile| profile == profile_id)
        {
            result.gaps.push(gap(
                &run_dir.join("events.jsonl"),
                *line,
                format!("profile_id {profile_id:?} is not in approved_profiles"),
            ));
        }
        for artifact in &event.artifact_refs {
            if !result
                .artifacts
                .iter()
                .any(|item| item.path == artifact.path && item.content_hash == artifact.sha256)
            {
                let attempt_id = builders.last().map(|builder| builder.attempt.id.clone());
                let kind = artifact_kind(&artifact.path);
                result.artifacts.push(ConductorArtifact {
                    id: artifact_id(&manifest.run_id, attempt_id.as_deref(), &kind, artifact),
                    attempt_id,
                    kind,
                    path: artifact.path.clone(),
                    content_hash: artifact.sha256.clone(),
                });
            }
        }
    }
    result.attempts = builders
        .into_iter()
        .map(|builder| builder.attempt)
        .collect();
}

fn read_json<T: for<'a> Deserialize<'a>>(path: &Path, gaps: &mut Vec<ConductorGap>) -> Option<T> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            gaps.push(gap(path, 1, format!("cannot read: {error}")));
            return None;
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(value) => Some(value),
        Err(error) => {
            gaps.push(gap(path, 1, format!("malformed JSON: {error}")));
            None
        }
    }
}

fn validate_artifact(
    run_dir: &Path,
    contract_path: &Path,
    artifact: &ArtifactRef,
    gaps: &mut Vec<ConductorGap>,
) -> bool {
    if artifact.path.trim().is_empty() || !valid_sha256(&artifact.sha256) {
        gaps.push(gap(
            contract_path,
            1,
            "artifact has an empty path or malformed sha256",
        ));
        return false;
    }
    let relative = Path::new(&artifact.path);
    let local = relative == Path::new("approval.json")
        || relative.starts_with("attempts")
        || relative.starts_with("artifacts");
    if !local {
        return true;
    }
    if !safe_relative(relative) {
        gaps.push(gap(
            contract_path,
            1,
            format!("artifact path escapes run directory: {}", artifact.path),
        ));
        return false;
    }
    let path = run_dir.join(relative);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            gaps.push(gap(
                contract_path,
                1,
                format!("cannot read artifact {}: {error}", artifact.path),
            ));
            return false;
        }
    };
    let actual = sha256_hex(&bytes);
    if actual != artifact.sha256 {
        gaps.push(gap(
            contract_path,
            1,
            format!("artifact hash mismatch for {}", artifact.path),
        ));
        return false;
    }
    true
}

fn safe_relative(path: &Path) -> bool {
    path.components()
        .all(|component| matches!(component, Component::Normal(_)))
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn target_ref(target: &Target) -> String {
    target.bead.as_ref().map_or_else(
        || target.repo.clone(),
        |bead| format!("{}#{bead}", target.repo),
    )
}

fn artifact_kind(path: &str) -> String {
    let lower = path.to_ascii_lowercase();
    if lower.contains("stdout") {
        "stdout".to_string()
    } else if lower.contains("stderr") {
        "stderr".to_string()
    } else if lower.contains("verify") {
        "verifier".to_string()
    } else if lower.contains("review") || lower.contains("judge") {
        "reviewer".to_string()
    } else {
        "artifact".to_string()
    }
}

fn artifact_id(
    run_id: &str,
    attempt_id: Option<&str>,
    kind: &str,
    artifact: &ArtifactRef,
) -> String {
    format!(
        "conductor-artifact-{}",
        sha256_hex(
            format!(
                "{run_id}|{}|{kind}|{}|{}",
                attempt_id.unwrap_or_default(),
                artifact.path,
                artifact.sha256
            )
            .as_bytes(),
        )
    )
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn gap(path: &Path, line: u64, reason: impl Into<String>) -> ConductorGap {
    ConductorGap {
        path: path.display().to_string(),
        line,
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "hindsight-conductor-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("attempts")).expect("attempts");
        fs::create_dir_all(root.join("artifacts")).expect("artifacts");
        root
    }

    fn write_run(root: &Path, lifecycle: &str, outcome: Option<&str>) {
        let run_id = root.file_name().expect("run name").to_string_lossy();
        let manifest = serde_json::json!({
            "schema": RUN_SCHEMA,
            "run_id": run_id,
            "job": "work",
            "target": {"repo": "/repo", "bead": "hindsight-conductor-runs"},
            "created_at": "2026-07-16T00:00:00Z",
            "updated_at": "2026-07-16T00:01:00Z",
            "approved_profiles": {"profiles": ["profile-a"]},
            "limits": {},
            "verifier": {"mechanical": "cargo test conductor_source", "qualitative": "review"},
            "artifacts": [],
            "lifecycle": lifecycle,
            "outcome": outcome
        });
        let target = serde_json::json!({"repo": "/repo", "bead": "hindsight-conductor-runs"});
        let event =
            |seq: u64, kind: &str, profile_id: Option<&str>, event_outcome: Option<&str>| {
                serde_json::json!({
                    "schema": EVENT_SCHEMA,
                    "event_id": format!("{run_id}-{seq:06}"),
                    "run_id": run_id,
                    "seq": seq,
                    "ts": format!("2026-07-16T00:00:{seq:02}Z"),
                    "kind": kind,
                    "job": "work",
                    "profile_id": profile_id,
                    "target": target,
                    "artifact_refs": [],
                    "outcome": event_outcome
                })
            };
        let mut events = vec![
            event(1, "run_started", None, Some("started")),
            event(2, "attempt_started", Some("profile-a"), Some("running")),
            event(3, "attempt_finished", Some("profile-a"), Some("passed")),
        ];
        if let Some(outcome) = outcome {
            events.push(event(4, "run_finished", None, Some(outcome)));
        }
        fs::write(
            root.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        fs::write(
            root.join("events.jsonl"),
            events
                .into_iter()
                .map(|event| serde_json::to_string(&event).unwrap() + "\n")
                .collect::<String>(),
        )
        .unwrap();
    }

    #[test]
    fn conductor_source_parses_complete_interrupted_resumed_and_failed_runs() {
        for (label, lifecycle, outcome) in [
            ("complete", "finished", Some("passed")),
            ("interrupted", "running", None),
            ("resumed", "finished", Some("resumed")),
            ("failed", "finished", Some("failed")),
        ] {
            let root = temp(label);
            write_run(&root, lifecycle, outcome);
            let result = parse_run_dir(&root);
            assert_eq!(result.run.as_ref().expect("run").job, "work");
            assert_eq!(result.attempts.len(), 1);
            assert_eq!(result.attempts[0].profile_id, "profile-a");
            assert!(result.gaps.is_empty(), "{label}: {:?}", result.gaps);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn conductor_source_ingest_is_idempotent_and_keeps_scorecard_dimensions() {
        let root = temp("ingest");
        write_run(&root, "finished", Some("passed"));
        let db = root.join("hindsight.sqlite3");
        let mut store = Store::open(&db).unwrap();
        let first = ingest_run(&root, &mut store).unwrap();
        let second = ingest_run(&root, &mut store).unwrap();
        assert_eq!(first.runs_written, 1);
        assert_eq!(second, ConductorIngestReport::default());
        let conn = rusqlite::Connection::open(&db).unwrap();
        let row: (String, String, String) = conn
            .query_row(
                "SELECT r.job_kind, a.profile_id, a.outcome FROM runs r JOIN attempts a ON a.run_id=r.id",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(row.0, "work");
        assert_eq!(row.1, "profile-a");
        assert_eq!(row.2, "passed");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn conductor_source_surfaces_schema_sequence_and_hash_gaps() {
        let root = temp("invalid");
        write_run(&root, "finished", Some("passed"));
        let mut manifest: Value =
            serde_json::from_slice(&fs::read(root.join("manifest.json")).unwrap()).unwrap();
        manifest["schema"] = Value::String("conductor/run@2".to_string());
        fs::write(
            root.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let result = parse_run_dir(&root);
        assert!(
            result
                .gaps
                .iter()
                .any(|gap| gap.reason.contains("unknown schema"))
        );

        write_run(&root, "finished", Some("passed"));
        let mut lines = fs::read_to_string(root.join("events.jsonl"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>();
        lines[1] = lines[1].replace("\"seq\":2", "\"seq\":4");
        fs::write(root.join("events.jsonl"), lines.join("\n") + "\n").unwrap();
        let result = parse_run_dir(&root);
        assert!(
            result
                .gaps
                .iter()
                .any(|gap| gap.reason.contains("sequence gap"))
        );

        write_run(&root, "finished", Some("passed"));
        let bytes = b"prompt-like artifact";
        let hash = sha256_hex(bytes);
        fs::write(root.join("artifacts/prompt.txt"), bytes).unwrap();
        let mut manifest: Value =
            serde_json::from_slice(&fs::read(root.join("manifest.json")).unwrap()).unwrap();
        manifest["artifacts"] = serde_json::json!([{"path":"artifacts/prompt.txt","sha256":format!("{}0", &hash[..63])}]);
        fs::write(
            root.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let result = parse_run_dir(&root);
        assert!(
            result
                .gaps
                .iter()
                .any(|gap| gap.reason.contains("hash mismatch"))
        );
        assert!(
            result
                .artifacts
                .iter()
                .all(|artifact| !artifact.path.contains("prompt"))
        );
        fs::remove_dir_all(root).unwrap();
    }
}

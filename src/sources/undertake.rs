//! Undertake `run@2` manifests and `event@2` run logs.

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

const RUN_SCHEMA: &str = "undertake/run@2";
const EVENT_SCHEMA: &str = "undertake/event@2";

/// A validation gap found while reading an Undertake run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndertakeGap {
    /// The manifest or event file containing the gap.
    pub path: String,
    /// One-based line number; manifest-level gaps use line one.
    pub line: u64,
    /// Fail-closed validation detail.
    pub reason: String,
}

/// A normalized Undertake run suitable for scorecard queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndertakeRun {
    /// Stable Undertake run ID.
    pub id: String,
    /// Closed Undertake job kind.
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
pub struct UndertakeAttempt {
    /// Stable derived attempt ID.
    pub id: String,
    /// Owning run ID.
    pub run_id: String,
    /// Opaque Musterroll profile ID.
    pub profile_id: String,
    /// Provider identity from typed Undertake execution evidence.
    pub provider: Option<String>,
    /// Harness identity resolved from the copied Musterroll roster.
    pub harness: Option<String>,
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
    /// Optional scorecard input tokens; absent from basic attempt events.
    pub input_tokens: Option<i64>,
    /// Optional scorecard output tokens; absent from basic attempt events.
    pub output_tokens: Option<i64>,
    /// Optional scorecard cost; absent from basic attempt events.
    pub cost_usd: Option<String>,
    /// Optional task tier dimension.
    pub task_tier: Option<String>,
    /// Optional task complexity dimension.
    pub complexity: Option<String>,
}

/// An artifact identity; content is never copied into the derived store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndertakeArtifact {
    /// Stable derived artifact row ID.
    pub id: String,
    /// Optional owning attempt.
    pub attempt_id: Option<String>,
    /// Redacted artifact category.
    pub kind: String,
    /// Canonical relative or external path from the contract.
    pub path: String,
    /// SHA-256 identity supplied by Undertake.
    pub content_hash: String,
}

/// Parsed run data and all visible validation gaps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UndertakeParseResult {
    /// Validated run, if the manifest was structurally usable.
    pub run: Option<UndertakeRun>,
    /// Derived attempts from the event stream.
    pub attempts: Vec<UndertakeAttempt>,
    /// Valid artifact identities from the manifest and event stream.
    pub artifacts: Vec<UndertakeArtifact>,
    /// Schema, sequence, identity, and hash gaps.
    pub gaps: Vec<UndertakeGap>,
}

/// Counts written by one Undertake run ingestion.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UndertakeIngestReport {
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
pub struct UndertakeIngestError {
    message: String,
}

impl UndertakeIngestError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for UndertakeIngestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for UndertakeIngestError {}

impl From<rusqlite::Error> for UndertakeIngestError {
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
    details: Value,
    created_at: String,
    updated_at: String,
    approved_profiles: ProfileEnvelope,
    limits: Value,
    musterroll_roster_artifact: Option<ArtifactRef>,
    roster_snapshot: Option<ArtifactRef>,
    roster_policy_sha256: Option<String>,
    verifier: Verifier,
    #[serde(default)]
    artifacts: Vec<ArtifactRef>,
    lifecycle: String,
    outcome: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct RosterSnapshot {
    #[serde(default)]
    profiles: Vec<RosterProfile>,
}

#[derive(Debug, Clone, Deserialize)]
struct RosterProfile {
    profile_id: String,
    provider_id: String,
    harness: String,
}

#[derive(Debug, Clone, Deserialize)]
struct PlanExecution {
    profile_id: String,
    provider_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct PlanInvocation {
    role: String,
    stage: String,
    execution: PlanExecution,
    attempt: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum AttemptKey {
    Profile(String),
    Plan {
        role: String,
        stage: String,
        attempt: u64,
    },
}

struct AttemptIdentity<'a> {
    key: AttemptKey,
    profile_id: &'a str,
    provider: Option<&'a str>,
    harness: Option<&'a str>,
}

impl fmt::Display for AttemptKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Profile(profile_id) => write!(formatter, "profile_id {profile_id:?}"),
            Self::Plan {
                role,
                stage,
                attempt,
            } => write!(
                formatter,
                "plan invocation role {role:?}, stage {stage:?}, attempt {attempt}"
            ),
        }
    }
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
    plan_invocation: Option<PlanInvocation>,
}

struct AttemptBuilder {
    attempt: UndertakeAttempt,
}

/// Parse one `<run-dir>` containing `manifest.json` and `events.jsonl`.
#[allow(clippy::too_many_lines)]
#[must_use]
pub fn parse_run_dir(run_dir: &Path) -> UndertakeParseResult {
    let manifest_path = run_dir.join("manifest.json");
    let mut result = UndertakeParseResult::default();
    let Some(manifest) = read_json::<Manifest>(&manifest_path, &mut result.gaps) else {
        return result;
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
        "work" | "review" | "consult" | "plan"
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
        result
            .gaps
            .push(gap(&manifest_path, 1, "limits must be an object"));
    }
    if manifest.details.get("job").and_then(Value::as_str) != Some(manifest.job.as_str()) {
        result.gaps.push(gap(
            &manifest_path,
            1,
            "details job does not match manifest job",
        ));
    }
    if manifest
        .roster_policy_sha256
        .as_deref()
        .is_none_or(|hash| !valid_sha256(hash))
    {
        result.gaps.push(gap(
            &manifest_path,
            1,
            "manifest is missing a valid roster_policy_sha256",
        ));
    }
    validate_target(&manifest.target, &manifest_path, 1, &mut result.gaps);
    if manifest.lifecycle == "finished" && manifest.outcome.as_deref().is_none_or(str::is_empty) {
        result.gaps.push(gap(
            &manifest_path,
            1,
            "finished manifest is missing outcome",
        ));
    }
    if manifest.lifecycle != "finished" && manifest.outcome.is_some() {
        result.gaps.push(gap(
            &manifest_path,
            1,
            "non-terminal manifest has an outcome",
        ));
    }

    let target = target_ref(&manifest.target);
    result.run = Some(UndertakeRun {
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
    if let Some(artifact) = manifest.musterroll_roster_artifact.as_ref() {
        manifest_artifacts.push(("roster-source".to_string(), artifact));
    }
    if let Some(artifact) = manifest.roster_snapshot.as_ref() {
        manifest_artifacts.push(("roster".to_string(), artifact));
    } else {
        result.gaps.push(gap(
            &manifest_path,
            1,
            "manifest is missing the copied roster snapshot",
        ));
    }
    for artifact in &manifest.artifacts {
        manifest_artifacts.push((artifact_kind(&artifact.path), artifact));
    }
    for (kind, artifact) in manifest_artifacts {
        if validate_artifact(run_dir, &manifest_path, artifact, &mut result.gaps) {
            result.artifacts.push(UndertakeArtifact {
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
        validate_target(&event.target, &events_path, line_number, &mut result.gaps);
        if matches!(event.kind.as_str(), "verify_finished" | "review_finished")
            && event.outcome.as_deref().is_none_or(str::is_empty)
        {
            result.gaps.push(gap(
                &events_path,
                line_number,
                format!("{} is missing outcome", event.kind),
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
    if let Some((event, line)) = events.last()
        && event.kind == "run_finished"
        && event.outcome.as_deref().is_none_or(str::is_empty)
    {
        result
            .gaps
            .push(gap(&events_path, *line, "run_finished is missing outcome"));
    }
    let roster = manifest
        .roster_snapshot
        .as_ref()
        .and_then(|artifact| {
            read_json::<RosterSnapshot>(&run_dir.join(&artifact.path), &mut result.gaps)
        })
        .unwrap_or_default();
    derive_attempts(&manifest, &events, &roster, run_dir, &mut result);
    result
}

/// Discover run directories below an Undertake state root.
pub fn discover_run_dirs(root: &Path) -> io::Result<Vec<PathBuf>> {
    let root = if root.join("manifest.json").is_file() {
        root.to_path_buf()
    } else {
        root.join("runs-v2")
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

/// Ingest one run directory into the rebuildable Afterfact store.
pub fn ingest_run(
    run_dir: &Path,
    store: &mut Store,
) -> Result<UndertakeIngestReport, UndertakeIngestError> {
    let parsed = parse_run_dir(run_dir);
    let manifest_path = run_dir.join("manifest.json");
    let manifest_bytes = fs::read(&manifest_path)
        .map_err(|error| UndertakeIngestError::new(format!("read manifest: {error}")))?;
    let fingerprint = sha256_hex(&manifest_bytes);
    let path = manifest_path.display().to_string();
    let transaction = store
        .connection_mut()
        .transaction()
        .map_err(|error| UndertakeIngestError::new(format!("begin Undertake ingest: {error}")))?;
    transaction
        .execute(
            "INSERT INTO source_files (source, path, fingerprint, size_bytes, cursor, status, updated_at) VALUES ('undertake', ?1, ?2, ?3, ?3, 'indexed', 'undertake') ON CONFLICT(path) DO UPDATE SET fingerprint=excluded.fingerprint, size_bytes=excluded.size_bytes, cursor=excluded.cursor, status=excluded.status, updated_at=excluded.updated_at",
            params![
                path,
                fingerprint,
                i64::try_from(manifest_bytes.len()).unwrap_or(i64::MAX)
            ],
        )
        .map_err(|error| UndertakeIngestError::new(format!("store Undertake source: {error}")))?;
    let source_id: i64 = transaction
        .query_row(
            "SELECT id FROM source_files WHERE path = ?1",
            [&path],
            |row| row.get(0),
        )
        .map_err(|error| UndertakeIngestError::new(format!("read Undertake source: {error}")))?;
    let mut report = UndertakeIngestReport::default();
    for item in &parsed.gaps {
        let id = format!(
            "undertake-gap-{}",
            sha256_hex(format!("{}:{}:{}", item.path, item.line, item.reason).as_bytes())
        );
        report.gaps_written += transaction
            .execute(
                "INSERT OR IGNORE INTO coverage_gaps (id, source_file_id, code, level, detail, raw_path, raw_line, observed_at) VALUES (?1, ?2, 'undertake-schema', 'err', ?3, ?4, ?5, 'undertake')",
                params![
                    id,
                    source_id,
                    item.reason,
                    item.path,
                    i64::try_from(item.line).unwrap_or(i64::MAX)
                ],
            )?;
    }
    let Some(run) = parsed.run.as_ref() else {
        transaction.commit().map_err(|error| {
            UndertakeIngestError::new(format!("commit Undertake gaps: {error}"))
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
                "INSERT OR IGNORE INTO attempts (id, run_id, profile_id, provider, harness, job_kind, task_tier, complexity, started_at, completed_at, outcome, verifier_ref, reviewer_ref, input_tokens, output_tokens, cost_usd) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                params![attempt.id, attempt.run_id, attempt.profile_id, attempt.provider, attempt.harness, attempt.job, attempt.task_tier, attempt.complexity, attempt.started_at, attempt.completed_at, attempt.outcome, attempt.verifier_ref, attempt.reviewer_ref, attempt.input_tokens, attempt.output_tokens, attempt.cost_usd],
            )?;
        transaction.execute(
            "UPDATE attempts SET profile_id = ?3, provider = ?4, harness = ?5, job_kind = ?6, task_tier = ?7, complexity = ?8, started_at = ?9, completed_at = ?10, outcome = ?11, verifier_ref = ?12, reviewer_ref = ?13, input_tokens = ?14, output_tokens = ?15, cost_usd = ?16 WHERE id = ?1 AND run_id = ?2",
            params![attempt.id, attempt.run_id, attempt.profile_id, attempt.provider, attempt.harness, attempt.job, attempt.task_tier, attempt.complexity, attempt.started_at, attempt.completed_at, attempt.outcome, attempt.verifier_ref, attempt.reviewer_ref, attempt.input_tokens, attempt.output_tokens, attempt.cost_usd],
        )?;
    }
    for artifact in &parsed.artifacts {
        report.artifacts_written += transaction
            .execute(
                "INSERT OR IGNORE INTO artifacts (id, attempt_id, kind, path, content_hash, created_at) VALUES (?1, ?2, ?3, ?4, ?5, 'undertake')",
                params![artifact.id, artifact.attempt_id, artifact.kind, artifact.path, artifact.content_hash],
            )?;
    }
    transaction
        .commit()
        .map_err(|error| UndertakeIngestError::new(format!("commit Undertake ingest: {error}")))?;
    Ok(report)
}

#[allow(clippy::too_many_lines)]
fn derive_attempts(
    manifest: &Manifest,
    events: &[(RunEvent, u64)],
    roster: &RosterSnapshot,
    run_dir: &Path,
    result: &mut UndertakeParseResult,
) {
    let mut builders = Vec::<AttemptBuilder>::new();
    let mut active = HashMap::<AttemptKey, usize>::new();
    for (event, line) in events {
        let mut artifact_attempt = None;
        let attempt_identity =
            if matches!(event.kind.as_str(), "attempt_started" | "attempt_finished") {
                match event_attempt_identity(event, roster) {
                    Ok(identity) => identity,
                    Err(reason) => {
                        result
                            .gaps
                            .push(gap(&run_dir.join("events.jsonl"), *line, reason));
                        None
                    }
                }
            } else {
                None
            };
        let attempt_profile = attempt_identity
            .as_ref()
            .map(|identity| identity.profile_id);

        if event.kind == "attempt_started" {
            if let Some(identity) = attempt_identity.as_ref() {
                if active.contains_key(&identity.key) {
                    result.gaps.push(gap(
                        &run_dir.join("events.jsonl"),
                        *line,
                        format!("attempt_started repeats active {}", identity.key),
                    ));
                }
                let id = format!("{}-attempt-{:03}", manifest.run_id, builders.len() + 1);
                builders.push(AttemptBuilder {
                    attempt: UndertakeAttempt {
                        id: id.clone(),
                        run_id: manifest.run_id.clone(),
                        profile_id: identity.profile_id.to_string(),
                        provider: identity.provider.map(str::to_string),
                        harness: identity.harness.map(str::to_string),
                        job: manifest.job.clone(),
                        started_at: event.ts.clone(),
                        completed_at: None,
                        outcome: event.outcome.clone(),
                        verifier_ref: None,
                        reviewer_ref: None,
                        input_tokens: None,
                        output_tokens: None,
                        cost_usd: None,
                        task_tier: None,
                        complexity: None,
                    },
                });
                active.insert(identity.key.clone(), builders.len() - 1);
                artifact_attempt = builders.last().map(|builder| builder.attempt.id.clone());
            }
        } else if event.kind == "attempt_finished" {
            if let Some(identity) = attempt_identity.as_ref() {
                if let Some(index) = active.get(&identity.key).copied() {
                    artifact_attempt = Some(builders[index].attempt.id.clone());
                    builders[index].attempt.completed_at = Some(event.ts.clone());
                    builders[index].attempt.outcome.clone_from(&event.outcome);
                    active.remove(&identity.key);
                } else {
                    result.gaps.push(gap(
                        &run_dir.join("events.jsonl"),
                        *line,
                        format!("attempt_finished has no active {}", identity.key),
                    ));
                }
            }
        } else if matches!(event.kind.as_str(), "verify_finished" | "review_finished") {
            let profile_id = event.profile_id.as_deref();
            let active_index = profile_id.and_then(|profile_id| {
                active
                    .values()
                    .copied()
                    .find(|index| builders[*index].attempt.profile_id.as_str() == profile_id)
            });
            let index = if event.kind == "verify_finished" {
                active_index.or_else(|| latest_attempt(&builders, profile_id))
            } else {
                active_index
                    .or_else(|| latest_attempt(&builders, profile_id))
                    .or_else(|| latest_attempt(&builders, None))
            };
            if let Some(index) = index {
                artifact_attempt = Some(builders[index].attempt.id.clone());
                if event.kind == "verify_finished" {
                    builders[index]
                        .attempt
                        .verifier_ref
                        .clone_from(&event.outcome);
                } else {
                    builders[index]
                        .attempt
                        .reviewer_ref
                        .clone_from(&event.outcome);
                }
            } else {
                let reason = if event.kind == "verify_finished" {
                    profile_id.map_or_else(
                        || "verify_finished has no attempt".to_string(),
                        |profile_id| {
                            format!("verify_finished has no attempt for profile_id {profile_id:?}")
                        },
                    )
                } else {
                    "review_finished has no attempt".to_string()
                };
                result
                    .gaps
                    .push(gap(&run_dir.join("events.jsonl"), *line, reason));
            }
        }
        if let Some(profile_id) = attempt_profile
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
                let attempt_id = artifact_attempt.clone();
                let kind = artifact_kind(&artifact.path);
                result.artifacts.push(UndertakeArtifact {
                    id: artifact_id(&manifest.run_id, attempt_id.as_deref(), &kind, artifact),
                    attempt_id,
                    kind,
                    path: artifact.path.clone(),
                    content_hash: artifact.sha256.clone(),
                });
            }
        }
    }
    if manifest.lifecycle == "finished" && !active.is_empty() {
        result.gaps.push(gap(
            &run_dir.join("events.jsonl"),
            events.last().map_or(1, |(_, line)| *line),
            "finished run has an incomplete attempt",
        ));
    }
    result.attempts = builders
        .into_iter()
        .map(|builder| builder.attempt)
        .collect();
}

fn event_attempt_identity<'a>(
    event: &'a RunEvent,
    roster: &'a RosterSnapshot,
) -> Result<Option<AttemptIdentity<'a>>, String> {
    if event.job != "plan" {
        let profile_id = event
            .profile_id
            .as_deref()
            .ok_or_else(|| format!("{} is missing profile_id", event.kind))?;
        return Ok(Some(AttemptIdentity {
            key: AttemptKey::Profile(profile_id.to_string()),
            profile_id,
            provider: None,
            harness: None,
        }));
    }

    if let Some(invocation) = event.plan_invocation.as_ref() {
        let profile_id = invocation.execution.profile_id.as_str();
        let provider_id = invocation
            .execution
            .provider_id
            .as_deref()
            .filter(|provider_id| !provider_id.trim().is_empty())
            .ok_or_else(|| {
                format!(
                    "{} plan_invocation execution is missing provider_id",
                    event.kind
                )
            })?;
        if invocation.role.trim().is_empty()
            || invocation.stage.trim().is_empty()
            || invocation.attempt == 0
            || profile_id.trim().is_empty()
        {
            return Err(format!(
                "{} has incomplete plan_invocation identity",
                event.kind
            ));
        }
        if event
            .profile_id
            .as_deref()
            .is_some_and(|outer_profile| outer_profile != profile_id)
        {
            return Err(format!(
                "{} profile_id does not match plan_invocation execution",
                event.kind
            ));
        }
        let roster_profile = roster
            .profiles
            .iter()
            .find(|profile| profile.profile_id == profile_id)
            .ok_or_else(|| {
                format!(
                    "{} plan_invocation profile_id {profile_id:?} is missing from copied roster",
                    event.kind
                )
            })?;
        if roster_profile.provider_id != provider_id {
            return Err(format!(
                "{} plan_invocation provider_id {provider_id:?} does not match copied roster provider_id {:?}",
                event.kind, roster_profile.provider_id
            ));
        }
        if roster_profile.harness.trim().is_empty() {
            return Err(format!(
                "{} copied roster profile {profile_id:?} is missing harness",
                event.kind
            ));
        }
        return Ok(Some(AttemptIdentity {
            key: AttemptKey::Plan {
                role: invocation.role.clone(),
                stage: invocation.stage.clone(),
                attempt: invocation.attempt,
            },
            profile_id,
            provider: Some(provider_id),
            harness: Some(roster_profile.harness.as_str()),
        }));
    }

    if matches!(
        (event.kind.as_str(), event.outcome.as_deref()),
        ("attempt_started", Some("planner_authoring"))
            | ("attempt_finished", Some("plan_document_ready"))
    ) {
        Ok(None)
    } else {
        Err(format!(
            "{} is missing plan_invocation identity",
            event.kind
        ))
    }
}

fn latest_attempt(builders: &[AttemptBuilder], profile_id: Option<&str>) -> Option<usize> {
    builders
        .iter()
        .enumerate()
        .rev()
        .find(|(_, builder)| profile_id.is_none_or(|profile| builder.attempt.profile_id == profile))
        .map(|(index, _)| index)
}

fn validate_target(target: &Target, path: &Path, line: u64, gaps: &mut Vec<UndertakeGap>) {
    if target.repo.trim().is_empty() {
        gaps.push(gap(path, line, "target repo must not be empty"));
    }
    if target
        .bead
        .as_deref()
        .is_some_and(|bead| bead.trim().is_empty())
    {
        gaps.push(gap(path, line, "target bead must not be empty"));
    }
}

fn read_json<T: for<'a> Deserialize<'a>>(path: &Path, gaps: &mut Vec<UndertakeGap>) -> Option<T> {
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
    gaps: &mut Vec<UndertakeGap>,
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
        "undertake-artifact-{}",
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

fn gap(path: &Path, line: u64, reason: impl Into<String>) -> UndertakeGap {
    UndertakeGap {
        path: path.display().to_string(),
        line,
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "afterfact-undertake-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("attempts")).expect("attempts");
        fs::create_dir_all(root.join("artifacts")).expect("artifacts");
        root
    }

    fn fixture_run(run_id: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/undertake/runs-v2")
            .join(run_id)
    }

    fn copy_dir(source: &Path, destination: &Path) {
        fs::create_dir_all(destination).unwrap();
        for entry in fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            let source = entry.path();
            let destination = destination.join(entry.file_name());
            if source.is_dir() {
                copy_dir(&source, &destination);
            } else {
                fs::copy(source, destination).unwrap();
            }
        }
    }

    fn copied_fixture(run_id: &str, label: &str) -> (PathBuf, PathBuf) {
        let parent = temp(label);
        let root = parent.join(run_id);
        copy_dir(&fixture_run(run_id), &root);
        (parent, root)
    }
    fn update_event(root: &Path, index: usize, update: impl FnOnce(&mut Value)) {
        let events_path = root.join("events.jsonl");
        let mut lines = fs::read_to_string(&events_path)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let mut event: Value = serde_json::from_str(&lines[index]).unwrap();
        update(&mut event);
        lines[index] = serde_json::to_string(&event).unwrap();
        fs::write(events_path, lines.join("\n") + "\n").unwrap();
    }

    #[test]
    fn plan_wrapper_lifecycle_events_do_not_create_schema_gaps() {
        let result = parse_run_dir(&fixture_run("plan-wrapper-lifecycle"));

        assert!(result.gaps.is_empty(), "{:?}", result.gaps);
    }

    #[test]
    fn plan_wrapper_lifecycle_materializes_only_model_invocations() {
        let result = parse_run_dir(&fixture_run("plan-wrapper-lifecycle"));
        let profiles = result
            .attempts
            .iter()
            .map(|attempt| attempt.profile_id.as_str())
            .collect::<Vec<_>>();

        assert_eq!(
            profiles,
            [
                "anthropic--omp--claude-opus-4-8--max",
                "ollama-cloud--omp--glm-5.2--max",
                "openai-codex--omp--gpt-5.6-sol--xhigh",
            ]
        );
    }

    #[test]
    fn plan_invocation_ingest_persists_typed_provider_and_roster_harness() {
        let root = fixture_run("plan-wrapper-lifecycle");
        let db = temp("plan-invocation-identity").join("afterfact.sqlite3");
        let mut store = Store::open(&db).unwrap();
        ingest_run(&root, &mut store).unwrap();
        let identities = {
            let mut statement = store
                .connection_mut()
                .prepare(
                    "SELECT provider, harness FROM attempts \
                     WHERE run_id = 'plan-wrapper-lifecycle' ORDER BY started_at",
                )
                .unwrap();
            statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };

        assert_eq!(
            identities,
            [
                ("anthropic".to_string(), "omp".to_string()),
                ("ollama-cloud".to_string(), "omp".to_string()),
                ("openai-codex".to_string(), "omp".to_string()),
            ]
        );
        fs::remove_file(db).unwrap();
    }

    #[test]
    fn plan_source_rejects_invocation_missing_provider_identity() {
        let (parent, root) =
            copied_fixture("plan-wrapper-lifecycle", "missing-plan-provider-identity");
        update_event(&root, 2, |event| {
            event["plan_invocation"]["execution"]
                .as_object_mut()
                .unwrap()
                .remove("provider_id");
        });

        let result = parse_run_dir(&root);

        assert!(
            result
                .gaps
                .iter()
                .any(|gap| gap.reason.contains("provider_id")),
            "{:?}",
            result.gaps
        );
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn plan_source_rejects_invocation_provider_mismatched_with_roster() {
        let (parent, root) = copied_fixture(
            "plan-wrapper-lifecycle",
            "mismatched-plan-provider-identity",
        );
        update_event(&root, 2, |event| {
            event["plan_invocation"]["execution"]["provider_id"] =
                Value::String("wrong-provider".to_string());
        });

        let result = parse_run_dir(&root);

        assert!(
            result
                .gaps
                .iter()
                .any(|gap| gap.reason.contains("provider_id")),
            "{:?}",
            result.gaps
        );
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn plan_source_rejects_duplicate_active_model_invocation() {
        let (parent, root) = copied_fixture("plan-wrapper-lifecycle", "duplicate-plan-invocation");
        update_event(&root, 3, |event| {
            event["kind"] = Value::String("attempt_started".to_string());
            event["outcome"] = Value::String("started".to_string());
        });

        let result = parse_run_dir(&root);

        assert!(
            result
                .gaps
                .iter()
                .any(|gap| gap.reason.contains("repeats active")),
            "{:?}",
            result.gaps
        );
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn plan_source_rejects_model_invocation_missing_identity() {
        let (parent, root) =
            copied_fixture("plan-wrapper-lifecycle", "missing-plan-invocation-identity");
        update_event(&root, 2, |event| {
            event.as_object_mut().unwrap().remove("profile_id");
            event.as_object_mut().unwrap().remove("plan_invocation");
        });

        let result = parse_run_dir(&root);

        assert!(
            result
                .gaps
                .iter()
                .any(|gap| gap.reason.contains("attempt_started is missing")),
            "{:?}",
            result.gaps
        );
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn undertake_source_parses_complete_interrupted_resumed_and_failed_runs() {
        for (label, expected_job, expected_outcome) in [
            ("complete-20260716", "work", Some("passed")),
            ("interrupted-20260716", "consult", None),
            ("resumed-20260716", "review", Some("passed")),
            ("failed-20260716", "review", Some("failed")),
        ] {
            let root = fixture_run(label);
            let result = parse_run_dir(&root);
            assert_eq!(result.run.as_ref().expect("run").job, expected_job);
            assert_eq!(
                result.run.as_ref().and_then(|run| run.outcome.as_deref()),
                expected_outcome
            );
            assert!(!result.attempts.is_empty());
            assert!(result.gaps.is_empty(), "{label}: {:?}", result.gaps);
        }
        let invalid = parse_run_dir(&fixture_run("schema-invalid-20260716"));
        assert!(invalid.run.is_none());
        assert!(
            invalid
                .gaps
                .iter()
                .any(|gap| gap.reason.contains("unknown schema"))
        );

        let complete = parse_run_dir(&fixture_run("complete-20260716"));
        let attempt = complete.attempts.first().expect("complete attempt");
        assert_eq!(attempt.verifier_ref.as_deref(), Some("passed"));
        assert_eq!(attempt.input_tokens, None);
        assert_eq!(attempt.task_tier, None);
    }

    #[test]
    fn undertake_source_matches_post_attempt_verifier_and_external_reviewer_profiles() {
        let (parent, root) = copied_fixture("resumed-20260716", "real-event-profiles");
        let mut lines = fs::read_to_string(root.join("events.jsonl"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let verify = lines[5]
            .replace(
                "\"kind\":\"review_finished\"",
                "\"kind\":\"verify_finished\"",
            )
            .replace("\"profile_id\":null", "\"profile_id\":\"profile-b\"")
            .replace("\"outcome\":\"accepted\"", "\"outcome\":\"passed\"");
        let review = lines[6]
            .replace("\"kind\":\"run_finished\"", "\"kind\":\"review_finished\"")
            .replace(
                "\"profile_id\":null",
                "\"profile_id\":\"independent-reviewer\"",
            )
            .replace("\"outcome\":\"passed\"", "\"outcome\":\"valid\"");
        let finish = lines[6]
            .replace("000007", "000008")
            .replace("\"seq\":7", "\"seq\":8");
        lines.truncate(5);
        lines.extend([verify, review, finish]);
        fs::write(root.join("events.jsonl"), lines.join("\n") + "\n").unwrap();

        let result = parse_run_dir(&root);
        assert!(result.gaps.is_empty(), "{:?}", result.gaps);
        let candidate = result
            .attempts
            .iter()
            .find(|attempt| attempt.profile_id == "profile-b")
            .expect("plan candidate");
        assert_eq!(candidate.verifier_ref.as_deref(), Some("passed"));
        assert_eq!(candidate.reviewer_ref.as_deref(), Some("valid"));
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn undertake_source_ingest_is_idempotent_and_keeps_scorecard_dimensions() {
        let root = fixture_run("complete-20260716");
        let db = temp("ingest").join("afterfact.sqlite3");
        let mut store = Store::open(&db).unwrap();
        let first = ingest_run(&root, &mut store).unwrap();
        let second = ingest_run(&root, &mut store).unwrap();
        assert_eq!(first.runs_written, 1);
        assert_eq!(second, UndertakeIngestReport::default());
        let conn = rusqlite::Connection::open(&db).unwrap();
        let row: (String, String, String) = conn
            .query_row(
                "SELECT r.job_kind, a.profile_id, a.outcome FROM runs r JOIN attempts a ON a.run_id=r.id",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(row.0, "work");
        assert_eq!(row.1, "profile-sol");
        assert_eq!(row.2, "passed");
        fs::remove_file(db).unwrap();
    }

    #[test]
    fn undertake_source_ingest_resumes_with_new_attempts_without_replacing_prior_rows() {
        let (parent, root) = copied_fixture("interrupted-20260716", "resume");
        let db = parent.join("afterfact.sqlite3");
        let mut store = Store::open(&db).unwrap();
        let first = ingest_run(&root, &mut store).unwrap();
        assert_eq!(first.attempts_written, 1);

        let mut manifest: Value =
            serde_json::from_slice(&fs::read(root.join("manifest.json")).unwrap()).unwrap();
        manifest["lifecycle"] = Value::String("finished".to_string());
        manifest["updated_at"] = Value::String("2026-07-16T01:02:00Z".to_string());
        manifest["outcome"] = Value::String("passed".to_string());
        fs::write(
            root.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let target = r#"{"repo":"/fixture/repo","bead":null}"#;
        let events = format!(
            "{{\"schema\":\"undertake/event@2\",\"event_id\":\"interrupted-20260716-000003\",\"run_id\":\"interrupted-20260716\",\"seq\":3,\"ts\":\"2026-07-16T01:01:00Z\",\"kind\":\"attempt_finished\",\"job\":\"consult\",\"profile_id\":\"profile-consult\",\"target\":{target},\"artifact_refs\":[],\"outcome\":\"passed\"}}\n{{\"schema\":\"undertake/event@2\",\"event_id\":\"interrupted-20260716-000004\",\"run_id\":\"interrupted-20260716\",\"seq\":4,\"ts\":\"2026-07-16T01:01:10Z\",\"kind\":\"attempt_started\",\"job\":\"consult\",\"profile_id\":\"profile-consult\",\"target\":{target},\"artifact_refs\":[],\"outcome\":\"running\"}}\n{{\"schema\":\"undertake/event@2\",\"event_id\":\"interrupted-20260716-000005\",\"run_id\":\"interrupted-20260716\",\"seq\":5,\"ts\":\"2026-07-16T01:01:30Z\",\"kind\":\"attempt_finished\",\"job\":\"consult\",\"profile_id\":\"profile-consult\",\"target\":{target},\"artifact_refs\":[],\"outcome\":\"passed\"}}\n{{\"schema\":\"undertake/event@2\",\"event_id\":\"interrupted-20260716-000006\",\"run_id\":\"interrupted-20260716\",\"seq\":6,\"ts\":\"2026-07-16T01:02:00Z\",\"kind\":\"run_finished\",\"job\":\"consult\",\"profile_id\":null,\"target\":{target},\"artifact_refs\":[],\"outcome\":\"passed\"}}\n"
        );
        fs::OpenOptions::new()
            .append(true)
            .open(root.join("events.jsonl"))
            .unwrap()
            .write_all(events.as_bytes())
            .unwrap();

        let second = ingest_run(&root, &mut store).unwrap();
        assert_eq!(second.attempts_written, 1);
        let count: i64 = store
            .connection_mut()
            .query_row("SELECT COUNT(*) FROM attempts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);
        let outcomes: Vec<String> = {
            let mut statement = store
                .connection_mut()
                .prepare("SELECT outcome FROM attempts ORDER BY id")
                .unwrap();
            statement
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert_eq!(outcomes, vec!["passed", "passed"]);
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn undertake_source_surfaces_schema_sequence_and_hash_gaps() {
        let (parent, root) = copied_fixture("complete-20260716", "invalid-schema");
        let mut manifest: Value =
            serde_json::from_slice(&fs::read(root.join("manifest.json")).unwrap()).unwrap();
        manifest["schema"] = Value::String("undertake/run@1".to_string());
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

        fs::remove_dir_all(&parent).unwrap();
        let (parent, root) = copied_fixture("resumed-20260716", "invalid-sequence");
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

        fs::remove_dir_all(&parent).unwrap();
        let (parent, root) = copied_fixture("complete-20260716", "invalid-hash");
        let bytes = b"prompt-like artifact";
        let hash = sha256_hex(bytes);
        fs::create_dir_all(root.join("artifacts")).unwrap();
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
        fs::remove_dir_all(parent).unwrap();
    }
}

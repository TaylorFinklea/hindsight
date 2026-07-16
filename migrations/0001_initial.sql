CREATE TABLE source_files (
    id INTEGER PRIMARY KEY,
    source TEXT NOT NULL,
    path TEXT NOT NULL UNIQUE,
    fingerprint TEXT NOT NULL,
    size_bytes INTEGER NOT NULL CHECK (size_bytes >= 0),
    mtime_unix_ms INTEGER,
    cursor INTEGER NOT NULL DEFAULT 0 CHECK (cursor >= 0),
    status TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE events (
    id TEXT PRIMARY KEY,
    source_file_id INTEGER NOT NULL REFERENCES source_files(id) ON DELETE CASCADE,
    ts TEXT NOT NULL,
    source TEXT NOT NULL,
    kind TEXT NOT NULL,
    session_id TEXT NOT NULL,
    parent_ref TEXT NOT NULL,
    agent_model TEXT NOT NULL,
    agent_provider TEXT NOT NULL,
    agent_harness TEXT NOT NULL,
    agent_tier TEXT,
    repo_cwd TEXT NOT NULL,
    git_branch TEXT,
    git_commit TEXT,
    tool_name TEXT NOT NULL,
    tool_summary_redacted TEXT NOT NULL,
    input_tokens INTEGER NOT NULL DEFAULT 0 CHECK (input_tokens >= 0),
    output_tokens INTEGER NOT NULL DEFAULT 0 CHECK (output_tokens >= 0),
    cost_usd TEXT,
    raw_path TEXT NOT NULL,
    raw_line INTEGER NOT NULL CHECK (raw_line > 0),
    source_hash TEXT NOT NULL
);

CREATE TABLE runs (
    id TEXT PRIMARY KEY,
    job_kind TEXT NOT NULL,
    target_ref TEXT NOT NULL,
    started_at TEXT NOT NULL,
    completed_at TEXT,
    outcome TEXT,
    verifier_ref TEXT
);

CREATE TABLE attempts (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    profile_id TEXT NOT NULL,
    model TEXT,
    provider TEXT,
    harness TEXT,
    job_kind TEXT NOT NULL,
    task_tier TEXT,
    complexity TEXT,
    started_at TEXT NOT NULL,
    completed_at TEXT,
    outcome TEXT,
    verifier_ref TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    cost_usd TEXT
);

CREATE TABLE artifacts (
    id TEXT PRIMARY KEY,
    attempt_id TEXT REFERENCES attempts(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    path TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE observations (
    id TEXT PRIMARY KEY,
    observed_at TEXT NOT NULL,
    subject_ref TEXT NOT NULL,
    assessment TEXT NOT NULL,
    supersedes_id TEXT REFERENCES observations(id),
    journal_path TEXT NOT NULL,
    journal_line INTEGER NOT NULL CHECK (journal_line > 0),
    journal_hash TEXT NOT NULL
);

CREATE TABLE attributions (
    id TEXT PRIMARY KEY,
    event_id TEXT REFERENCES events(id) ON DELETE CASCADE,
    attempt_id TEXT REFERENCES attempts(id) ON DELETE CASCADE,
    confidence REAL NOT NULL CHECK (confidence >= 0.0 AND confidence <= 1.0),
    evidence_ref TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE coverage_gaps (
    id TEXT PRIMARY KEY,
    source_file_id INTEGER REFERENCES source_files(id) ON DELETE CASCADE,
    event_id TEXT REFERENCES events(id) ON DELETE SET NULL,
    code TEXT NOT NULL,
    level TEXT NOT NULL,
    detail TEXT NOT NULL,
    raw_path TEXT,
    raw_line INTEGER,
    observed_at TEXT NOT NULL
);

CREATE INDEX events_source_file_id_idx ON events(source_file_id);
CREATE INDEX attempts_run_id_idx ON attempts(run_id);
CREATE INDEX artifacts_attempt_id_idx ON artifacts(attempt_id);
CREATE INDEX coverage_gaps_source_file_id_idx ON coverage_gaps(source_file_id);

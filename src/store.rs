//! Rebuildable `SQLite` index for Hindsight's canonical evidence.
//!
//! The database stores redacted, derived facts and references. Raw harness
//! artifacts and the append-only observation journal remain canonical files
//! outside this module.

use rusqlite::{Connection, OpenFlags};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// `SQLite` application identifier for Hindsight databases.
pub const APPLICATION_ID: u32 = 0x484E_4453;

/// Latest schema version understood by this build.
pub const SCHEMA_VERSION: u32 = 3;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const MIGRATIONS: &[(u32, &str)] = &[
    (1, include_str!("../migrations/0001_initial.sql")),
    (2, include_str!("../migrations/0002_source_file_checkpoints.sql")),
    (3, include_str!("../migrations/0003_conductor_reviewer.sql")),
];

/// Error returned when the derived Hindsight store cannot be opened or managed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError {
    message: String,
}

impl StoreError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StoreError {}

/// Result alias for Hindsight store operations.
pub type Result<T> = std::result::Result<T, StoreError>;

/// Outcome returned by an `SQLite` integrity check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntegrityCheck {
    /// `SQLite` reported that the database is structurally sound.
    Ok,
    /// `SQLite` could not read the database cleanly or reported integrity errors.
    Corrupt(Vec<String>),
}

/// An open Hindsight derived-state database.
pub struct Store {
    path: PathBuf,
    conn: Connection,
}

impl Store {
    /// Open a derived store, applying all pending schema migrations atomically.
    ///
    /// A database from a future schema version is rejected before any mutation.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                StoreError::new(format!(
                    "create store directory {}: {err}",
                    parent.display()
                ))
            })?;
        }

        let mut conn = Connection::open(&path)
            .map_err(|err| StoreError::new(format!("open store {}: {err}", path.display())))?;
        let version = validate_database(&conn)?;
        configure_connection(&conn)?;
        migrate(&mut conn, version)?;
        restrict_database_permissions(&path)?;

        Ok(Self { path, conn })
    }

    /// Delete only SQLite-derived state and recreate an empty current store.
    ///
    /// This intentionally has no observation-journal argument: journals are
    /// canonical state and are never candidates for deletion here.
    pub fn rebuild(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        for derived_path in [
            path.to_path_buf(),
            sqlite_sidecar_path(path, "-journal"),
            sqlite_sidecar_path(path, "-wal"),
            sqlite_sidecar_path(path, "-shm"),
        ] {
            remove_if_present(&derived_path)?;
        }
        Self::open(path)
    }

    /// Run `SQLite`'s integrity check without opening the store for writes.
    pub fn integrity_check(path: impl AsRef<Path>) -> Result<IntegrityCheck> {
        let path = path.as_ref();
        if !path.is_file() {
            return Err(StoreError::new(format!(
                "store database does not exist: {}",
                path.display()
            )));
        }
        let conn =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|err| {
                StoreError::new(format!(
                    "open store {} for integrity check: {err}",
                    path.display()
                ))
            })?;
        conn.busy_timeout(BUSY_TIMEOUT).map_err(|err| {
            StoreError::new(format!("set store busy timeout for integrity check: {err}"))
        })?;

        let mut statement = match conn.prepare("PRAGMA integrity_check") {
            Ok(statement) => statement,
            Err(err) => return Ok(IntegrityCheck::Corrupt(vec![err.to_string()])),
        };
        let rows = match statement.query_map([], |row| row.get::<_, String>(0)) {
            Ok(rows) => rows,
            Err(err) => return Ok(IntegrityCheck::Corrupt(vec![err.to_string()])),
        };
        let mut messages = Vec::new();
        for row in rows {
            match row {
                Ok(message) => messages.push(message),
                Err(err) => return Ok(IntegrityCheck::Corrupt(vec![err.to_string()])),
            }
        }
        if messages.len() == 1 && messages[0] == "ok" {
            Ok(IntegrityCheck::Ok)
        } else {
            Ok(IntegrityCheck::Corrupt(messages))
        }
    }

    /// Return the filesystem location of this derived database.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Read the current `SQLite` schema version.
    pub fn schema_version(&self) -> Result<u32> {
        pragma_u32(&self.conn, "user_version")
    }

    /// Read the application identifier stored in the database header.
    pub fn application_id(&self) -> Result<u32> {
        pragma_u32(&self.conn, "application_id")
    }

    /// Read the current `SQLite` journal mode.
    pub fn journal_mode(&self) -> Result<String> {
        self.conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .map(|mode: String| mode.to_ascii_lowercase())
            .map_err(|err| StoreError::new(format!("read store journal mode: {err}")))
    }

    #[cfg(test)]
    fn table_exists(&self, name: &str) -> Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [name],
                |row| row.get(0),
            )
            .map_err(|err| StoreError::new(format!("check store table {name}: {err}")))
    }
}

fn configure_connection(conn: &Connection) -> Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT)
        .map_err(|err| StoreError::new(format!("set store busy timeout: {err}")))?;
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(|err| StoreError::new(format!("enable store foreign keys: {err}")))?;
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))
        .map_err(|err| StoreError::new(format!("set store rollback journal mode: {err}")))?;
    if journal_mode.eq_ignore_ascii_case("wal") {
        return Err(StoreError::new(
            "store journal mode unexpectedly remained WAL; refusing to continue",
        ));
    }
    Ok(())
}

fn validate_database(conn: &Connection) -> Result<u32> {
    let application_id = pragma_u32(conn, "application_id")?;
    let version = pragma_u32(conn, "user_version")?;
    if application_id != 0 && application_id != APPLICATION_ID {
        return Err(StoreError::new(format!(
            "store {} has application_id {application_id:#x}, not Hindsight {APPLICATION_ID:#x}",
            "database"
        )));
    }
    if version > SCHEMA_VERSION {
        return Err(StoreError::new(format!(
            "store schema version {version} is newer than supported version {SCHEMA_VERSION}"
        )));
    }
    if version == 0 && application_id == 0 && has_user_tables(conn)? {
        return Err(StoreError::new(
            "store database is unrecognized and has no Hindsight application_id",
        ));
    }
    Ok(version)
}

fn migrate(conn: &mut Connection, version: u32) -> Result<()> {
    let transaction = conn
        .transaction()
        .map_err(|err| StoreError::new(format!("begin store migration transaction: {err}")))?;
    for &(migration_version, sql) in MIGRATIONS {
        if migration_version > version {
            transaction.execute_batch(sql).map_err(|err| {
                StoreError::new(format!(
                    "apply store migration {migration_version:04}: {err}"
                ))
            })?;
            transaction
                .pragma_update(None, "user_version", migration_version)
                .map_err(|err| {
                    StoreError::new(format!(
                        "record store migration version {migration_version:04}: {err}"
                    ))
                })?;
        }
    }
    transaction
        .pragma_update(None, "application_id", APPLICATION_ID)
        .map_err(|err| StoreError::new(format!("set store application id: {err}")))?;
    transaction
        .commit()
        .map_err(|err| StoreError::new(format!("commit store migrations: {err}")))
}

fn pragma_u32(conn: &Connection, name: &str) -> Result<u32> {
    conn.pragma_query_value(None, name, |row| row.get(0))
        .map_err(|err| StoreError::new(format!("read store pragma {name}: {err}")))
}

fn has_user_tables(conn: &Connection) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%')",
        [],
        |row| row.get(0),
    )
    .map_err(|err| StoreError::new(format!("inspect store schema: {err}")))
}

fn sqlite_sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut file_name = path.as_os_str().to_os_string();
    file_name.push(suffix);
    PathBuf::from(file_name)
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(StoreError::new(format!(
            "remove derived store state {}: {err}",
            path.display()
        ))),
    }
}

#[cfg(unix)]
fn restrict_database_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|err| {
        StoreError::new(format!(
            "restrict store permissions {}: {err}",
            path.display()
        ))
    })
}

#[cfg(not(unix))]
fn restrict_database_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_TEMP_ID: AtomicUsize = AtomicUsize::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "hindsight-store-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create temporary root");
        root
    }

    #[test]
    fn empty_database_migrates_to_current_schema_with_rollback_journal() {
        let root = temp_root("migrate");
        let db_path = root.join("hindsight.sqlite3");

        let store = Store::open(&db_path).expect("migrate empty database");

        assert_eq!(
            store.schema_version().expect("schema version"),
            SCHEMA_VERSION
        );
        assert_eq!(
            store.application_id().expect("application id"),
            APPLICATION_ID
        );
        assert_eq!(store.journal_mode().expect("journal mode"), "delete");
        assert_ne!(store.journal_mode().expect("journal mode"), "wal");
        for table in [
            "source_files",
            "events",
            "runs",
            "attempts",
            "artifacts",
            "observations",
            "attributions",
            "coverage_gaps",
        ] {
            assert!(
                store.table_exists(table).expect("table check"),
                "missing {table}"
            );
        }

        drop(store);
        fs::remove_dir_all(root).expect("remove temporary root");
    }

    #[test]
    fn version_one_store_migrates_checkpoints_without_losing_existing_rows() {
        let root = temp_root("version-one-checkpoints");
        let db_path = root.join("hindsight.sqlite3");
        let conn = rusqlite::Connection::open(&db_path).expect("create version-one database");
        conn.execute_batch(include_str!("../migrations/0001_initial.sql"))
            .expect("create version-one schema");
        conn.pragma_update(None, "application_id", APPLICATION_ID)
            .expect("set application id");
        conn.pragma_update(None, "user_version", 1_u32)
            .expect("set version one");
        conn.execute(
            "INSERT INTO source_files (source, path, fingerprint, size_bytes, mtime_unix_ms, cursor, status, updated_at) VALUES ('codex', '/raw/rollout.jsonl', 'fixture-hash', 12, NULL, 12, 'indexed', '2026-07-16T00:00:00Z')",
            [],
        )
        .expect("insert version-one source row");
        conn.execute(
            "INSERT INTO events (id, source_file_id, ts, source, kind, session_id, parent_ref, agent_model, agent_provider, agent_harness, repo_cwd, tool_name, tool_summary_redacted, raw_path, raw_line, source_hash) VALUES ('event-version-one', 1, '2026-07-16T00:00:00Z', 'codex', 'tool_call', 'session', '', 'gpt', 'openai', 'codex', '/fixture', 'exec_command', '', '/raw/rollout.jsonl', 1, 'fixture-hash')",
            [],
        )
        .expect("insert version-one event row");
        drop(conn);

        let store = Store::open(&db_path).expect("migrate version-one database");

        assert_eq!(store.schema_version().expect("schema version"), SCHEMA_VERSION);
        let (path, checkpoint): (String, String) = store
            .conn
            .query_row(
                "SELECT path, parser_checkpoint FROM source_files WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read migrated source row");
        assert_eq!(path, "/raw/rollout.jsonl");
        assert!(checkpoint.is_empty(), "migration supplies the parser checkpoint default");
        let event_count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
            .expect("count migrated events");
        assert_eq!(event_count, 1, "existing version-one rows remain intact");

        drop(store);
        fs::remove_dir_all(root).expect("remove temporary root");
    }

    #[test]
    fn unsupported_newer_schema_fails_closed_without_downgrading() {
        let root = temp_root("newer-schema");
        let db_path = root.join("hindsight.sqlite3");
        let conn = rusqlite::Connection::open(&db_path).expect("create future database");
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
            .expect("set WAL journal mode");
        assert_eq!(journal_mode, "wal");
        conn.pragma_update(None, "application_id", APPLICATION_ID)
            .expect("set application id");
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .expect("set future schema version");
        drop(conn);

        let Err(err) = Store::open(&db_path) else {
            panic!("newer schema must fail closed");
        };
        assert!(err.to_string().contains("newer than supported"));

        let conn = rusqlite::Connection::open(&db_path).expect("reopen future database");
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read unchanged schema version");
        assert_eq!(version, SCHEMA_VERSION + 1);
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("read unchanged journal mode");
        assert_eq!(journal_mode, "wal");
        drop(conn);
        fs::remove_dir_all(root).expect("remove temporary root");
    }

    #[test]
    fn integrity_check_reports_a_corrupt_database() {
        let root = temp_root("corrupt");
        let db_path = root.join("hindsight.sqlite3");
        fs::write(&db_path, b"not a sqlite database").expect("write corrupt database");

        let result = Store::integrity_check(&db_path).expect("run integrity check");

        assert!(matches!(result, IntegrityCheck::Corrupt(_)));
        fs::remove_dir_all(root).expect("remove temporary root");
    }

    #[test]
    fn rebuild_removes_only_derived_database_state_not_observation_journal() {
        let root = temp_root("rebuild");
        let db_path = root.join("hindsight.sqlite3");
        let journal_path = root.join("observations.jsonl");
        fs::write(&journal_path, b"{\"id\":\"human-observation\"}\n")
            .expect("write canonical observation journal");
        let store = Store::open(&db_path).expect("create derived database");
        store
            .conn
            .execute("INSERT INTO source_files (source, path, fingerprint, size_bytes, cursor, status, updated_at) VALUES ('codex', '/raw/session.jsonl', 'a', 1, 1, 'indexed', '2026-07-16T00:00:00Z')", [])
            .expect("insert derived state");
        drop(store);

        let rebuilt = Store::rebuild(&db_path).expect("rebuild derived state");

        assert_eq!(
            fs::read(&journal_path).expect("read canonical journal"),
            b"{\"id\":\"human-observation\"}\n"
        );
        let source_count: i64 = rebuilt
            .conn
            .query_row("SELECT COUNT(*) FROM source_files", [], |row| row.get(0))
            .expect("count rebuilt derived state");
        assert_eq!(source_count, 0);

        drop(rebuilt);
        fs::remove_dir_all(root).expect("remove temporary root");
    }

    #[cfg(unix)]
    #[test]
    fn database_file_is_owner_read_write_only() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_root("permissions");
        let db_path = root.join("hindsight.sqlite3");
        let store = Store::open(&db_path).expect("create database");

        let mode = fs::metadata(&db_path)
            .expect("database metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        drop(store);
        fs::remove_dir_all(root).expect("remove temporary root");
    }
}

//! Rebuildable `SQLite` index for Afterfact's canonical evidence.
//!
//! The database stores redacted, derived facts and references. Raw harness
//! artifacts and the append-only observation journal remain canonical files
//! outside this module.

use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// `SQLite` application identifier for Afterfact databases.
pub const APPLICATION_ID: u32 = 0x4146_4354;

/// Historical application identifier accepted only by explicit copy migration.
pub const LEGACY_HINDSIGHT_APPLICATION_ID: u32 = 0x484E_4453;

/// Latest schema version understood by this build.
pub const SCHEMA_VERSION: u32 = 3;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const MIGRATIONS: &[(u32, &str)] = &[
    (1, include_str!("../migrations/0001_initial.sql")),
    (
        2,
        include_str!("../migrations/0002_source_file_checkpoints.sql"),
    ),
    (3, include_str!("../migrations/0003_conductor_reviewer.sql")),
];

/// Error returned when the derived Afterfact store cannot be opened or managed.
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

/// Result alias for Afterfact store operations.
pub type Result<T> = std::result::Result<T, StoreError>;

/// Outcome returned by an `SQLite` integrity check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntegrityCheck {
    /// `SQLite` reported that the database is structurally sound.
    Ok,
    /// `SQLite` could not read the database cleanly or reported integrity errors.
    Corrupt(Vec<String>),
}

/// An open Afterfact derived-state database.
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

    /// Copy a legacy Hindsight database into a new Afterfact-owned database.
    ///
    /// The source is opened read-only and must remain byte-for-byte unchanged.
    /// The destination must not exist; a validated staged file is published
    /// atomically only after its application ID has changed.
    #[expect(
        clippy::too_many_lines,
        reason = "copy migration keeps every fail-closed validation and staged publication step in one auditable transaction"
    )]
    pub fn migrate_from(source: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<()> {
        let source = source.as_ref();
        let destination = destination.as_ref();
        if source == destination {
            return Err(StoreError::new(
                "database migration refuses an in-place destination",
            ));
        }
        if !source.is_file() {
            return Err(StoreError::new(format!(
                "legacy database does not exist: {}",
                source.display()
            )));
        }
        if destination.exists() {
            return Err(StoreError::new(format!(
                "migration destination already exists: {}",
                destination.display()
            )));
        }
        for suffix in ["-journal", "-wal", "-shm"] {
            let sidecar = sqlite_sidecar_path(source, suffix);
            if sidecar.exists() {
                return Err(StoreError::new(format!(
                    "legacy database is not quiescent; sidecar exists: {}",
                    sidecar.display()
                )));
            }
        }

        let source_hash = file_sha256(source)?;
        let source_conn = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|err| StoreError::new(format!("open legacy database read-only: {err}")))?;
        source_conn
            .busy_timeout(BUSY_TIMEOUT)
            .map_err(|err| StoreError::new(format!("set legacy database busy timeout: {err}")))?;
        let source_application_id = pragma_u32(&source_conn, "application_id")?;
        if source_application_id != LEGACY_HINDSIGHT_APPLICATION_ID {
            return Err(StoreError::new(format!(
                "legacy database has application_id {source_application_id:#x}, expected Hindsight {LEGACY_HINDSIGHT_APPLICATION_ID:#x}"
            )));
        }
        let source_version = pragma_u32(&source_conn, "user_version")?;
        if source_version == 0 || source_version > SCHEMA_VERSION {
            return Err(StoreError::new(format!(
                "legacy database schema version {source_version} is unsupported"
            )));
        }
        ensure_integrity(&source_conn, "legacy database")?;
        drop(source_conn);

        let parent = destination
            .parent()
            .filter(|path| !path.as_os_str().is_empty());
        if let Some(parent) = parent {
            fs::create_dir_all(parent).map_err(|err| {
                StoreError::new(format!(
                    "create migration destination directory {}: {err}",
                    parent.display()
                ))
            })?;
        }
        let destination_name = destination
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("afterfact.sqlite3");
        let staged = destination.with_file_name(format!(
            ".{destination_name}.migrate-{}",
            std::process::id()
        ));
        let result = (|| {
            let mut input = File::open(source)
                .map_err(|err| StoreError::new(format!("open legacy database for copy: {err}")))?;
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staged)
                .map_err(|err| StoreError::new(format!("create staged database: {err}")))?;
            std::io::copy(&mut input, &mut output)
                .map_err(|err| StoreError::new(format!("copy legacy database: {err}")))?;
            output
                .flush()
                .and_then(|()| output.sync_all())
                .map_err(|err| StoreError::new(format!("sync staged database: {err}")))?;
            drop(output);
            restrict_database_permissions(&staged)?;
            if file_sha256(&staged)? != source_hash {
                return Err(StoreError::new(
                    "legacy database changed while it was copied; source was not migrated",
                ));
            }

            let staged_conn = Connection::open(&staged)
                .map_err(|err| StoreError::new(format!("open staged database: {err}")))?;
            if pragma_u32(&staged_conn, "application_id")? != LEGACY_HINDSIGHT_APPLICATION_ID
                || pragma_u32(&staged_conn, "user_version")? != source_version
            {
                return Err(StoreError::new(
                    "staged database identity changed during copy",
                ));
            }
            staged_conn
                .pragma_update(None, "application_id", APPLICATION_ID)
                .map_err(|err| StoreError::new(format!("set Afterfact application id: {err}")))?;
            drop(staged_conn);

            match Self::integrity_check(&staged)? {
                IntegrityCheck::Ok => {}
                IntegrityCheck::Corrupt(messages) => {
                    return Err(StoreError::new(format!(
                        "staged database failed integrity check: {}",
                        messages.join("; ")
                    )));
                }
            }
            if file_sha256(source)? != source_hash {
                return Err(StoreError::new(
                    "legacy database changed during migration; source was not migrated",
                ));
            }
            fs::hard_link(&staged, destination).map_err(|err| {
                StoreError::new(format!(
                    "publish migrated database {}: {err}",
                    destination.display()
                ))
            })?;
            if let Err(err) = fs::remove_file(&staged) {
                let _ = fs::remove_file(destination);
                return Err(StoreError::new(format!(
                    "remove staged database link: {err}"
                )));
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&staged);
        }
        result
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
            "store database has application_id {application_id:#x}, not Afterfact {APPLICATION_ID:#x}"
        )));
    }
    if version > SCHEMA_VERSION {
        return Err(StoreError::new(format!(
            "store schema version {version} is newer than supported version {SCHEMA_VERSION}"
        )));
    }
    if version == 0 && application_id == 0 && has_user_tables(conn)? {
        return Err(StoreError::new(
            "store database is unrecognized and has no Afterfact application_id",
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

fn ensure_integrity(conn: &Connection, label: &str) -> Result<()> {
    let mut statement = conn
        .prepare("PRAGMA integrity_check")
        .map_err(|err| StoreError::new(format!("{label} integrity check: {err}")))?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|err| StoreError::new(format!("{label} integrity check: {err}")))?;
    let messages = rows
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|err| StoreError::new(format!("{label} integrity check: {err}")))?;
    if messages.len() == 1 && messages[0] == "ok" {
        Ok(())
    } else {
        Err(StoreError::new(format!(
            "{label} failed integrity check: {}",
            messages.join("; ")
        )))
    }
}

fn file_sha256(path: &Path) -> Result<String> {
    let mut file = File::open(path)
        .map_err(|err| StoreError::new(format!("open {} for hashing: {err}", path.display())))?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|err| StoreError::new(format!("hash {}: {err}", path.display())))?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    Ok(format!("{:x}", digest.finalize()))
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
            "afterfact-store-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create temporary root");
        root
    }

    #[test]
    fn empty_database_migrates_to_current_schema_with_rollback_journal() {
        let root = temp_root("migrate");
        let db_path = root.join("afterfact.sqlite3");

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
        let db_path = root.join("afterfact.sqlite3");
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

        assert_eq!(
            store.schema_version().expect("schema version"),
            SCHEMA_VERSION
        );
        let (path, checkpoint): (String, String) = store
            .conn
            .query_row(
                "SELECT path, parser_checkpoint FROM source_files WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read migrated source row");
        assert_eq!(path, "/raw/rollout.jsonl");
        assert!(
            checkpoint.is_empty(),
            "migration supplies the parser checkpoint default"
        );
        let event_count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
            .expect("count migrated events");
        assert_eq!(event_count, 1, "existing version-one rows remain intact");

        drop(store);
        fs::remove_dir_all(root).expect("remove temporary root");
    }

    #[test]
    fn copy_migration_preserves_rows_and_source_bytes_while_changing_owner() {
        let root = temp_root("legacy-copy");
        let source = root.join("hindsight.sqlite3");
        let destination = root.join("afterfact.sqlite3");
        let conn = rusqlite::Connection::open(&source).expect("create legacy database");
        conn.execute_batch(include_str!("../migrations/0001_initial.sql"))
            .expect("create legacy schema");
        conn.execute_batch(include_str!(
            "../migrations/0002_source_file_checkpoints.sql"
        ))
        .expect("apply legacy checkpoint migration");
        conn.execute_batch(include_str!("../migrations/0003_conductor_reviewer.sql"))
            .expect("apply historical reviewer migration");
        conn.pragma_update(None, "application_id", LEGACY_HINDSIGHT_APPLICATION_ID)
            .expect("set legacy application id");
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)
            .expect("set current schema version");
        conn.execute(
            "INSERT INTO source_files (source, path, fingerprint, size_bytes, cursor, status, updated_at) VALUES ('conductor', '/legacy/run/manifest.json', 'legacy-hash', 42, 42, 'indexed', 'conductor')",
            [],
        )
        .expect("insert historical source row");
        drop(conn);
        let source_before = fs::read(&source).expect("read source before migration");

        Store::migrate_from(&source, &destination).expect("copy legacy database");

        assert_eq!(
            fs::read(&source).expect("read source after migration"),
            source_before,
            "source bytes must remain unchanged"
        );
        let migrated = Store::open(&destination).expect("open migrated database");
        assert_eq!(
            migrated.application_id().expect("application id"),
            APPLICATION_ID
        );
        assert_eq!(
            migrated.schema_version().expect("schema version"),
            SCHEMA_VERSION
        );
        let historical_row: (String, String, String) = migrated
            .conn
            .query_row(
                "SELECT source, path, updated_at FROM source_files WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read preserved historical row");
        assert_eq!(
            historical_row,
            (
                "conductor".to_string(),
                "/legacy/run/manifest.json".to_string(),
                "conductor".to_string()
            )
        );
        drop(migrated);
        fs::remove_dir_all(root).expect("remove temporary root");
    }

    #[test]
    fn copy_migration_refuses_in_place_existing_wrong_owner_and_corrupt_inputs() {
        let root = temp_root("legacy-refusals");
        let wrong_owner = root.join("afterfact-source.sqlite3");
        drop(Store::open(&wrong_owner).expect("create Afterfact-owned source"));

        let in_place = Store::migrate_from(&wrong_owner, &wrong_owner)
            .expect_err("in-place migration must fail");
        assert!(in_place.to_string().contains("in-place"));

        let existing = root.join("existing.sqlite3");
        fs::write(&existing, b"occupied").expect("create existing destination");
        let existing_error = Store::migrate_from(&wrong_owner, &existing)
            .expect_err("existing destination must fail");
        assert!(existing_error.to_string().contains("already exists"));

        let wrong_owner_error = Store::migrate_from(&wrong_owner, root.join("wrong-owner.sqlite3"))
            .expect_err("Afterfact source must not be treated as legacy input");
        assert!(wrong_owner_error.to_string().contains("expected Hindsight"));

        let corrupt = root.join("corrupt-legacy.sqlite3");
        fs::write(&corrupt, b"not sqlite").expect("create corrupt source");
        let corrupt_error = Store::migrate_from(&corrupt, root.join("corrupt-output.sqlite3"))
            .expect_err("corrupt source must fail");
        assert!(!corrupt_error.to_string().is_empty());

        fs::remove_dir_all(root).expect("remove temporary root");
    }

    #[test]
    fn unsupported_newer_schema_fails_closed_without_downgrading() {
        let root = temp_root("newer-schema");
        let db_path = root.join("afterfact.sqlite3");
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
        let db_path = root.join("afterfact.sqlite3");
        fs::write(&db_path, b"not a sqlite database").expect("write corrupt database");

        let result = Store::integrity_check(&db_path).expect("run integrity check");

        assert!(matches!(result, IntegrityCheck::Corrupt(_)));
        fs::remove_dir_all(root).expect("remove temporary root");
    }

    #[test]
    fn rebuild_removes_only_derived_database_state_not_observation_journal() {
        let root = temp_root("rebuild");
        let db_path = root.join("afterfact.sqlite3");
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
        let db_path = root.join("afterfact.sqlite3");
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

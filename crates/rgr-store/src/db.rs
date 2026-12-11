//! Embedded SQLite (WAL + FTS5) persistence layer with per-VM isolated connections.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, OptionalExtension, Rows, params_from_iter};
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue};

const SCHEMA_VERSION: i32 = 2;

const BASE_SCHEMA_SQL: &str = r"
CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY,
    cwd TEXT NOT NULL DEFAULT '.',
    title TEXT NOT NULL DEFAULT 'New Chat',
    updated_at TEXT NOT NULL,
    last_usage_json TEXT,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS session_events (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    event_type TEXT NOT NULL,
    ts TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    searchable_text TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (session_id, seq)
);

CREATE INDEX IF NOT EXISTS idx_session_events_type
    ON session_events(session_id, event_type);

CREATE VIRTUAL TABLE IF NOT EXISTS session_events_fts USING fts5(
    session_id UNINDEXED,
    seq UNINDEXED,
    event_type UNINDEXED,
    content,
    tokenize = 'unicode61'
);

CREATE TABLE IF NOT EXISTS kv_store (
    bucket TEXT NOT NULL,
    key TEXT NOT NULL,
    value_json TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (bucket, key)
);
";

const FTS_TRIGGERS_V2_SQL: &str = r"
DROP TRIGGER IF EXISTS trg_session_events_ai;
DROP TRIGGER IF EXISTS trg_session_events_ad;

CREATE TRIGGER trg_session_events_ai
AFTER INSERT ON session_events
WHEN length(new.searchable_text) > 0
BEGIN
    INSERT INTO session_events_fts(rowid, session_id, seq, event_type, content)
    VALUES (new.rowid, new.session_id, new.seq, new.event_type, new.searchable_text);
END;

CREATE TRIGGER trg_session_events_ad
AFTER DELETE ON session_events
BEGIN
    DELETE FROM session_events_fts WHERE rowid = old.rowid;
END;

DELETE FROM session_events_fts;
INSERT INTO session_events_fts(rowid, session_id, seq, event_type, content)
SELECT rowid, session_id, seq, event_type, searchable_text
FROM session_events
WHERE length(searchable_text) > 0;
";

/// Errors returned by [`StoreHandle`] and [`StoreSession`] database operations.
#[derive(Debug)]
#[non_exhaustive]
pub enum StoreError {
    /// Store has not been opened yet (`Rgr::Store.open(path)` must be called first).
    NotOpen,
    /// Creating the parent directory for the database file failed.
    CreateDir {
        path: PathBuf,
        source: std::io::Error,
    },
    /// Underlying SQLite error with operation/path/SQL context.
    Sqlite {
        context: String,
        source: rusqlite::Error,
    },
    /// Invalid JSON value payload.
    Json(serde_json::Error),
    /// Invalid caller argument (e.g. negative limit or missing active transaction).
    InvalidArgument(String),
    /// Internal mutex was poisoned.
    LockPoisoned,
}

impl StoreError {
    fn sqlite(context: impl Into<String>, source: rusqlite::Error) -> Self {
        Self::Sqlite {
            context: context.into(),
            source,
        }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotOpen => write!(
                f,
                "Rgr::Store is not open (call Rgr::Store.open(path) first)"
            ),
            Self::CreateDir { path, source } => {
                write!(
                    f,
                    "failed to create store directory {}: {source}",
                    path.display()
                )
            }
            Self::Sqlite { context, source } => write!(f, "sqlite error ({context}): {source}"),
            Self::Json(err) => write!(f, "store json error: {err}"),
            Self::InvalidArgument(msg) => write!(f, "{msg}"),
            Self::LockPoisoned => write!(f, "store lock poisoned"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::CreateDir { source, .. } => Some(source),
            Self::Sqlite { source, .. } => Some(source),
            Self::Json(err) => Some(err),
            Self::NotOpen | Self::InvalidArgument(_) | Self::LockPoisoned => None,
        }
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

struct LocalConn {
    generation: u64,
    conn: Connection,
    savepoint_depth: u32,
}

impl fmt::Debug for LocalConn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalConn")
            .field("generation", &self.generation)
            .field("savepoint_depth", &self.savepoint_depth)
            .finish_non_exhaustive()
    }
}

enum StoreTarget {
    Closed,
    Memory(Arc<Mutex<LocalConn>>),
    File { generation: u64, path: PathBuf },
}

struct SharedState {
    generation: u64,
    path: Option<PathBuf>,
    /// Shared connection used exclusively for `:memory:` databases (tests).
    /// File-backed databases open independent per-[`StoreSession`] WAL connections.
    memory_conn: Option<Arc<Mutex<LocalConn>>>,
}

impl fmt::Debug for SharedState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedState")
            .field("generation", &self.generation)
            .field("path", &self.path)
            .field("in_memory", &self.memory_conn.is_some())
            .finish()
    }
}

/// Shared database configuration handle mounted across VMs.
///
/// File-backed databases use SQLite WAL mode with an independent [`StoreSession`]
/// connection per VM so transactions never cross-contaminate across threads and
/// readers run concurrently without blocking writers.
#[derive(Debug, Clone)]
pub struct StoreHandle {
    shared: Arc<Mutex<SharedState>>,
}

impl Default for StoreHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl StoreHandle {
    /// Create a new closed store handle (call [`Self::open`] before querying).
    #[must_use]
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Mutex::new(SharedState {
                generation: 0,
                path: None,
                memory_conn: None,
            })),
        }
    }

    /// Create an independent per-VM [`StoreSession`] linked to this handle.
    #[must_use]
    pub fn session(&self) -> StoreSession {
        StoreSession {
            shared: self.clone(),
            local: Mutex::new(None),
        }
    }

    fn lock_shared(&self) -> Result<MutexGuard<'_, SharedState>, StoreError> {
        self.shared.lock().map_err(|_| StoreError::LockPoisoned)
    }

    /// Open (or create & migrate) the SQLite database at `path`.
    ///
    /// # Errors
    /// Returns [`StoreError`] if creating parent directories or opening/migrating SQLite fails.
    pub fn open(&self, path: impl AsRef<Path>) -> Result<PathBuf, StoreError> {
        let path_buf = path.as_ref().to_path_buf();
        let is_memory = path_buf == Path::new(":memory:");
        let conn = open_and_migrate(&path_buf, is_memory)?;

        let mut shared = self.lock_shared()?;
        shared.generation = shared.generation.saturating_add(1);
        shared.path = Some(path_buf.clone());
        shared.memory_conn = if is_memory {
            Some(Arc::new(Mutex::new(LocalConn {
                generation: shared.generation,
                conn,
                savepoint_depth: 0,
            })))
        } else {
            None
        };
        Ok(path_buf)
    }

    /// Return the currently configured database path, if open.
    ///
    /// # Errors
    /// Returns [`StoreError::LockPoisoned`] if the internal lock is poisoned.
    pub fn path(&self) -> Result<Option<PathBuf>, StoreError> {
        Ok(self.lock_shared()?.path.clone())
    }

    /// Close the database target (any active VM sessions will close their local
    /// connections on next access; uncommitted transactions are rolled back by SQLite).
    ///
    /// # Errors
    /// Returns [`StoreError::LockPoisoned`] if the internal lock is poisoned.
    pub fn close(&self) -> Result<(), StoreError> {
        let mut shared = self.lock_shared()?;
        shared.generation = shared.generation.saturating_add(1);
        shared.path = None;
        shared.memory_conn = None;
        Ok(())
    }

    fn target_snapshot(&self) -> Result<StoreTarget, StoreError> {
        let shared = self.lock_shared()?;
        if let Some(mem) = &shared.memory_conn {
            Ok(StoreTarget::Memory(Arc::clone(mem)))
        } else if let Some(path) = &shared.path {
            Ok(StoreTarget::File {
                generation: shared.generation,
                path: path.clone(),
            })
        } else {
            Ok(StoreTarget::Closed)
        }
    }
}

/// Per-VM SQLite session owning an isolated [`Connection`] and transaction stack
/// for file-backed WAL databases.
#[derive(Debug)]
pub struct StoreSession {
    shared: StoreHandle,
    local: Mutex<Option<LocalConn>>,
}

impl StoreSession {
    /// Open (or switch) the shared database path and bind this session to it.
    ///
    /// # Errors
    /// Returns [`StoreError`] if opening or migrating SQLite fails.
    pub fn open(&self, path: impl AsRef<Path>) -> Result<PathBuf, StoreError> {
        // Drop any previous local connection before switching targets.
        if let Ok(mut guard) = self.local.lock() {
            *guard = None;
        }
        self.shared.open(path)
    }

    /// Return the currently open database path, if any.
    ///
    /// # Errors
    /// Returns [`StoreError::LockPoisoned`] if the internal lock is poisoned.
    pub fn path(&self) -> Result<Option<PathBuf>, StoreError> {
        self.shared.path()
    }

    /// Close this session's local connection and clear the shared target path.
    ///
    /// # Errors
    /// Returns [`StoreError::LockPoisoned`] if the internal lock is poisoned.
    pub fn close(&self) -> Result<(), StoreError> {
        if let Ok(mut guard) = self.local.lock() {
            *guard = None;
        }
        self.shared.close()
    }

    /// Borrow this session's isolated SQLite connection (lazily opening a WAL
    /// connection when `StoreHandle` points to a new file-backed database).
    fn with_conn<T, F>(&self, op: F) -> Result<T, StoreError>
    where
        F: FnOnce(&mut LocalConn) -> Result<T, StoreError>,
    {
        match self.shared.target_snapshot()? {
            StoreTarget::Memory(mem_arc) => {
                let mut guard = mem_arc.lock().map_err(|_| StoreError::LockPoisoned)?;
                op(&mut guard)
            }
            StoreTarget::Closed => {
                if let Ok(mut local) = self.local.lock() {
                    *local = None;
                }
                Err(StoreError::NotOpen)
            }
            StoreTarget::File { generation, path } => {
                let mut local = self.local.lock().map_err(|_| StoreError::LockPoisoned)?;
                let needs_open = local.as_ref().is_none_or(|lc| lc.generation != generation);
                if needs_open {
                    let conn = open_connection(&path, false)?;
                    *local = Some(LocalConn {
                        generation,
                        conn,
                        savepoint_depth: 0,
                    });
                }
                let lc = local.as_mut().ok_or(StoreError::NotOpen)?;
                op(lc)
            }
        }
    }

    /// Fetch a JSON value from `kv_store`.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the store is closed, JSON is corrupt, or SQLite fails.
    pub fn kv_get(&self, bucket: &str, key: &str) -> Result<Option<JsonValue>, StoreError> {
        self.with_conn(|lc| {
            let raw = lc
                .conn
                .query_row(
                    "SELECT value_json FROM kv_store WHERE bucket = ?1 AND key = ?2",
                    [bucket, key],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(|e| StoreError::sqlite(format!("kv_get {bucket}/{key}"), e))?;
            match raw {
                Some(text) => Ok(Some(serde_json::from_str(&text)?)),
                None => Ok(None),
            }
        })
    }

    /// Upsert a JSON value in `kv_store`.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the store is closed or SQLite fails.
    pub fn kv_set(
        &self,
        bucket: &str,
        key: &str,
        value: &JsonValue,
        updated_at: &str,
    ) -> Result<(), StoreError> {
        let value_json = serde_json::to_string(value)?;
        self.with_conn(|lc| {
            lc.conn
                .execute(
                    "INSERT INTO kv_store(bucket, key, value_json, updated_at)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(bucket, key) DO UPDATE SET
                       value_json = excluded.value_json,
                       updated_at = excluded.updated_at",
                    [bucket, key, &value_json, updated_at],
                )
                .map_err(|e| StoreError::sqlite(format!("kv_set {bucket}/{key}"), e))?;
            Ok(())
        })
    }

    /// Delete a key from `kv_store`, returning `true` if a row was removed.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the store is closed or SQLite fails.
    pub fn kv_delete(&self, bucket: &str, key: &str) -> Result<bool, StoreError> {
        self.with_conn(|lc| {
            let changed = lc
                .conn
                .execute(
                    "DELETE FROM kv_store WHERE bucket = ?1 AND key = ?2",
                    [bucket, key],
                )
                .map_err(|e| StoreError::sqlite(format!("kv_delete {bucket}/{key}"), e))?;
            Ok(changed > 0)
        })
    }

    /// Scan ordered `(key, value, updated_at)` entries in `bucket` matching `prefix`.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the store is closed, stored JSON is corrupt, or SQLite fails.
    pub fn kv_scan(
        &self,
        bucket: &str,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<(String, JsonValue, String)>, StoreError> {
        let lim = i64::try_from(limit).unwrap_or(i64::MAX);
        self.with_conn(|lc| {
            if prefix.is_empty() {
                let mut stmt = lc
                    .conn
                    .prepare(
                        "SELECT key, value_json, updated_at FROM kv_store
                         WHERE bucket = ?1 ORDER BY key ASC LIMIT ?2",
                    )
                    .map_err(|e| StoreError::sqlite(format!("kv_scan prepare {bucket}"), e))?;
                let mut rows = stmt
                    .query(rusqlite::params![bucket, lim])
                    .map_err(|e| StoreError::sqlite(format!("kv_scan query {bucket}"), e))?;
                collect_kv_rows(&mut rows)
            } else {
                let upper = prefix_upper_bound(prefix);
                let mut stmt = lc
                    .conn
                    .prepare(
                        "SELECT key, value_json, updated_at FROM kv_store
                         WHERE bucket = ?1 AND key >= ?2 AND (?3 IS NULL OR key < ?3)
                         ORDER BY key ASC LIMIT ?4",
                    )
                    .map_err(|e| {
                        StoreError::sqlite(format!("kv_scan prefix prepare {bucket}"), e)
                    })?;
                let mut rows = stmt
                    .query(rusqlite::params![bucket, prefix, upper, lim])
                    .map_err(|e| StoreError::sqlite(format!("kv_scan prefix query {bucket}"), e))?;
                collect_kv_rows(&mut rows)
            }
        })
    }

    /// Clear all keys in `bucket`, returning the number of deleted rows.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the store is closed or SQLite fails.
    pub fn kv_clear(&self, bucket: &str) -> Result<usize, StoreError> {
        self.with_conn(|lc| {
            lc.conn
                .execute("DELETE FROM kv_store WHERE bucket = ?1", [bucket])
                .map_err(|e| StoreError::sqlite(format!("kv_clear {bucket}"), e))
        })
    }

    /// List all non-empty KV buckets and their key counts.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the store is closed or SQLite fails.
    pub fn kv_buckets(&self) -> Result<Vec<(String, i64)>, StoreError> {
        self.with_conn(|lc| {
            let mut stmt = lc
                .conn
                .prepare(
                    "SELECT bucket, COUNT(*) FROM kv_store GROUP BY bucket ORDER BY bucket ASC",
                )
                .map_err(|e| StoreError::sqlite("kv_buckets prepare", e))?;
            let mut rows = stmt
                .query([])
                .map_err(|e| StoreError::sqlite("kv_buckets query", e))?;
            let mut out = Vec::new();
            while let Some(row) = rows
                .next()
                .map_err(|e| StoreError::sqlite("kv_buckets next", e))?
            {
                let name: String = row
                    .get(0)
                    .map_err(|e| StoreError::sqlite("kv_buckets col 0", e))?;
                let count: i64 = row
                    .get(1)
                    .map_err(|e| StoreError::sqlite("kv_buckets col 1", e))?;
                out.push((name, count));
            }
            Ok(out)
        })
    }

    /// Execute a parameterized `SELECT` / `PRAGMA` query and return rows as JSON objects.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the store is closed or SQLite fails.
    pub fn query(&self, sql: &str, params: &[JsonValue]) -> Result<Vec<JsonValue>, StoreError> {
        let sql_params: Vec<SqlValue> = params.iter().map(json_to_sql_value).collect();
        self.with_conn(|lc| {
            let mut stmt = lc
                .conn
                .prepare(sql)
                .map_err(|e| StoreError::sqlite(format!("prepare `{}`", sql_preview(sql)), e))?;
            let col_names: Vec<String> =
                stmt.column_names().into_iter().map(str::to_owned).collect();
            let mut rows = stmt
                .query(params_from_iter(sql_params))
                .map_err(|e| StoreError::sqlite(format!("query `{}`", sql_preview(sql)), e))?;
            let mut out = Vec::new();
            while let Some(row) = rows
                .next()
                .map_err(|e| StoreError::sqlite(format!("row `{}`", sql_preview(sql)), e))?
            {
                let mut obj = JsonMap::with_capacity(col_names.len());
                for (idx, name) in col_names.iter().enumerate() {
                    let val_ref = row.get_ref(idx).map_err(|e| {
                        StoreError::sqlite(format!("col `{name}` in `{}`", sql_preview(sql)), e)
                    })?;
                    obj.insert(name.clone(), sql_value_ref_to_json(val_ref));
                }
                out.push(JsonValue::Object(obj));
            }
            Ok(out)
        })
    }

    /// Execute a parameterized write statement (`INSERT`/`UPDATE`/`DELETE`/`CREATE`)
    /// and return the number of affected rows.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the store is closed or SQLite fails.
    pub fn exec(&self, sql: &str, params: &[JsonValue]) -> Result<usize, StoreError> {
        let sql_params: Vec<SqlValue> = params.iter().map(json_to_sql_value).collect();
        self.with_conn(|lc| {
            lc.conn
                .execute(sql, params_from_iter(sql_params))
                .map_err(|e| StoreError::sqlite(format!("exec `{}`", sql_preview(sql)), e))
        })
    }

    /// Start a transaction or nested `SAVEPOINT` on this VM's isolated connection.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the store is closed or SQLite fails.
    pub fn begin_tx(&self) -> Result<(), StoreError> {
        self.with_conn(|lc| {
            let depth = lc.savepoint_depth;
            if depth == 0 {
                lc.conn
                    .execute_batch("BEGIN IMMEDIATE")
                    .map_err(|e| StoreError::sqlite("BEGIN IMMEDIATE", e))?;
            } else {
                lc.conn
                    .execute_batch(&format!("SAVEPOINT rgr_sp_{depth}"))
                    .map_err(|e| StoreError::sqlite(format!("SAVEPOINT rgr_sp_{depth}"), e))?;
            }
            lc.savepoint_depth = depth + 1;
            Ok(())
        })
    }

    /// Commit the innermost transaction or `SAVEPOINT` on this VM's isolated connection.
    ///
    /// # Errors
    /// Returns [`StoreError`] if no transaction is active or SQLite fails.
    pub fn commit_tx(&self) -> Result<(), StoreError> {
        self.with_conn(|lc| {
            if lc.savepoint_depth == 0 {
                return Err(StoreError::InvalidArgument(
                    "commit_tx called without an active transaction".to_owned(),
                ));
            }
            let next_depth = lc.savepoint_depth - 1;
            if next_depth == 0 {
                lc.conn
                    .execute_batch("COMMIT")
                    .map_err(|e| StoreError::sqlite("COMMIT", e))?;
            } else {
                lc.conn
                    .execute_batch(&format!("RELEASE SAVEPOINT rgr_sp_{next_depth}"))
                    .map_err(|e| {
                        StoreError::sqlite(format!("RELEASE SAVEPOINT rgr_sp_{next_depth}"), e)
                    })?;
            }
            lc.savepoint_depth = next_depth;
            Ok(())
        })
    }

    /// Roll back the innermost transaction or `SAVEPOINT` on this VM's isolated connection.
    ///
    /// # Errors
    /// Returns [`StoreError`] if no transaction is active or SQLite fails.
    pub fn rollback_tx(&self) -> Result<(), StoreError> {
        self.with_conn(|lc| {
            if lc.savepoint_depth == 0 {
                return Err(StoreError::InvalidArgument(
                    "rollback_tx called without an active transaction".to_owned(),
                ));
            }
            let next_depth = lc.savepoint_depth - 1;
            if next_depth == 0 {
                lc.conn
                    .execute_batch("ROLLBACK")
                    .map_err(|e| StoreError::sqlite("ROLLBACK", e))?;
            } else {
                lc.conn
                    .execute_batch(&format!(
                        "ROLLBACK TO SAVEPOINT rgr_sp_{next_depth}; RELEASE SAVEPOINT rgr_sp_{next_depth}"
                    ))
                    .map_err(|e| {
                        StoreError::sqlite(format!("ROLLBACK SAVEPOINT rgr_sp_{next_depth}"), e)
                    })?;
            }
            lc.savepoint_depth = next_depth;
            Ok(())
        })
    }
}

fn open_connection(path: &Path, is_memory: bool) -> Result<Connection, StoreError> {
    if !is_memory
        && let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|source| StoreError::CreateDir {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let conn = if is_memory {
        Connection::open_in_memory().map_err(|e| StoreError::sqlite("open :memory:", e))?
    } else {
        Connection::open(path)
            .map_err(|e| StoreError::sqlite(format!("open {}", path.display()), e))?
    };

    conn.busy_timeout(Duration::from_millis(5_000))
        .map_err(|e| StoreError::sqlite("PRAGMA busy_timeout", e))?;
    if !is_memory {
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(|e| StoreError::sqlite("PRAGMA journal_mode=WAL", e))?;
    }
    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(|e| StoreError::sqlite("PRAGMA synchronous=NORMAL", e))?;
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(|e| StoreError::sqlite("PRAGMA foreign_keys=ON", e))?;
    conn.pragma_update(None, "recursive_triggers", "ON")
        .map_err(|e| StoreError::sqlite("PRAGMA recursive_triggers=ON", e))?;
    Ok(conn)
}

fn open_and_migrate(path: &Path, is_memory: bool) -> Result<Connection, StoreError> {
    let conn = open_connection(path, is_memory)?;
    let version: i32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|e| StoreError::sqlite("read user_version", e))?;
    if version < SCHEMA_VERSION {
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| StoreError::sqlite("begin schema migration", e))?;
        tx.execute_batch(BASE_SCHEMA_SQL)
            .map_err(|e| StoreError::sqlite("migrate base schema", e))?;
        tx.execute_batch(FTS_TRIGGERS_V2_SQL)
            .map_err(|e| StoreError::sqlite("migrate fts5 triggers v2", e))?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)
            .map_err(|e| StoreError::sqlite("set user_version", e))?;
        tx.commit()
            .map_err(|e| StoreError::sqlite("commit schema migration", e))?;
    }
    Ok(conn)
}

fn collect_kv_rows(rows: &mut Rows<'_>) -> Result<Vec<(String, JsonValue, String)>, StoreError> {
    let mut out = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|e| StoreError::sqlite("kv_scan next", e))?
    {
        let k: String = row
            .get(0)
            .map_err(|e| StoreError::sqlite("kv_scan col 0", e))?;
        let raw: String = row
            .get(1)
            .map_err(|e| StoreError::sqlite("kv_scan col 1", e))?;
        let ts: String = row
            .get(2)
            .map_err(|e| StoreError::sqlite("kv_scan col 2", e))?;
        let val: JsonValue = serde_json::from_str(&raw)?;
        out.push((k, val, ts));
    }
    Ok(out)
}

fn sql_preview(sql: &str) -> String {
    let compact: String = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.len() <= 80 {
        compact
    } else {
        let mut end = 80;
        while !compact.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &compact[..end])
    }
}

fn json_to_sql_value(val: &JsonValue) -> SqlValue {
    match val {
        JsonValue::Null => SqlValue::Null,
        JsonValue::Bool(b) => SqlValue::Integer(i64::from(*b)),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                SqlValue::Integer(i)
            } else if let Some(f) = n.as_f64() {
                SqlValue::Real(f)
            } else {
                SqlValue::Text(n.to_string())
            }
        }
        JsonValue::String(s) => SqlValue::Text(s.clone()),
        JsonValue::Array(_) | JsonValue::Object(_) => SqlValue::Text(val.to_string()),
    }
}

fn sql_value_ref_to_json(val: ValueRef<'_>) -> JsonValue {
    match val {
        ValueRef::Null => JsonValue::Null,
        ValueRef::Integer(i) => JsonValue::Number(JsonNumber::from(i)),
        ValueRef::Real(f) => JsonNumber::from_f64(f).map_or(JsonValue::Null, JsonValue::Number),
        ValueRef::Text(bytes) => JsonValue::String(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => {
            JsonValue::Array(bytes.iter().map(|&b| JsonValue::from(b)).collect())
        }
    }
}

/// Compute the exclusive upper bound string for lexicographical UTF-8 prefix scans.
fn prefix_upper_bound(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(last) = chars.pop() {
        let mut code = u32::from(last).saturating_add(1);
        while code <= 0x10_FFFF {
            if let Some(next_ch) = char::from_u32(code) {
                chars.push(next_ch);
                return Some(chars.into_iter().collect());
            }
            code += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use serde_json::json;

    use super::*;

    fn unique_db_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir()
            .join(format!("rgr_store_{tag}_{}_{nanos}", std::process::id()))
            .join("rgr.db")
    }

    #[test]
    fn per_vm_sessions_isolate_transactions_over_wal_and_deduplicate_fts5_replaces() {
        let db_path = unique_db_path("wal_isolation");
        let shared = StoreHandle::new();
        let main_sess = shared.session();
        let worker_sess = shared.session();

        // Operations before `open` return StoreError::NotOpen
        assert!(matches!(
            main_sess.kv_get("b", "k"),
            Err(StoreError::NotOpen)
        ));

        main_sess.open(&db_path).expect("open WAL db");
        main_sess
            .kv_set("b", "base", &json!(1), "2026-12-11T00:00:00Z")
            .expect("write base");

        // Main session starts an uncommitted transaction; worker session must NOT see
        // uncommitted writes and must have its own independent connection.
        main_sess.begin_tx().expect("main begin");
        main_sess
            .kv_set("b", "uncommitted", &json!(99), "2026-12-11T00:00:01Z")
            .expect("write uncommitted");

        assert_eq!(
            worker_sess.kv_get("b", "base").expect("worker read base"),
            Some(json!(1))
        );
        assert_eq!(
            worker_sess
                .kv_get("b", "uncommitted")
                .expect("worker cannot see uncommitted"),
            None
        );

        main_sess.rollback_tx().expect("main rollback");
        assert_eq!(
            main_sess
                .kv_get("b", "uncommitted")
                .expect("rolled back cleanly"),
            None
        );

        // `INSERT OR REPLACE` must replace FTS5 row without duplicating via recursive_triggers + rowid.
        main_sess
            .exec(
                "INSERT INTO sessions(id, cwd, title, updated_at, created_at) VALUES (?, ?, ?, ?, ?)",
                &[
                    json!("s1"),
                    json!("."),
                    json!("Test"),
                    json!("2026-12-11T00:00:00Z"),
                    json!("2026-12-11T00:00:00Z"),
                ],
            )
            .expect("insert session");
        for text in ["alpha beta", "alpha gamma", "alpha delta"] {
            main_sess
                .exec(
                    "INSERT OR REPLACE INTO session_events(session_id, seq, event_type, ts, payload_json, searchable_text) VALUES (?, ?, ?, ?, ?, ?)",
                    &[
                        json!("s1"),
                        json!(1),
                        json!("user_message"),
                        json!("2026-12-11T00:00:02Z"),
                        json!({"text": text}),
                        json!(text),
                    ],
                )
                .expect("replace event");
        }
        let hits = worker_sess
            .query(
                "SELECT content FROM session_events_fts WHERE session_events_fts MATCH ?",
                &[json!("alpha")],
            )
            .expect("fts query");
        assert_eq!(hits.len(), 1, "expected 1 deduplicated FTS5 row: {hits:?}");
        assert_eq!(hits[0]["content"], json!("alpha delta"));

        // Invalid transaction calls return InvalidArgument cleanly
        assert!(matches!(
            main_sess.commit_tx(),
            Err(StoreError::InvalidArgument(_))
        ));
        assert!(matches!(
            main_sess.rollback_tx(),
            Err(StoreError::InvalidArgument(_))
        ));

        main_sess.close().expect("close");
        assert!(matches!(
            worker_sess.kv_get("b", "base"),
            Err(StoreError::NotOpen)
        ));

        if let Some(parent) = db_path.parent() {
            let _ = fs::remove_dir_all(parent);
        }
    }

    #[test]
    fn prefix_upper_bound_handles_ascii_unicode_and_max_scalar() {
        assert_eq!(prefix_upper_bound("nvda:"), Some("nvda;".to_owned()));
        assert_eq!(prefix_upper_bound("中"), Some("丮".to_owned()));
        assert_eq!(prefix_upper_bound("\u{10FFFF}"), None);
        assert_eq!(prefix_upper_bound("a\u{10FFFF}"), Some("b".to_owned()));
        assert_eq!(prefix_upper_bound(""), None);
    }
}

//! SQL databases next to the document store.
//!
//! Each database is one SQLite file, `<root>/sql/<name>.sqlite`, created by
//! the first write (`exec`) and listed, read and written over HTTP:
//! `GET /_db`, `POST /_db/{name}/_query`, `POST /_db/{name}/_exec`.
//!
//! The data directory is an EFS (NFS) volume, so the connection is set up for
//! a single writer on a network file system: rollback journal (`DELETE`, as
//! WAL needs shared memory that NFS cannot provide), `synchronous=FULL` (the
//! only durable level with a rollback journal), one connection per database
//! behind a mutex, and temp tables in memory because the root file system is
//! read-only. Run one replica, as for the document store.
//!
//! A request is one unit of work: `query` runs one read-only statement,
//! `exec` runs one statement with parameters or a batch without them. A
//! transaction left open at the end of a request is rolled back and reported
//! as an error, so no request ever inherits another's transaction.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::limits::Limit;
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::error::ApiError;

const DIR: &str = "sql";
const EXT: &str = "sqlite";
const MAX_NAME: usize = 64;
/// Rows returned by a query unless `max_rows` asks for fewer.
pub const DEFAULT_MAX_ROWS: usize = 1_000;
/// Upper bound for `max_rows`.
pub const MAX_ROWS: usize = 10_000;
/// Rows stop being added once the serialized rows pass this size.
pub const MAX_RESULT_BYTES: usize = 1024 * 1024;
/// A statement running longer than this is interrupted.
pub const STATEMENT_TIMEOUT: Duration = Duration::from_secs(30);
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Databases {
    dir: PathBuf,
    timeout: Duration,
    open: Mutex<BTreeMap<String, Arc<Mutex<Connection>>>>,
}

impl Databases {
    /// Databases are opened on first use; `<root>/sql` appears with the first
    /// one created.
    pub fn open(root: impl AsRef<Path>) -> std::io::Result<Databases> {
        let dir = root.as_ref().join(DIR);
        Ok(Databases {
            dir,
            timeout: STATEMENT_TIMEOUT,
            open: Mutex::new(BTreeMap::new()),
        })
    }

    /// Overrides the statement timeout (tests).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Names of the databases on disk, sorted.
    pub fn list(&self) -> Result<Vec<(String, u64)>, ApiError> {
        let mut out = Vec::new();
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(ApiError::io(e)),
        };
        for entry in entries {
            let entry = entry.map_err(ApiError::io)?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some(EXT) {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if validate_name(name).is_err() {
                continue;
            }
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            out.push((name.to_string(), size));
        }
        out.sort();
        Ok(out)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.{EXT}"))
    }

    /// The connection for `name`. With `create` false a database that does
    /// not exist yet is `404 database_not_found_exception`.
    fn connection(&self, name: &str, create: bool) -> Result<Arc<Mutex<Connection>>, ApiError> {
        validate_name(name)?;
        let mut open = lock(&self.open);
        if let Some(conn) = open.get(name) {
            return Ok(conn.clone());
        }
        let path = self.path(name);
        if !create && !path.exists() {
            return Err(database_not_found(name));
        }
        fs::create_dir_all(&self.dir).map_err(ApiError::io)?;
        let conn = open_connection(&path)
            .map_err(|e| ApiError::internal(format!("cannot open database [{name}]: {e}")))?;
        let conn = Arc::new(Mutex::new(conn));
        open.insert(name.to_string(), conn.clone());
        Ok(conn)
    }

    /// Runs one read-only statement and returns its rows.
    pub fn query(&self, name: &str, req: &SqlRequest) -> Result<Value, ApiError> {
        let started = Instant::now();
        let max_rows = match req.max_rows {
            None => DEFAULT_MAX_ROWS,
            Some(n) if (1..=MAX_ROWS as i64).contains(&n) => n as usize,
            Some(_) => {
                return Err(ApiError::bad_request(
                    "illegal_argument_exception",
                    format!("[max_rows] must be between 1 and {MAX_ROWS}"),
                ))
            }
        };
        let params = bind_params(req.params.as_deref())?;
        let conn = self.connection(name, false)?;
        let conn = lock(&conn);
        self.arm_timeout(&conn)?;

        // `stmt.readonly()` is about the file, not the connection: SQLite calls
        // `PRAGMA query_only = ON` read-only and applies it while preparing.
        conn.authorizer(Some(refuse_settings)).map_err(sql_error)?;
        let prepared = conn.prepare(&req.sql);
        conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
            .map_err(sql_error)?;
        let mut stmt = prepared.map_err(sql_error)?;
        if !stmt.readonly() {
            return Err(ApiError::bad_request(
                "illegal_argument_exception",
                "_query runs read-only statements; use _exec to change data",
            ));
        }
        let columns: Vec<String> = stmt.column_names().iter().map(|c| c.to_string()).collect();
        let mut rows = stmt
            .query(rusqlite::params_from_iter(params.iter()))
            .map_err(sql_error)?;

        let mut out = Vec::new();
        let mut bytes = 0usize;
        let mut truncated = false;
        while let Some(row) = rows.next().map_err(sql_error)? {
            if out.len() == max_rows {
                truncated = true;
                break;
            }
            let mut values = Vec::with_capacity(columns.len());
            for i in 0..columns.len() {
                values.push(to_json(row.get_ref(i).map_err(sql_error)?));
            }
            let row = Value::Array(values);
            bytes += serde_json::to_vec(&row).map(|v| v.len()).unwrap_or(0);
            if bytes > MAX_RESULT_BYTES && !out.is_empty() {
                truncated = true;
                break;
            }
            out.push(row);
        }
        drop(rows);
        drop(stmt);
        ensure_autocommit(&conn)?;

        Ok(json!({
            "took": started.elapsed().as_millis() as u64,
            "columns": columns,
            "rows": out,
            "row_count": out.len(),
            "truncated": truncated,
        }))
    }

    /// Runs one statement with `params`, or a batch of statements without
    /// them, creating the database if needed.
    pub fn exec(&self, name: &str, req: &SqlRequest) -> Result<Value, ApiError> {
        let started = Instant::now();
        if req.max_rows.is_some() {
            return Err(ApiError::bad_request(
                "illegal_argument_exception",
                "[max_rows] applies to _query only",
            ));
        }
        let params = bind_params(req.params.as_deref())?;
        let conn = self.connection(name, true)?;
        let mut conn = lock(&conn);
        let changed_settings = Arc::new(AtomicBool::new(false));
        let seen = changed_settings.clone();
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if sets_pragma(&ctx.action) {
                seen.store(true, Ordering::Relaxed);
            }
            Authorization::Allow
        }))
        .map_err(sql_error)?;
        let result = self.exec_on(&conn, req, &params, started);
        conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
            .map_err(sql_error)?;
        if changed_settings.load(Ordering::Relaxed) {
            // Settings belong to the connection, which the next request shares.
            *conn = open_connection(&self.path(name))
                .map_err(|e| ApiError::internal(format!("cannot reopen database [{name}]: {e}")))?;
        }
        result
    }

    fn exec_on(
        &self,
        conn: &Connection,
        req: &SqlRequest,
        params: &[SqlValue],
        started: Instant,
    ) -> Result<Value, ApiError> {
        self.arm_timeout(conn)?;

        let before = conn.total_changes();
        reset_last_insert_rowid(conn);
        let result = if req.params.is_some() {
            conn.prepare(&req.sql)
                .and_then(|mut s| s.execute(rusqlite::params_from_iter(params.iter())))
                .map(|_| ())
        } else {
            conn.execute_batch(&req.sql)
        };
        if let Err(e) = result {
            // A failed batch can stop half-way inside its own BEGIN.
            let _ = ensure_autocommit(conn);
            return Err(sql_error(e));
        }
        ensure_autocommit(conn)?;

        Ok(json!({
            "took": started.elapsed().as_millis() as u64,
            "rows_affected": conn.total_changes() - before,
            "last_insert_rowid": conn.last_insert_rowid(),
        }))
    }

    /// Interrupts the next statement once it has run for `self.timeout`.
    fn arm_timeout(&self, conn: &Connection) -> Result<(), ApiError> {
        let deadline = Instant::now() + self.timeout;
        conn.progress_handler(1_000, Some(move || Instant::now() >= deadline))
            .map_err(sql_error)
    }
}

/// Request body of `_query` and `_exec`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SqlRequest {
    pub sql: String,
    /// Positional parameters for `?` / `?N`. Objects and arrays are bound as
    /// their JSON text, booleans as 0/1.
    pub params: Option<Vec<Value>>,
    pub max_rows: Option<i64>,
}

fn open_connection(path: &Path) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    // WAL needs shared memory between processes, which NFS (EFS) cannot
    // provide; the rollback journal works with one writer. The mode is
    // stored in the file, so it is set and read back on every open.
    let mode: String =
        conn.pragma_update_and_check(None, "journal_mode", "DELETE", |r| r.get(0))?;
    if !mode.eq_ignore_ascii_case("delete") {
        return Err(rusqlite::Error::InvalidParameterName(format!(
            "journal_mode is {mode}, expected delete"
        )));
    }
    // NORMAL is only durable under WAL.
    conn.pragma_update(None, "synchronous", "FULL")?;
    // The root file system is read-only; sorts and temp tables stay in memory.
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    // Databases are reachable only by name: no ATTACH of other files.
    conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)?;
    Ok(conn)
}

/// SQLite keeps the last inserted rowid per connection, across requests and
/// through rollbacks, so a DELETE would otherwise report the rowid of an
/// earlier request's insert, even one that was rolled back. Clearing it
/// before each `_exec` makes `last_insert_rowid` this request's own: the rowid
/// of the last INSERT it ran, or 0 when it ran none.
fn reset_last_insert_rowid(conn: &Connection) {
    // SAFETY: the handle belongs to `conn`, which the caller holds locked for
    // the whole call, and this setter only writes one integer on it.
    unsafe { rusqlite::ffi::sqlite3_set_last_insert_rowid(conn.handle(), 0) }
}

/// Pragmas whose argument selects what to report instead of setting something.
const REPORTING_PRAGMAS: &[&str] = &[
    "foreign_key_check",
    "foreign_key_list",
    "index_info",
    "index_list",
    "index_xinfo",
    "integrity_check",
    "quick_check",
    "table_info",
    "table_list",
    "table_xinfo",
];

fn sets_pragma(action: &AuthAction<'_>) -> bool {
    matches!(action, AuthAction::Pragma { pragma_name, pragma_value: Some(_) }
        if !REPORTING_PRAGMAS.iter().any(|p| pragma_name.eq_ignore_ascii_case(p)))
}

fn refuse_settings(ctx: AuthContext<'_>) -> Authorization {
    if sets_pragma(&ctx.action) {
        Authorization::Deny
    } else {
        Authorization::Allow
    }
}

/// Rolls back a transaction the request left open.
fn ensure_autocommit(conn: &Connection) -> Result<(), ApiError> {
    if conn.is_autocommit() {
        return Ok(());
    }
    // The deadline may have passed already; let the rollback finish.
    let _ = conn.progress_handler(0, None::<fn() -> bool>);
    conn.execute_batch("ROLLBACK").map_err(sql_error)?;
    Err(ApiError::bad_request(
        "illegal_argument_exception",
        "a transaction was left open and has been rolled back; BEGIN and COMMIT in the same _exec batch",
    ))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn validate_name(name: &str) -> Result<(), ApiError> {
    let ok = !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        && name.as_bytes()[0].is_ascii_alphanumeric();
    if ok {
        Ok(())
    } else {
        Err(ApiError::bad_request(
            "invalid_database_name_exception",
            format!(
                "Invalid database name [{name}], must be 1-{MAX_NAME} of [a-z0-9_-] starting with a letter or digit"
            ),
        ))
    }
}

fn database_not_found(name: &str) -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "database_not_found_exception",
        format!("no such database [{name}]"),
    )
}

fn bind_params(params: Option<&[Value]>) -> Result<Vec<SqlValue>, ApiError> {
    params
        .unwrap_or_default()
        .iter()
        .map(|v| {
            Ok(match v {
                Value::Null => SqlValue::Null,
                Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
                Value::Number(n) => match (n.as_i64(), n.as_f64()) {
                    (Some(i), _) => SqlValue::Integer(i),
                    (None, Some(f)) => SqlValue::Real(f),
                    _ => {
                        return Err(ApiError::bad_request(
                            "illegal_argument_exception",
                            format!("parameter {n} does not fit a 64-bit integer or a double"),
                        ))
                    }
                },
                Value::String(s) => SqlValue::Text(s.clone()),
                Value::Array(_) | Value::Object(_) => SqlValue::Text(v.to_string()),
            })
        })
        .collect()
}

fn to_json(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => {
            let mut m = Map::new();
            m.insert(
                "$base64".into(),
                Value::String(base64::engine::general_purpose::STANDARD.encode(b)),
            );
            Value::Object(m)
        }
    }
}

fn sql_error(e: rusqlite::Error) -> ApiError {
    match &e {
        rusqlite::Error::SqliteFailure(f, _) => match f.code {
            ErrorCode::OperationInterrupted => ApiError::new(
                StatusCode::GATEWAY_TIMEOUT,
                "timeout_exception",
                "statement interrupted after the time limit",
            ),
            ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "database_busy_exception",
                e.to_string(),
            ),
            ErrorCode::ConstraintViolation => ApiError::new(
                StatusCode::CONFLICT,
                "constraint_violation_exception",
                e.to_string(),
            ),
            ErrorCode::DiskFull
            | ErrorCode::SystemIoFailure
            | ErrorCode::DatabaseCorrupt
            | ErrorCode::CannotOpen
            | ErrorCode::NotADatabase
            | ErrorCode::ReadOnly
            | ErrorCode::OutOfMemory => ApiError::internal(format!("sqlite: {e}")),
            _ => ApiError::bad_request("sql_exception", e.to_string()),
        },
        rusqlite::Error::SqlInputError { .. } => {
            ApiError::bad_request("sql_exception", e.to_string())
        }
        rusqlite::Error::MultipleStatement => ApiError::bad_request(
            "sql_exception",
            "only one statement is allowed here; send a batch to _exec without params",
        ),
        rusqlite::Error::ExecuteReturnedResults => ApiError::bad_request(
            "sql_exception",
            "statement returns rows; use _query, or send it without params as a batch",
        ),
        rusqlite::Error::InvalidParameterCount(..) | rusqlite::Error::InvalidParameterName(_) => {
            ApiError::bad_request("sql_exception", e.to_string())
        }
        _ => ApiError::internal(format!("sqlite: {e}")),
    }
}

// ------------------------------------------------------------------ HTTP

type DbState = Arc<Databases>;

/// Routes under `/_db`. Index names cannot start with `_`, so these never
/// shadow an index.
pub fn routes(dbs: Arc<Databases>) -> Router {
    Router::new()
        .route("/_db", get(list))
        .route("/_db/{name}/_query", post(query))
        .route("/_db/{name}/_exec", post(exec))
        .with_state(dbs)
}

async fn list(State(dbs): State<DbState>) -> Result<Json<Value>, ApiError> {
    let dbs = tokio::task::spawn_blocking(move || dbs.list())
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;
    Ok(Json(Value::Array(
        dbs.into_iter()
            .map(|(name, size)| json!({"database": name, "size_bytes": size}))
            .collect(),
    )))
}

fn parse(body: &Bytes) -> Result<SqlRequest, ApiError> {
    serde_json::from_slice(body).map_err(|e| {
        ApiError::bad_request("parsing_exception", format!("invalid request body: {e}"))
    })
}

async fn query(
    State(dbs): State<DbState>,
    UrlPath(name): UrlPath<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let req = parse(&body)?;
    run(move || dbs.query(&name, &req)).await
}

async fn exec(
    State(dbs): State<DbState>,
    UrlPath(name): UrlPath<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let req = parse(&body)?;
    run(move || dbs.exec(&name, &req)).await
}

async fn run(
    f: impl FnOnce() -> Result<Value, ApiError> + Send + 'static,
) -> Result<Response, ApiError> {
    let value = tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))??;
    Ok(Json(value).into_response())
}

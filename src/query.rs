//! Read-only SQL for dashboards and agents.

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde::Serialize;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct QueryOpts {
    pub max_rows: usize,
    pub max_bytes: usize,
    pub timeout: Duration,
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    pub bucket_ms: Option<i64>,
}

impl Default for QueryOpts {
    fn default() -> Self {
        QueryOpts {
            max_rows: 10_000,
            max_bytes: 16 * 1024 * 1024,
            timeout: Duration::from_secs(5),
            from_ms: None,
            to_ms: None,
            bucket_ms: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<serde_json::Value>>,
    pub truncated: bool,
    pub elapsed_ms: u64,
}

#[derive(Debug)]
pub enum QueryError {
    Denied(String),
    Timeout,
    Sql(String),
}

impl std::fmt::Display for QueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QueryError::Denied(m) => write!(f, "denied: {m}"),
            QueryError::Timeout => write!(f, "query timed out"),
            QueryError::Sql(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for QueryError {}

impl From<rusqlite::Error> for QueryError {
    fn from(e: rusqlite::Error) -> Self {
        match &e {
            rusqlite::Error::SqliteFailure(f, msg) if f.code == ErrorCode::AuthorizationForStatementDenied => {
                QueryError::Denied(msg.clone().unwrap_or_else(|| "not authorized".into()))
            }
            rusqlite::Error::SqliteFailure(f, _) if f.code == ErrorCode::OperationInterrupted => QueryError::Timeout,
            rusqlite::Error::SqliteFailure(f, msg) if f.code == ErrorCode::ReadOnly => {
                QueryError::Denied(msg.clone().unwrap_or_else(|| "read-only".into()))
            }
            _ => QueryError::Sql(e.to_string()),
        }
    }
}

// These only read schema or change-counter metadata; never a writable setting.
const SCHEMA_PRAGMAS: [&str; 9] = [
    "table_info",
    "table_xinfo",
    "table_list",
    "index_list",
    "index_info",
    "index_xinfo",
    "foreign_key_list",
    "function_list",
    "data_version",
];

fn authorize(ctx: AuthContext<'_>) -> Authorization {
    match ctx.action {
        AuthAction::Select | AuthAction::Read { .. } | AuthAction::Recursive => Authorization::Allow,
        AuthAction::Function { function_name } if !function_name.eq_ignore_ascii_case("load_extension") => Authorization::Allow,
        AuthAction::Pragma { pragma_name, .. } if SCHEMA_PRAGMAS.iter().any(|p| p.eq_ignore_ascii_case(pragma_name)) => {
            Authorization::Allow
        }
        _ => Authorization::Deny,
    }
}

/// Opens a connection that can only read. Readers are opened per request, so memory a query
/// pulls in goes away with the connection.
pub fn open_reader(path: &Path) -> rusqlite::Result<Connection> {
    reader(path, None)
}

pub fn open_project_reader(path: &Path, root: &Path) -> rusqlite::Result<Connection> {
    let key = crate::project::key(root).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    reader(path, Some(key))
}

fn reader(path: &Path, project: Option<String>) -> rusqlite::Result<Connection> {
    // Not SQLITE_OPEN_READ_ONLY: a read-only handle cannot open a WAL database whose -shm file is
    // gone. query_only and the authorizer stop writes instead.
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.execute_batch("PRAGMA busy_timeout=2000; PRAGMA mmap_size=0; PRAGMA temp_store=FILE; PRAGMA cache_size=-512;")?;
    if let Some(key) = project {
        conn.execute_batch("CREATE TEMP TABLE scope(key TEXT NOT NULL)")?;
        conn.execute("INSERT INTO scope VALUES (?)", [key])?;
        conn.execute_batch("
            CREATE TEMP VIEW project_runs AS
              SELECT *, json_extract(attrs,'$.failedTools') AS failures,
                        json_extract(attrs,'$.tools') AS tools
              FROM main.spans WHERE service='t3' AND name='run' AND parent_span_id=''
                AND json_extract(attrs,'$.project')=(SELECT key FROM temp.scope);
            CREATE TEMP VIEW project_actions AS
              SELECT s.trace_id,s.session_id,s.span_id,s.start_ms,s.end_ms,s.name,s.status_code,
                     json_extract(s.attrs,'$.kind') AS kind,json_extract(s.attrs,'$.ordinal') AS ordinal,
                     json_extract(s.attrs,'$.input') AS input,json_extract(s.attrs,'$.output') AS output,
                     json_extract(s.attrs,'$.text') AS message,json_extract(s.attrs,'$.exitCode') AS exit_code,
                     json_extract(s.attrs,'$.status') AS tool_status,
                     json_extract(s.attrs,'$.exitSource') AS exit_source,
                     json_extract(s.attrs,'$.commandOutcome') AS command_outcome,
                     json_extract(s.attrs,'$.testRunner') AS test_runner,
                     json_extract(s.attrs,'$.testKey') AS test_key,
                     json_extract(r.attrs,'$.provider') AS provider,
                     json_extract(s.attrs,'$.phase') AS phase,
                     json_extract(s.attrs,'$.fileName') AS file_name,
                     json_extract(s.attrs,'$.operation') AS file_operation,
                     json_extract(s.attrs,'$.additions') AS additions,
                     json_extract(s.attrs,'$.deletions') AS deletions,
                     json_extract(s.attrs,'$.diff') AS diff,
                     json_extract(s.attrs,'$.childThread') AS child_thread
              FROM main.spans s JOIN project_runs r ON r.trace_id=s.trace_id
              WHERE s.service='t3' AND json_extract(s.attrs,'$.kind') IS NOT NULL;
            ")?;
        for (view, table) in [("project_events", "events"), ("project_spans", "spans"), ("project_metrics", "metric_points")] {
            conn.execute_batch(&format!("CREATE TEMP VIEW {view} AS
              SELECT * FROM main.{table} WHERE coalesce(
                json_extract(attrs,'$.agent_ops.project')=(SELECT key FROM temp.scope),
                session_id IN (SELECT session_id FROM project_runs))"))?;
        }
    }
    conn.execute_batch("PRAGMA query_only=1;")?;
    conn.authorizer(Some(authorize));
    Ok(conn)
}

fn value_bytes(v: &ValueRef<'_>) -> usize {
    match v {
        ValueRef::Null => 4,
        ValueRef::Integer(_) => 8,
        ValueRef::Real(_) => 12,
        ValueRef::Text(t) => t.len() + 2,
        ValueRef::Blob(_) => 16,
    }
}

fn to_json(v: ValueRef<'_>) -> serde_json::Value {
    match v {
        ValueRef::Null => serde_json::Value::Null,
        ValueRef::Integer(i) => i.into(),
        ValueRef::Real(f) => serde_json::Number::from_f64(f).map(serde_json::Value::Number).unwrap_or(serde_json::Value::Null),
        ValueRef::Text(t) => serde_json::Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => serde_json::Value::String(format!("<{} bytes>", b.len())),
    }
}

pub fn run(conn: &Connection, sql: &str, o: &QueryOpts) -> Result<QueryResult, QueryError> {
    run_with_params(conn, sql, o, &Default::default())
}

pub(crate) fn run_with_params(
    conn: &Connection,
    sql: &str,
    o: &QueryOpts,
    params: &std::collections::HashMap<String, String>,
) -> Result<QueryResult, QueryError> {
    let started = Instant::now();
    let deadline = started + o.timeout;
    conn.progress_handler(2_000, Some(move || Instant::now() > deadline));
    let out = run_inner(conn, sql, o, started, params);
    conn.progress_handler(0, None::<fn() -> bool>);
    out
}

fn run_inner(
    conn: &Connection,
    sql: &str,
    o: &QueryOpts,
    started: Instant,
    params: &std::collections::HashMap<String, String>,
) -> Result<QueryResult, QueryError> {
    use rusqlite::fallible_iterator::FallibleIterator;
    let mut batch = rusqlite::Batch::new(conn, sql);
    let mut st = batch.next()?.ok_or_else(|| QueryError::Sql("empty query".into()))?;
    if batch.next()?.is_some() {
        return Err(QueryError::Denied("expected one statement".into()));
    }
    if !st.readonly() {
        return Err(QueryError::Denied("statement writes".into()));
    }
    let defaults = [(":from", o.from_ms.unwrap_or(0)), (":to", o.to_ms.unwrap_or(i64::MAX)), (":bucket", o.bucket_ms.unwrap_or(60_000).max(1))];
    for (name, val) in defaults {
        if let Some(idx) = st.parameter_index(name)? {
            st.raw_bind_parameter(idx, val)?;
        }
    }
    for (key, value) in params {
        let name = format!(":filter_{key}");
        if let Some(idx) = st.parameter_index(&name)? {
            st.raw_bind_parameter(idx, value)?;
        }
    }
    let columns: Vec<String> = st.column_names().iter().map(|s| s.to_string()).collect();
    let n = columns.len();
    let mut rows = Vec::new();
    let mut truncated = false;
    let mut approx_bytes = 0usize;
    let mut it = st.raw_query();
    while let Some(row) = it.next()? {
        if rows.len() >= o.max_rows {
            truncated = true;
            break;
        }
        let mut out = Vec::with_capacity(n);
        let mut row_bytes = 2usize;
        for c in 0..n {
            let v = row.get_ref(c)?;
            row_bytes += value_bytes(&v) + 1;
            out.push(to_json(v));
        }
        if o.max_bytes > 0 && !rows.is_empty() && approx_bytes + row_bytes > o.max_bytes {
            truncated = true;
            break;
        }
        approx_bytes += row_bytes;
        rows.push(out);
    }
    Ok(QueryResult { columns, rows, truncated, elapsed_ms: started.elapsed().as_millis() as u64 })
}

/// Parses "90s", "15m", "6h", "7d" into milliseconds.
pub fn parse_duration_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit())?);
    let n: i64 = num.parse().ok()?;
    let mult = match unit {
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return None,
    };
    n.checked_mul(mult)
}

mod common;
use common::*;

use agent_ops::convert::logs_to_events;
use agent_ops::query::{open_reader, run, QueryError, QueryOpts};
use agent_ops::store::{Batch, Store};
use std::time::Duration;

fn seeded(name: &str) -> std::path::PathBuf {
    let path = temp_db(name);
    let mut st = Store::open(&path).unwrap();
    let recs = (0..50).map(|k| cc_api_request(60_000 * k, "s1", "opus", k, k, k, 0.01, 10.0)).collect();
    st.write(Batch { events: logs_to_events(&logs("claude-code", recs), 0), ..Default::default() }).unwrap();
    path
}

#[test]
fn select_returns_columns_and_json_rows() {
    let p = seeded("q-select");
    let c = open_reader(&p).unwrap();
    let r = run(&c, "SELECT model, sum(requests) AS n, sum(cost_usd) AS usd FROM api_minute GROUP BY model", &QueryOpts::default()).unwrap();
    assert_eq!(r.columns, vec!["model", "n", "usd"]);
    assert_eq!(r.rows[0][0], "opus");
    assert_eq!(r.rows[0][1], 50);
    assert!(!r.truncated);
}

#[test]
fn time_params_bind_when_present_and_are_optional() {
    let p = seeded("q-params");
    let c = open_reader(&p).unwrap();
    let opts = QueryOpts { from_ms: Some(60_000 * 10), to_ms: Some(60_000 * 19), bucket_ms: Some(300_000), ..Default::default() };
    let r = run(&c, "SELECT count(*) FROM api_minute WHERE bucket_ms BETWEEN :from AND :to", &opts).unwrap();
    assert_eq!(r.rows[0][0], 10);
    let r = run(&c, "SELECT (bucket_ms / :bucket) * :bucket AS t, count(*) FROM api_minute WHERE bucket_ms BETWEEN :from AND :to GROUP BY t", &opts).unwrap();
    assert_eq!(r.rows.len(), 2);
    // No params in SQL: still fine.
    assert!(run(&c, "SELECT 1", &opts).is_ok());
}

#[test]
fn writes_ddl_attach_and_writable_pragmas_are_denied() {
    let p = seeded("q-deny");
    let c = open_reader(&p).unwrap();
    for sql in [
        "INSERT INTO events(ts_ms, service, event_name, attrs) VALUES (1,'x','y','{}')",
        "DELETE FROM events",
        "UPDATE events SET model='x'",
        "DROP TABLE events",
        "CREATE TABLE t(x)",
        "ATTACH DATABASE '/tmp/x.db' AS x",
        "PRAGMA journal_mode=DELETE",
        "PRAGMA writable_schema=1",
        "VACUUM",
    ] {
        let e = run(&c, sql, &QueryOpts::default()).unwrap_err();
        assert!(matches!(e, QueryError::Denied(_) | QueryError::Sql(_)), "{sql}: {e:?}");
    }
    let n: i64 = c.query_row("SELECT count(*) FROM events", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 50, "nothing was deleted");
}

#[test]
fn schema_inspection_pragmas_are_allowed() {
    let p = seeded("q-pragma");
    let c = open_reader(&p).unwrap();
    let r = run(&c, "SELECT name FROM pragma_table_info('api_minute')", &QueryOpts::default()).unwrap();
    assert!(r.rows.iter().any(|row| row[0] == "cost_usd"));
    assert!(run(&c, "SELECT name FROM sqlite_schema WHERE type='table'", &QueryOpts::default()).is_ok());
}

#[test]
fn multiple_statements_are_rejected() {
    let p = seeded("q-multi");
    let c = open_reader(&p).unwrap();
    assert!(run(&c, "SELECT 1; SELECT 2", &QueryOpts::default()).is_err());
    assert!(run(&c, "SELECT ';'; -- trailing comment", &QueryOpts::default()).is_ok());
    assert!(run(&c, "SELECT 1; DELETE FROM events", &QueryOpts::default()).is_err());
}

#[test]
fn row_cap_truncates() {
    let p = seeded("q-cap");
    let c = open_reader(&p).unwrap();
    let r = run(&c, "SELECT * FROM events", &QueryOpts { max_rows: 7, ..Default::default() }).unwrap();
    assert_eq!(r.rows.len(), 7);
    assert!(r.truncated);
}

#[test]
fn byte_cap_truncates_wide_results() {
    let p = seeded("q-bytes");
    let c = open_reader(&p).unwrap();
    let r = run(&c, "SELECT * FROM events", &QueryOpts { max_rows: 1000, max_bytes: 500, ..Default::default() }).unwrap();
    assert!(!r.rows.is_empty() && r.rows.len() < 50);
    assert!(r.truncated);
}

#[test]
fn runaway_query_times_out() {
    let p = seeded("q-timeout");
    let c = open_reader(&p).unwrap();
    let sql = "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n) SELECT count(*) FROM n";
    let e = run(&c, sql, &QueryOpts { timeout: Duration::from_millis(200), ..Default::default() }).unwrap_err();
    assert!(matches!(e, QueryError::Timeout), "{e:?}");
    // The connection is still usable afterwards.
    assert!(run(&c, "SELECT 1", &QueryOpts::default()).is_ok());
}

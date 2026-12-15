//! SQLite storage. One writer owns this; readers open their own connections (see `query`).

use crate::delta::{DeltaTracker, Last};
use crate::model::{Event, MetricPoint, RawPoint, Span};
use crate::rollup::{rollup, Grain};
use rusqlite::{params, Connection, Transaction};
use std::path::Path;

const DAY_MS: i64 = 86_400_000;

#[derive(Debug, Default, Clone)]
pub struct Batch {
    pub events: Vec<Event>,
    pub points: Vec<RawPoint>,
    pub spans: Vec<Span>,
}

impl Batch {
    pub fn rows(&self) -> usize {
        self.events.len() + self.points.len() + self.spans.len()
    }
    pub fn append(&mut self, mut other: Batch) {
        self.events.append(&mut other.events);
        self.points.append(&mut other.points);
        self.spans.append(&mut other.spans);
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Retention {
    pub raw_days: i64,
    pub minute_days: i64,
    pub hour_days: i64,
}

impl Default for Retention {
    fn default() -> Self {
        Retention { raw_days: 7, minute_days: 90, hour_days: 400 }
    }
}

#[derive(Debug, Default)]
pub struct PruneStats {
    pub events: usize,
    pub metric_points: usize,
    pub spans: usize,
    pub minute_rows: usize,
    pub hour_rows: usize,
}

pub fn schema_sql() -> String {
    let mut s = String::from(
        "
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
INSERT OR IGNORE INTO meta VALUES ('schema_version', '1');

-- Last value of each cumulative series, so deltas stay correct across restarts.
CREATE TABLE IF NOT EXISTS delta_state (
  series_key TEXT PRIMARY KEY, start_ms INTEGER NOT NULL, value REAL NOT NULL, seen_ms INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS events (
  ts_ms INTEGER NOT NULL,
  service TEXT NOT NULL,
  event_name TEXT NOT NULL,
  session_id TEXT,
  model TEXT,
  tool_name TEXT,
  success INTEGER,
  duration_ms REAL,
  input_tokens INTEGER,
  output_tokens INTEGER,
  cache_read_tokens INTEGER,
  cache_creation_tokens INTEGER,
  cost_usd REAL,
  attrs TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS events_ts ON events(ts_ms);
CREATE INDEX IF NOT EXISTS events_session_ts ON events(session_id, ts_ms);

CREATE TABLE IF NOT EXISTS metric_points (
  ts_ms INTEGER NOT NULL,
  service TEXT NOT NULL,
  name TEXT NOT NULL,
  session_id TEXT,
  model TEXT,
  kind TEXT,
  value REAL NOT NULL,
  is_gauge INTEGER NOT NULL,
  attrs TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS metric_points_ts ON metric_points(ts_ms);

CREATE TABLE IF NOT EXISTS skill_day (
  day_ms INTEGER NOT NULL, skill TEXT NOT NULL, provider TEXT NOT NULL, model TEXT NOT NULL,
  runs INTEGER NOT NULL, invoked INTEGER NOT NULL, completed INTEGER NOT NULL, failed INTEGER NOT NULL,
  duration_ms INTEGER NOT NULL, tools INTEGER NOT NULL, failed_tools INTEGER NOT NULL,
  PRIMARY KEY(day_ms,skill,provider,model)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS spans (
  trace_id TEXT NOT NULL,
  span_id TEXT NOT NULL,
  parent_span_id TEXT NOT NULL,
  service TEXT NOT NULL,
  name TEXT NOT NULL,
  start_ms INTEGER NOT NULL,
  end_ms INTEGER NOT NULL,
  status_code INTEGER NOT NULL,
  session_id TEXT,
  attrs TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS spans_start ON spans(start_ms);
CREATE INDEX IF NOT EXISTS spans_trace ON spans(trace_id);
CREATE INDEX IF NOT EXISTS spans_session ON spans(session_id,start_ms) WHERE session_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS events_trace ON events(json_extract(attrs,'$.trace_id'))
  WHERE json_extract(attrs,'$.trace_id') IS NOT NULL;
",
    );
    for g in ["minute", "hour"] {
        s.push_str(&format!(
            "
CREATE TABLE IF NOT EXISTS api_{g} (
  bucket_ms INTEGER NOT NULL, service TEXT NOT NULL, session_id TEXT NOT NULL, model TEXT NOT NULL,
  requests INTEGER NOT NULL, errors INTEGER NOT NULL,
  input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL,
  cache_read_tokens INTEGER NOT NULL, cache_creation_tokens INTEGER NOT NULL,
  cost_usd REAL NOT NULL, duration_ms_sum REAL NOT NULL,
  PRIMARY KEY (bucket_ms, service, session_id, model)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS tool_{g} (
  bucket_ms INTEGER NOT NULL, service TEXT NOT NULL, session_id TEXT NOT NULL, tool_name TEXT NOT NULL,
  calls INTEGER NOT NULL, failures INTEGER NOT NULL, duration_ms_sum REAL NOT NULL,
  PRIMARY KEY (bucket_ms, service, session_id, tool_name)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS latency_{g} (
  bucket_ms INTEGER NOT NULL, service TEXT NOT NULL, model TEXT NOT NULL, le_ms INTEGER NOT NULL,
  count INTEGER NOT NULL,
  PRIMARY KEY (bucket_ms, service, model, le_ms)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS metric_{g} (
  bucket_ms INTEGER NOT NULL, service TEXT NOT NULL, name TEXT NOT NULL, session_id TEXT NOT NULL,
  model TEXT NOT NULL, kind TEXT NOT NULL, value REAL NOT NULL,
  PRIMARY KEY (bucket_ms, service, name, session_id, model, kind)
) WITHOUT ROWID;
"
        ));
    }
    s.push_str(
        "
CREATE VIEW IF NOT EXISTS sessions AS
SELECT session_id, service,
       min(bucket_ms) AS first_seen_ms, max(bucket_ms) AS last_seen_ms,
       sum(requests) AS requests, sum(errors) AS errors,
       sum(input_tokens) AS input_tokens, sum(output_tokens) AS output_tokens,
       sum(cache_read_tokens) AS cache_read_tokens, sum(cost_usd) AS cost_usd
FROM api_hour WHERE session_id <> '' GROUP BY session_id, service;
",
    );
    s
}

pub struct Store {
    conn: Connection,
    tracker: DeltaTracker,
}

fn json(m: &serde_json::Map<String, serde_json::Value>) -> String {
    serde_json::Value::Object(m.clone()).to_string()
}

impl Store {
    pub fn open(path: &Path) -> rusqlite::Result<Store> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut conn = Connection::open(path)?;
        // auto_vacuum only takes effect before the first table exists.
        conn.execute_batch(
            "PRAGMA auto_vacuum=INCREMENTAL;
             PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA busy_timeout=5000;
             PRAGMA mmap_size=0;
             PRAGMA temp_store=FILE;",
        )?;
        conn.execute_batch(&schema_sql())?;
        crate::redact::migrate(&mut conn)?;
        let state: Vec<(String, Last)> = conn
            .prepare("SELECT series_key, start_ms, value, seen_ms FROM delta_state")?
            .query_map([], |r| Ok((r.get(0)?, Last { start_ms: r.get(1)?, value: r.get(2)?, seen_ms: r.get(3)? })))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Store { conn, tracker: DeltaTracker::from_state(state) })
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Writes raw rows and folds them into the minute and hour rollups in one transaction.
    pub fn write(&mut self, batch: Batch) -> rusqlite::Result<usize> {
        let staged = self.tracker.stage(batch.points);
        let points: &[MetricPoint] = &staged.points;
        let tx = self.conn.transaction()?;
        insert_events(&tx, &batch.events)?;
        insert_points(&tx, points)?;
        insert_spans(&tx, &batch.spans)?;
        for g in [Grain::Minute, Grain::Hour] {
            upsert_rollups(&tx, &batch.events, points, g)?;
        }
        {
            let mut st = tx.prepare_cached("INSERT OR REPLACE INTO delta_state VALUES (?1, ?2, ?3, ?4)")?;
            for (k, l) in &staged.updates {
                st.execute(params![k, l.start_ms, l.value, l.seen_ms])?;
            }
        }
        tx.commit()?;
        let n = batch.events.len() + points.len() + batch.spans.len();
        self.tracker.commit(staged.updates);
        Ok(n)
    }

    pub fn prune(&mut self, now_ms: i64, r: &Retention) -> rusqlite::Result<PruneStats> {
        let raw_cut = now_ms - r.raw_days * DAY_MS;
        let min_cut = now_ms - r.minute_days * DAY_MS;
        let hour_cut = now_ms - r.hour_days * DAY_MS;
        let tx = self.conn.transaction()?;
        let mut st = PruneStats {
            events: tx.execute("DELETE FROM events WHERE ts_ms < ?1", [raw_cut])?,
            metric_points: tx.execute("DELETE FROM metric_points WHERE ts_ms < ?1", [raw_cut])?,
            spans: tx.execute("DELETE FROM spans WHERE start_ms < ?1", [raw_cut])?,
            ..Default::default()
        };
        for t in ["api", "tool", "latency", "metric"] {
            st.minute_rows += tx.execute(&format!("DELETE FROM {t}_minute WHERE bucket_ms < ?1"), [min_cut])?;
            st.hour_rows += tx.execute(&format!("DELETE FROM {t}_hour WHERE bucket_ms < ?1"), [hour_cut])?;
        }
        tx.execute("DELETE FROM skill_day WHERE day_ms < ?1", [min_cut])?;
        tx.execute("DELETE FROM delta_state WHERE seen_ms < ?1", [now_ms - DAY_MS])?;
        tx.commit()?;
        self.conn.execute_batch("PRAGMA incremental_vacuum; PRAGMA wal_checkpoint(TRUNCATE); PRAGMA optimize;")?;
        self.tracker.prune(now_ms - DAY_MS);
        Ok(st)
    }
}

fn insert_events(tx: &Transaction, events: &[Event]) -> rusqlite::Result<()> {
    let mut st = tx.prepare_cached(
        "INSERT INTO events (ts_ms, service, event_name, session_id, model, tool_name, success, duration_ms,
           input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, cost_usd, attrs)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
    )?;
    for e in events {
        st.execute(params![
            e.ts_ms, e.service, e.event_name, e.session_id, e.model, e.tool_name, e.success, e.duration_ms,
            e.input_tokens, e.output_tokens, e.cache_read_tokens, e.cache_creation_tokens, e.cost_usd, json(&e.attrs)
        ])?;
    }
    Ok(())
}

fn insert_points(tx: &Transaction, points: &[MetricPoint]) -> rusqlite::Result<()> {
    let mut st = tx.prepare_cached(
        "INSERT INTO metric_points (ts_ms, service, name, session_id, model, kind, value, is_gauge, attrs)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?;
    for p in points {
        st.execute(params![p.ts_ms, p.service, p.name, p.session_id, p.model, p.kind, p.value, p.is_gauge, json(&p.attrs)])?;
    }
    Ok(())
}

pub(crate) fn insert_spans(tx: &Transaction, spans: &[Span]) -> rusqlite::Result<()> {
    let mut st = tx.prepare_cached(
        "INSERT INTO spans (trace_id, span_id, parent_span_id, service, name, start_ms, end_ms, status_code, session_id, attrs)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )?;
    for s in spans {
        st.execute(params![s.trace_id, s.span_id, s.parent_span_id, s.service, s.name, s.start_ms, s.end_ms, s.status_code, s.session_id, json(&s.attrs)])?;
    }
    Ok(())
}

fn upsert_rollups(tx: &Transaction, events: &[Event], points: &[MetricPoint], g: Grain) -> rusqlite::Result<()> {
    let r = rollup(events, points, g);
    let sfx = g.suffix();
    {
        let mut st = tx.prepare_cached(&format!(
            "INSERT INTO api_{sfx} VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT DO UPDATE SET
               requests = requests + excluded.requests, errors = errors + excluded.errors,
               input_tokens = input_tokens + excluded.input_tokens, output_tokens = output_tokens + excluded.output_tokens,
               cache_read_tokens = cache_read_tokens + excluded.cache_read_tokens,
               cache_creation_tokens = cache_creation_tokens + excluded.cache_creation_tokens,
               cost_usd = cost_usd + excluded.cost_usd, duration_ms_sum = duration_ms_sum + excluded.duration_ms_sum"
        ))?;
        for (k, a) in &r.api {
            st.execute(params![
                k.bucket_ms, k.service, k.session_id, k.model, a.requests, a.errors, a.input_tokens, a.output_tokens,
                a.cache_read_tokens, a.cache_creation_tokens, a.cost_usd, a.duration_ms_sum
            ])?;
        }
    }
    {
        let mut st = tx.prepare_cached(&format!(
            "INSERT INTO tool_{sfx} VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT DO UPDATE SET calls = calls + excluded.calls, failures = failures + excluded.failures,
               duration_ms_sum = duration_ms_sum + excluded.duration_ms_sum"
        ))?;
        for (k, t) in &r.tool {
            st.execute(params![k.bucket_ms, k.service, k.session_id, k.tool_name, t.calls, t.failures, t.duration_ms_sum])?;
        }
    }
    {
        let mut st = tx.prepare_cached(&format!(
            "INSERT INTO latency_{sfx} VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO UPDATE SET count = count + excluded.count"
        ))?;
        for (k, n) in &r.latency {
            st.execute(params![k.bucket_ms, k.service, k.model, k.le_ms, n])?;
        }
    }
    {
        let mut st = tx.prepare_cached(&format!(
            "INSERT INTO metric_{sfx} VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT DO UPDATE SET value = value + excluded.value"
        ))?;
        for (k, v) in &r.metric {
            st.execute(params![k.bucket_ms, k.service, k.name, k.session_id, k.model, k.kind, v])?;
        }
    }
    Ok(())
}

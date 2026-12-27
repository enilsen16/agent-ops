//! SQLite storage. One writer owns this; readers open their own connections (see `query`).

use crate::delta::{DeltaTracker, Last};
use crate::model::{Event, MetricPoint, RawPoint, Span};
use crate::rollup::{rollup, Grain};
use rusqlite::{params, Connection, Transaction};
use std::path::Path;

const DAY_MS: i64 = 86_400_000;
const PRUNE_CHUNK: usize = 5_000;

#[derive(Debug, Default, Clone)]
pub struct Batch {
    pub events: Vec<Event>,
    pub points: Vec<RawPoint>,
    pub spans: Vec<Span>,
}

/// Operations routed through the single writer thread so SQLite never sees concurrent writers.
pub(crate) enum WriteOp {
    Batch(Batch),
    ReplaceT3Run { trace_id: String, spans: Vec<Span> },
    RebuildSkillDay { first_ms: i64, today_ms: i64 },
    InsertPrqSpans(Vec<Span>),
    ImportOpencode(Vec<(String, Event)>),
    SetAuditFeedback { id: i64, feedback: Option<String>, note: Option<String> },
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
CREATE INDEX IF NOT EXISTS local_roots ON spans(service,name,start_ms) WHERE parent_span_id='';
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
    s.push_str(include_str!("overview.sql"));
    s.push_str(
        "
CREATE VIEW IF NOT EXISTS sessions AS
SELECT session_id, service,
       min(bucket_ms) AS first_seen_ms, max(bucket_ms) AS last_seen_ms,
       sum(requests) AS requests, sum(errors) AS errors,
       sum(input_tokens) AS input_tokens, sum(output_tokens) AS output_tokens,
       sum(cache_read_tokens) AS cache_read_tokens, sum(cost_usd) AS cost_usd
FROM api_hour WHERE session_id <> '' GROUP BY session_id, service;

CREATE TABLE IF NOT EXISTS audit_runs (
  trace_id TEXT PRIMARY KEY,
  session_id TEXT,
  project TEXT,
  provider TEXT,
  model TEXT,
  run_start_ms INTEGER NOT NULL,
  audited_ms INTEGER NOT NULL,
  stage TEXT NOT NULL,
  status TEXT NOT NULL,
  requires_review INTEGER NOT NULL DEFAULT 0,
  max_score REAL,
  screening_json TEXT,
  signals_json TEXT NOT NULL,
  usage_json TEXT NOT NULL,
  screener TEXT,
  investigator TEXT
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS audit_runs_time ON audit_runs(audited_ms);
CREATE INDEX IF NOT EXISTS audit_runs_project ON audit_runs(project, run_start_ms);

CREATE TABLE IF NOT EXISTS audit_findings (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  trace_id TEXT NOT NULL,
  session_id TEXT,
  project TEXT,
  category TEXT NOT NULL,
  severity TEXT NOT NULL,
  verdict TEXT NOT NULL,
  confidence REAL,
  root_cause_ordinal INTEGER,
  evidence_ordinals TEXT NOT NULL,
  summary TEXT NOT NULL,
  recommendation TEXT NOT NULL,
  stage TEXT NOT NULL,
  feedback TEXT,
  feedback_note TEXT,
  created_ms INTEGER NOT NULL,
  updated_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS audit_findings_trace ON audit_findings(trace_id);
CREATE INDEX IF NOT EXISTS audit_findings_severity ON audit_findings(severity, created_ms);
CREATE INDEX IF NOT EXISTS audit_findings_category ON audit_findings(category, created_ms);

CREATE VIRTUAL TABLE IF NOT EXISTS audit_fts USING fts5(
  trace_id UNINDEXED,
  ordinal UNINDEXED,
  kind UNINDEXED,
  name,
  content,
  tokenize = 'porter unicode61'
);
",
    );
    s
}

pub struct Store {
    conn: Connection,
    tracker: DeltaTracker,
}

fn json(m: &serde_json::Map<String, serde_json::Value>) -> String {
    if m.is_empty() {
        return "{}".into();
    }
    serde_json::to_string(m).unwrap_or_else(|_| "{}".into())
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
             PRAGMA temp_store=FILE;
             PRAGMA cache_size=-512;
             PRAGMA journal_size_limit=8388608;",
        )?;
        conn.execute_batch(&schema_sql())?;
        crate::redact::migrate(&mut conn)?;
        let state: Vec<(String, Last)> = conn
            .prepare("SELECT series_key, start_ms, value, seen_ms FROM delta_state")?
            .query_map([], |r| Ok((r.get(0)?, Last { start_ms: r.get(1)?, value: r.get(2)?, seen_ms: r.get(3)? })))?
            .collect::<rusqlite::Result<_>>()?;
        let _ = conn.execute_batch("PRAGMA shrink_memory;");
        Ok(Store { conn, tracker: DeltaTracker::from_state(state) })
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Releases unused SQLite page cache and lookaside buffers back to the allocator.
    pub fn shrink_memory(&self) {
        let _ = self.conn.execute_batch("PRAGMA shrink_memory;");
    }

    /// Writes raw rows and folds them into the minute and hour rollups in one transaction.
    pub fn write(&mut self, batch: Batch) -> rusqlite::Result<usize> {
        let staged = self.tracker.stage(batch.points);
        let points: &[MetricPoint] = &staged.points;
        let min = rollup(&batch.events, points, Grain::Minute);
        let hr = min.to_hour();
        let tx = self.conn.transaction()?;
        insert_events(&tx, &batch.events)?;
        insert_points(&tx, points)?;
        insert_spans(&tx, &batch.spans)?;
        upsert_rollups(&tx, &min, Grain::Minute)?;
        upsert_rollups(&tx, &hr, Grain::Hour)?;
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

    pub(crate) fn replace_t3_run(&mut self, trace_id: &str, spans: &[Span]) -> rusqlite::Result<usize> {
        replace_t3_run_conn(&mut self.conn, trace_id, spans)
    }

    pub(crate) fn rebuild_skill_day(&mut self, first_ms: i64, today_ms: i64) -> rusqlite::Result<()> {
        rebuild_skill_day_conn(&mut self.conn, first_ms, today_ms)
    }

    pub(crate) fn insert_prq_spans(&mut self, spans: &[Span]) -> rusqlite::Result<usize> {
        insert_prq_spans_conn(&mut self.conn, spans)
    }

    pub(crate) fn import_opencode(&mut self, records: &[(String, Event)]) -> rusqlite::Result<usize> {
        import_opencode_conn(&mut self.conn, records)
    }

    pub(crate) fn set_audit_feedback(
        &mut self,
        id: i64,
        feedback: Option<&str>,
        note: Option<&str>,
    ) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE audit_findings SET feedback=?1, feedback_note=?2, updated_ms=?3 WHERE id=?4",
            params![feedback, note, crate::now_ms(), id],
        )
    }

    pub fn prune(&mut self, now_ms: i64, r: &Retention) -> rusqlite::Result<PruneStats> {
        let raw_cut = now_ms - r.raw_days * DAY_MS;
        let min_cut = now_ms - r.minute_days * DAY_MS;
        let hour_cut = now_ms - r.hour_days * DAY_MS;
        let mut st = PruneStats {
            events: delete_chunks(
                &mut self.conn,
                "DELETE FROM events WHERE rowid IN (SELECT rowid FROM events WHERE ts_ms < ?1 LIMIT ?2)",
                raw_cut,
            )?,
            metric_points: delete_chunks(
                &mut self.conn,
                "DELETE FROM metric_points WHERE rowid IN (SELECT rowid FROM metric_points WHERE ts_ms < ?1 LIMIT ?2)",
                raw_cut,
            )?,
            spans: delete_chunks(
                &mut self.conn,
                "DELETE FROM spans WHERE rowid IN (SELECT rowid FROM spans WHERE start_ms < ?1 LIMIT ?2)",
                raw_cut,
            )?,
            ..Default::default()
        };
        let tx = self.conn.transaction()?;
        for t in ["api", "tool", "latency", "metric"] {
            st.minute_rows += tx.execute(&format!("DELETE FROM {t}_minute WHERE bucket_ms < ?1"), [min_cut])?;
            st.hour_rows += tx.execute(&format!("DELETE FROM {t}_hour WHERE bucket_ms < ?1"), [hour_cut])?;
        }
        tx.execute("DELETE FROM opencode_seen WHERE ts_ms < ?1", [hour_cut.min(min_cut).min(raw_cut)])?;
        tx.execute("DELETE FROM skill_day WHERE day_ms < ?1", [min_cut])?;
        tx.execute("DELETE FROM audit_fts WHERE trace_id NOT IN (SELECT DISTINCT trace_id FROM spans WHERE service='t3')", [])?;
        tx.execute("DELETE FROM audit_runs WHERE audited_ms < ?1", [min_cut])?;
        tx.execute("DELETE FROM audit_findings WHERE created_ms < ?1", [min_cut])?;
        tx.execute("DELETE FROM delta_state WHERE seen_ms < ?1", [now_ms - DAY_MS])?;
        tx.commit()?;
        self.conn.execute_batch(
            "PRAGMA incremental_vacuum(2000);
             PRAGMA wal_checkpoint(TRUNCATE);
             PRAGMA optimize;
             PRAGMA shrink_memory;",
        )?;
        self.tracker.prune(now_ms - DAY_MS);
        Ok(st)
    }
}

fn delete_chunks(conn: &mut Connection, sql: &str, cutoff: i64) -> rusqlite::Result<usize> {
    let mut total = 0;
    loop {
        let tx = conn.transaction()?;
        let n = {
            let mut st = tx.prepare_cached(sql)?;
            st.execute(params![cutoff, PRUNE_CHUNK as i64])?
        };
        tx.commit()?;
        total += n;
        if n < PRUNE_CHUNK {
            break;
        }
    }
    Ok(total)
}

pub(crate) fn replace_t3_run_conn(conn: &mut Connection, trace_id: &str, spans: &[Span]) -> rusqlite::Result<usize> {
    let tx = conn.transaction()?;
    {
        let mut del = tx.prepare_cached("DELETE FROM spans WHERE service='t3' AND trace_id=?1")?;
        del.execute([trace_id])?;
    }
    {
        let mut del_fts = tx.prepare_cached("DELETE FROM audit_fts WHERE trace_id=?1")?;
        del_fts.execute([trace_id])?;
    }
    insert_spans(&tx, spans)?;
    index_spans_fts(&tx, spans)?;
    tx.commit()?;
    Ok(spans.len())
}

pub(crate) fn span_searchable_content(attrs: &serde_json::Map<String, serde_json::Value>) -> String {
    let mut parts = Vec::new();
    for key in ["fileName", "input", "output", "text", "diff"] {
        if let Some(s) = attrs.get(key).and_then(|v| v.as_str()) {
            if !s.is_empty() && s != crate::redact::MASK {
                parts.push(s);
            }
        }
    }
    parts.join("\n")
}

pub(crate) fn index_spans_fts(tx: &Transaction, spans: &[Span]) -> rusqlite::Result<usize> {
    let mut st = tx.prepare_cached(
        "INSERT INTO audit_fts (trace_id, ordinal, kind, name, content) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    let mut count = 0;
    for s in spans {
        let Some(kind) = s.attrs.get("kind").and_then(|v| v.as_str()) else {
            continue;
        };
        let content = span_searchable_content(&s.attrs);
        if content.is_empty() {
            continue;
        }
        let ordinal = s.attrs.get("ordinal").and_then(|v| v.as_i64()).unwrap_or(0);
        st.execute(params![s.trace_id, ordinal, kind, s.name, content])?;
        count += 1;
    }
    Ok(count)
}

pub(crate) fn rebuild_skill_day_conn(conn: &mut Connection, first_ms: i64, today_ms: i64) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM skill_day WHERE day_ms >= ?1 AND day_ms < ?2", params![first_ms, today_ms])?;
    tx.execute(
        "INSERT INTO skill_day
         SELECT (start_ms/86400000)*86400000, j.value, coalesce(json_extract(attrs,'$.provider'),''),
                coalesce(json_extract(attrs,'$.model'),''), count(*),
                sum(EXISTS (SELECT 1 FROM json_each(attrs,'$.invoked') i WHERE i.value=j.value)),
                sum(json_extract(attrs,'$.status')='completed'),sum(json_extract(attrs,'$.status')='failed'),
                sum(end_ms-start_ms),sum(json_extract(attrs,'$.tools')),sum(json_extract(attrs,'$.failedTools'))
         FROM spans, json_each(attrs,'$.skills') j
         WHERE service='t3' AND name='run' AND parent_span_id='' AND start_ms>=?1 AND start_ms<?2
         GROUP BY 1,2,3,4",
        params![first_ms, today_ms],
    )?;
    tx.commit()
}

pub(crate) fn insert_prq_spans_conn(conn: &mut Connection, spans: &[Span]) -> rusqlite::Result<usize> {
    let tx = conn.transaction()?;
    let mut inserted = 0;
    for span in spans {
        let exists = {
            let mut st = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM spans WHERE trace_id=?1 AND service='prq')")?;
            st.query_row([&span.trace_id], |r| r.get::<_, bool>(0))?
        };
        if !exists {
            insert_spans(&tx, std::slice::from_ref(span))?;
            inserted += 1;
        }
    }
    tx.commit()?;
    Ok(inserted)
}

pub(crate) fn import_opencode_conn(conn: &mut Connection, records: &[(String, Event)]) -> rusqlite::Result<usize> {
    let mut total = 0;
    // Commit replay markers and both rollups together, including across daemon restarts.
    for chunk in records.chunks(500) {
        let tx = conn.transaction()?;
        let mut events = Vec::new();
        {
            let mut seen = tx.prepare_cached("INSERT OR IGNORE INTO opencode_seen VALUES (?1, ?2)")?;
            for (key, event) in chunk {
                if seen.execute(params![key, event.ts_ms])? == 1 {
                    events.push(event.clone());
                }
            }
        }
        if !events.is_empty() {
            let min = rollup(&events, &[], Grain::Minute);
            let hr = min.to_hour();
            insert_events(&tx, &events)?;
            upsert_rollups(&tx, &min, Grain::Minute)?;
            upsert_rollups(&tx, &hr, Grain::Hour)?;
            total += events.len();
        }
        tx.commit()?;
    }
    Ok(total)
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

fn upsert_rollups(tx: &Transaction, r: &crate::rollup::Rollups, g: Grain) -> rusqlite::Result<()> {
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

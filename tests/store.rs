mod common;
use common::*;

use agent_ops::convert::{logs_to_events, metrics_to_points};
use agent_ops::store::{Batch, Retention, Store};
use opentelemetry_proto::tonic::metrics::v1::AggregationTemporality;

const DAY: i64 = 86_400_000;

fn sample_events(base: i64, n: i64) -> Vec<agent_ops::model::Event> {
    let mut recs = Vec::new();
    for k in 0..n {
        let ts = base + k * 7_919; // crosses minute and hour buckets
        let sess = format!("s{}", k % 4);
        let model = if k % 3 == 0 { "opus" } else { "sonnet" };
        recs.push(cc_api_request(ts, &sess, model, k, 2 * k, 3 * k, 0.001 * k as f64, 100.0 + k as f64));
        if k % 5 == 0 {
            recs.push(cc_tool_result(ts + 1, &sess, "Bash", k % 10 != 0, 20.0));
        }
        if k % 17 == 0 {
            recs.push(cc_api_error(ts + 2, &sess, model));
        }
    }
    logs_to_events(&logs("claude-code", recs), 0)
}

fn one(store: &Store, sql: &str) -> (i64, i64, i64, f64) {
    store.conn().query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap()
}

#[test]
fn rollups_match_raw_aggregates_across_batches() {
    let path = temp_db("rollup-eq");
    let mut st = Store::open(&path).unwrap();
    let ev = sample_events(10 * DAY, 900);
    // Uneven batch split so the same bucket is upserted more than once.
    for chunk in [&ev[..1], &ev[1..333], &ev[333..]] {
        st.write(Batch { events: chunk.to_vec(), ..Default::default() }).unwrap();
    }
    let raw = one(&st, "SELECT count(*) FILTER (WHERE event_name='api_request'), sum(input_tokens), sum(output_tokens), sum(cost_usd) FROM events");
    let min = one(&st, "SELECT sum(requests), sum(input_tokens), sum(output_tokens), sum(cost_usd) FROM api_minute");
    let hr = one(&st, "SELECT sum(requests), sum(input_tokens), sum(output_tokens), sum(cost_usd) FROM api_hour");
    assert_eq!((raw.0, raw.1, raw.2), (min.0, min.1, min.2));
    assert_eq!((raw.0, raw.1, raw.2), (hr.0, hr.1, hr.2));
    assert!((raw.3 - min.3).abs() < 1e-9 && (raw.3 - hr.3).abs() < 1e-9);

    let errs: (i64, i64) = st.conn().query_row(
        "SELECT (SELECT count(*) FROM events WHERE event_name='api_error'), (SELECT sum(errors) FROM api_minute)", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(errs.0, errs.1);

    let tools: (i64, i64, i64, i64) = st.conn().query_row(
        "SELECT (SELECT count(*) FROM events WHERE event_name='tool_result'), (SELECT sum(calls) FROM tool_minute),
                (SELECT count(*) FROM events WHERE event_name='tool_result' AND success=0), (SELECT sum(failures) FROM tool_hour)",
        [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
    assert_eq!((tools.0, tools.2), (tools.1, tools.3));

    let lat: (i64, i64) = st.conn().query_row(
        "SELECT (SELECT sum(count) FROM latency_minute), (SELECT sum(count) FROM latency_hour)", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(lat, (raw.0, raw.0));
}

#[test]
fn cumulative_metrics_are_stored_as_deltas_across_writes() {
    let path = temp_db("cumulative");
    let mut st = Store::open(&path).unwrap();
    for (ts, v) in [(60_000, 1.0), (120_000, 3.0), (180_000, 3.5)] {
        let req = metrics("claude-code", vec![sum_metric("claude_code.cost.usage", AggregationTemporality::Cumulative,
            vec![sum_point(ts, 0, v, vec![s("session.id", "s1"), s("model", "m")])])]);
        st.write(Batch { points: metrics_to_points(&req).0, ..Default::default() }).unwrap();
    }
    let total: f64 = st.conn().query_row("SELECT sum(value) FROM metric_points", [], |r| r.get(0)).unwrap();
    let rolled: f64 = st.conn().query_row("SELECT sum(value) FROM metric_minute", [], |r| r.get(0)).unwrap();
    assert_eq!(total, 3.5);
    assert_eq!(rolled, 3.5);
}

#[test]
fn prune_applies_retention_per_tier() {
    let path = temp_db("prune");
    let mut st = Store::open(&path).unwrap();
    let now = 200 * DAY;
    for age_days in [1, 10, 100] {
        st.write(Batch { events: sample_events(now - age_days * DAY, 3), ..Default::default() }).unwrap();
    }
    let stats = st.prune(now, &Retention { raw_days: 7, minute_days: 90, hour_days: 400 }).unwrap();
    assert!(stats.events > 0);
    let c = |sql: &str| -> i64 { st.conn().query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(c(&format!("SELECT count(*) FROM events WHERE ts_ms < {}", now - 7 * DAY)), 0);
    assert!(c("SELECT count(*) FROM events") > 0);
    assert_eq!(c(&format!("SELECT count(*) FROM api_minute WHERE bucket_ms < {}", now - 90 * DAY)), 0);
    assert!(c(&format!("SELECT count(*) FROM api_minute WHERE bucket_ms < {}", now - 7 * DAY)) > 0, "minute rollups outlive raw rows");
    assert!(c(&format!("SELECT count(*) FROM api_hour WHERE bucket_ms < {}", now - 90 * DAY)) > 0, "hour rollups outlive minute rollups");
}

#[test]
fn reopening_keeps_schema_and_data() {
    let path = temp_db("reopen");
    {
        let mut st = Store::open(&path).unwrap();
        st.write(Batch { events: sample_events(DAY, 5), ..Default::default() }).unwrap();
    }
    let st = Store::open(&path).unwrap();
    let n: i64 = st.conn().query_row("SELECT count(*) FROM events", [], |r| r.get(0)).unwrap();
    assert!(n >= 5);
    let mode: String = st.conn().query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
    assert_eq!(mode, "wal");
}

#[test]
fn cumulative_state_survives_restart() {
    let path = temp_db("cumulative-restart");
    let point = |ts: i64, v: f64| {
        let req = metrics("claude-code", vec![sum_metric("claude_code.cost.usage", AggregationTemporality::Cumulative,
            vec![sum_point(ts, 0, v, vec![s("session.id", "s1")])])]);
        Batch { points: metrics_to_points(&req).0, ..Default::default() }
    };
    Store::open(&path).unwrap().write(point(60_000, 1.0)).unwrap();
    // The exporter keeps its running total while agent-ops restarts.
    Store::open(&path).unwrap().write(point(120_000, 3.0)).unwrap();
    let st = Store::open(&path).unwrap();
    let total: f64 = st.conn().query_row("SELECT sum(value) FROM metric_minute", [], |r| r.get(0)).unwrap();
    assert_eq!(total, 3.0, "not 4.0: the second point is a delta of 2.0");
}

mod common;
use common::*;

use agent_ops::convert::{logs_to_events, metrics_to_points};
use agent_ops::delta::DeltaTracker;
use agent_ops::model::{RawPoint, Temporality};
use agent_ops::rollup::{bucket_start, latency_le, rollup, ApiKey, Grain, LATENCY_BOUNDS_MS, OVERFLOW_LE_MS};

#[test]
fn bucket_start_floors_to_grain() {
    assert_eq!(bucket_start(125_999, Grain::Minute), 120_000);
    assert_eq!(bucket_start(3_599_999, Grain::Hour), 0);
    assert_eq!(bucket_start(3_600_000, Grain::Hour), 3_600_000);
}

#[test]
fn latency_le_picks_first_bound_at_or_above() {
    assert_eq!(latency_le(0.0), LATENCY_BOUNDS_MS[0]);
    assert_eq!(latency_le(LATENCY_BOUNDS_MS[0] as f64), LATENCY_BOUNDS_MS[0]);
    assert_eq!(latency_le(LATENCY_BOUNDS_MS[0] as f64 + 0.1), LATENCY_BOUNDS_MS[1]);
    assert_eq!(latency_le(1e12), OVERFLOW_LE_MS);
}

#[test]
fn api_rollup_sums_per_bucket_session_model_and_counts_errors() {
    let req = logs("claude-code", vec![
        cc_api_request(60_000, "s1", "opus", 10, 100, 1000, 0.01, 400.0),
        cc_api_request(61_000, "s1", "opus", 20, 200, 2000, 0.02, 600.0),
        cc_api_request(61_500, "s2", "opus", 1, 2, 3, 0.001, 50.0),
        cc_api_request(125_000, "s1", "opus", 5, 5, 5, 0.005, 5.0),
        cc_api_error(61_700, "s1", "opus"),
        cc_tool_result(61_800, "s1", "Bash", false, 30.0),
    ]);
    let ev = logs_to_events(&req, 0);
    let r = rollup(&ev, &[], Grain::Minute);
    let k = ApiKey { bucket_ms: 60_000, service: "claude-code".into(), session_id: "s1".into(), model: "opus".into() };
    let a = r.api.get(&k).expect("s1 minute 1");
    assert_eq!(a.requests, 2);
    assert_eq!(a.errors, 1);
    assert_eq!(a.input_tokens, 30);
    assert_eq!(a.output_tokens, 300);
    assert_eq!(a.cache_read_tokens, 3000);
    assert!((a.cost_usd - 0.03).abs() < 1e-12);
    assert_eq!(a.duration_ms_sum, 1000.0);
    assert_eq!(r.api.len(), 3, "s1@1m, s2@1m, s1@2m");

    let hr = rollup(&ev, &[], Grain::Hour);
    let kh = ApiKey { bucket_ms: 0, ..k };
    assert_eq!(hr.api.get(&kh).unwrap().requests, 3);
    assert_eq!(r.to_hour().api, hr.api);
    assert_eq!(r.to_hour().tool, hr.tool);
    assert_eq!(r.to_hour().latency, hr.latency);

    let tool = r.tool.values().next().unwrap();
    assert_eq!((tool.calls, tool.failures), (1, 1));

    let lat_total: i64 = r.latency.values().sum();
    assert_eq!(lat_total, 4, "one latency sample per api_request");
}

#[test]
fn events_without_session_or_model_roll_up_under_empty_key() {
    let ev = logs_to_events(&logs("x", vec![record(1, "claude_code.api_request", vec![s("input_tokens", "7")])]), 0);
    let r = rollup(&ev, &[], Grain::Minute);
    let k = r.api.keys().next().unwrap();
    assert_eq!((k.session_id.as_str(), k.model.as_str()), ("", ""));
}

#[test]
fn unrelated_events_do_not_create_api_rows() {
    let ev = logs_to_events(&logs("x", vec![record(1, "claude_code.user_prompt", vec![s("session.id", "s")])]), 0);
    assert!(rollup(&ev, &[], Grain::Minute).api.is_empty());
}

fn raw(ts: i64, start: i64, v: f64, t: Temporality) -> RawPoint {
    RawPoint {
        ts_ms: ts, start_ms: start, service: "svc".into(), name: "claude_code.cost.usage".into(), temporality: t,
        session_id: Some("s1".into()), model: Some("m".into()), kind: None, value: v, attrs: Default::default(),
    }
}

#[test]
fn delta_points_pass_through() {
    let mut t = DeltaTracker::default();
    assert_eq!(t.apply(raw(1, 0, 2.5, Temporality::Delta)).unwrap().value, 2.5);
    assert_eq!(t.apply(raw(2, 1, 2.5, Temporality::Delta)).unwrap().value, 2.5);
}

#[test]
fn cumulative_points_become_deltas_and_survive_resets() {
    let mut t = DeltaTracker::default();
    let v: Vec<f64> = [
        raw(60, 0, 1.0, Temporality::Cumulative),
        raw(120, 0, 1.5, Temporality::Cumulative),
        raw(180, 0, 1.5, Temporality::Cumulative),
        raw(240, 200, 0.25, Temporality::Cumulative), // new start time: process restarted
        raw(300, 200, 0.1, Temporality::Cumulative),  // went down: treat as reset
    ]
    .into_iter()
    .map(|p| t.apply(p).unwrap().value)
    .collect();
    assert_eq!(v, vec![1.0, 0.5, 0.0, 0.25, 0.1]);
}

#[test]
fn gauges_are_kept_but_flagged() {
    let mut t = DeltaTracker::default();
    let p = t.apply(raw(1, 0, 9.0, Temporality::Gauge)).unwrap();
    assert!(p.is_gauge);
    assert_eq!(p.value, 9.0);
}

#[test]
fn tracker_prune_forgets_idle_series() {
    let mut t = DeltaTracker::default();
    t.apply(raw(1_000, 0, 1.0, Temporality::Cumulative));
    assert_eq!(t.len(), 1);
    t.prune(2_000);
    assert_eq!(t.len(), 0);
}

#[test]
fn metric_rollup_sums_deltas_and_ignores_gauges() {
    let req = metrics("claude-code", vec![
        sum_metric("claude_code.token.usage", opentelemetry_proto::tonic::metrics::v1::AggregationTemporality::Delta, vec![
            sum_point(60_000, 0, 100.0, vec![s("session.id", "s1"), s("type", "output")]),
            sum_point(90_000, 0, 50.0, vec![s("session.id", "s1"), s("type", "output")]),
        ]),
        gauge_metric("g", vec![sum_point(60_000, 0, 3.0, vec![])]),
    ]);
    let mut t = DeltaTracker::default();
    let pts: Vec<_> = metrics_to_points(&req).0.into_iter().filter_map(|p| t.apply(p)).collect();
    let r = rollup(&[], &pts, Grain::Minute);
    assert_eq!(r.metric.len(), 1);
    assert_eq!(*r.metric.values().next().unwrap(), 150.0);
}

#[test]
fn staged_deltas_do_not_change_state_until_commit() {
    let mut t = DeltaTracker::default();
    t.apply(raw(60, 0, 1.0, Temporality::Cumulative));
    let staged = t.stage(vec![raw(120, 0, 3.0, Temporality::Cumulative), raw(180, 0, 4.0, Temporality::Cumulative)]);
    assert_eq!(staged.points.iter().map(|p| p.value).collect::<Vec<_>>(), vec![2.0, 1.0], "points in one batch chain");
    // A failed write drops `staged`; the same points again give the same deltas.
    let again = t.stage(vec![raw(120, 0, 3.0, Temporality::Cumulative)]);
    assert_eq!(again.points[0].value, 2.0);
    t.commit(staged.updates);
    assert_eq!(t.apply(raw(240, 0, 4.5, Temporality::Cumulative)).unwrap().value, 0.5);
}

#[test]
fn codex_failed_attempts_and_websocket_requests_roll_up() {
    let recs = vec![
        record(1_000, "", vec![s("event.name", "codex.api_request"), s("conversation.id", "c"), s("model", "gpt"), s("duration_ms", "100")]),
        record(2_000, "", vec![s("event.name", "codex.api_request"), s("conversation.id", "c"), s("model", "gpt"), s("duration_ms", "90"),
            s("error.message", "502 Bad Gateway"), i("http.response.status_code", 502)]),
        record(3_000, "", vec![s("event.name", "codex.websocket_request"), s("conversation.id", "c"), s("model", "gpt"), s("duration_ms", "40")]),
        record(4_000, "", vec![s("event.name", "codex.turn_cost"), s("conversation.id", "c"), s("model", "gpt"), s("usage.estimated_usd", "0.25")]),
    ];
    let ev = logs_to_events(&logs("codex_cli_rs", recs), 0);
    let r = rollup(&ev, &[], Grain::Minute);
    assert_eq!(r.api.len(), 1);
    let a = r.api.values().next().unwrap();
    assert_eq!(a.requests, 3, "HTTP attempts and websocket requests are requests");
    assert_eq!(a.errors, 1, "a failed attempt is an error");
    assert!((a.cost_usd - 0.25).abs() < 1e-12, "turn cost counts toward spend");
}

#[test]
fn grok_code_events_roll_up_usage_errors_and_tools() {
    let recs = vec![
        record(1_000, "", vec![
            s("event.name", "grok_code.api_request"),
            s("session.id", "g1"),
            s("model", "grok-4.6"),
            i("input_tokens", 100),
            i("output_tokens", 50),
            i("cache_read_tokens", 400),
            i("cost_usd_micros", 20_000),
            i("duration_ms", 250),
        ]),
        record(2_000, "", vec![
            s("event.name", "grok_code.api_request"),
            s("session.id", "g1"),
            s("model", "grok-4.6"),
            i("status_code", 503),
            i("duration_ms", 120),
        ]),
        record(3_000, "", vec![
            s("event.name", "grok_code.api_error"),
            s("session.id", "g1"),
            s("model", "grok-4.6"),
            s("error_category", "rate_limit"),
        ]),
        record(4_000, "", vec![
            s("event.name", "grok_code.tool_result"),
            s("session.id", "g1"),
            s("tool_name", "run_terminal_cmd"),
            b("success", true),
            i("duration_ms", 45),
        ]),
        record(5_000, "", vec![
            s("event.name", "grok_code.tool_result"),
            s("session.id", "g1"),
            s("tool_name", "run_terminal_cmd"),
            b("success", false),
            i("duration_ms", 30),
        ]),
    ];
    let ev = logs_to_events(&logs("grok-cli", recs), 0);
    let r = rollup(&ev, &[], Grain::Minute);
    let k = ApiKey { bucket_ms: 0, service: "grok-cli".into(), session_id: "g1".into(), model: "grok-4.6".into() };
    let a = r.api.get(&k).expect("grok-cli bucket");
    assert_eq!(a.requests, 2);
    assert_eq!(a.errors, 2, "503 api_request and api_error both count as errors");
    assert_eq!(a.input_tokens, 100);
    assert_eq!(a.output_tokens, 50);
    assert_eq!(a.cache_read_tokens, 400);
    assert!((a.cost_usd - 0.02).abs() < 1e-12);
    assert_eq!(a.duration_ms_sum, 370.0);

    let tool = r.tool.values().next().expect("tool rollup");
    assert_eq!((tool.calls, tool.failures), (2, 1));
    assert_eq!(tool.duration_ms_sum, 75.0);
}

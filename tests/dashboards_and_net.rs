mod common;
use common::*;

use agent_ops::convert::{logs_to_events, metrics_to_points};
use agent_ops::dashboard::{builtin, parse};
use agent_ops::model::Span;
use agent_ops::net::{ensure_loopback, host_allowed};
use agent_ops::query::{open_reader, run, QueryOpts};
use agent_ops::store::{Batch, Store};
use opentelemetry_proto::tonic::metrics::v1::AggregationTemporality;

#[test]
fn every_builtin_panel_query_runs_against_real_schema() {
    let path = temp_db("dash");
    let mut st = Store::open(&path).unwrap();
    let now = 1_800_000_000_000i64;
    let mut recs = Vec::new();
    for k in 0..200 {
        let ts = now - k * 30_000;
        recs.push(cc_api_request(ts, &format!("s{}", k % 5), if k % 2 == 0 { "opus" } else { "sonnet" }, 100, 500, 4000, 0.02, 900.0 + k as f64 * 10.0));
        recs.push(cc_tool_result(ts, &format!("s{}", k % 5), "Bash", k % 7 != 0, 40.0));
    }
    let req = metrics("claude-code", vec![sum_metric("claude_code.lines_of_code.count", AggregationTemporality::Delta,
        vec![sum_point(now, now - 60_000, 12.0, vec![s("session.id", "s1"), s("type", "added")])])]);
    st.write(Batch { events: logs_to_events(&logs("claude-code", recs), 0), points: metrics_to_points(&req).0, ..Default::default() }).unwrap();

    let counters = ["provider_turns", "rpc_requests", "git_commands", "orchestration_commands"].map(|name| {
        sum_metric(&format!("t3_{name}_total"), AggregationTemporality::Delta,
            vec![sum_point(now, now - 60_000, 3.0, vec![])])
    });
    let req = metrics("t3code-server", counters.into());
    st.write(Batch { points: metrics_to_points(&req).0, ..Default::default() }).unwrap();

    // Spans as the T3 importer writes them: one run with requests, tools and subagents.
    let span = |name: &str, start: i64, end: i64, code: i32, attrs: serde_json::Value| Span {
        trace_id: "t".repeat(32), span_id: format!("{name}{start}{end}"), parent_span_id: if name == "run" { String::new() } else { "root".into() },
        service: "t3".into(), name: name.into(), start_ms: start, end_ms: end, status_code: code, session_id: Some("thread".into()),
        attrs: attrs.as_object().unwrap().clone(),
    };
    let at = now - 3_600_000;
    st.write(Batch { spans: vec![
        span("run", at, at + 900_000, 1, serde_json::json!({"model": "claude-opus-5-5", "provider": "claudeAgent"})),
        span("runtime_request", at, at + 600_000, 0, serde_json::json!({"kind": "user_input"})),
        span("runtime_request", at, at + 60_000, 0, serde_json::json!({"kind": "command", "decision": "accept"})),
        span("runtime_request", at, at + 30_000, 0, serde_json::json!({"kind": "command", "decision": "decline"})),
        span("provider_turn", at, at + 1, 1, serde_json::json!({"toolCounts": {"command_execution": [2, 1], "pull_request_read": [1, 1], "Read": [1, 0]}})),
        span("subagent", at, at + 1, 1, serde_json::json!({"kind": "subagent", "subagentModel": "claude-sonnet-5-5", "subagentOrigin": "app_owned"})),
        span("subagent", at, at + 2, 2, serde_json::json!({"kind": "subagent", "subagentModel": "claude-opus-5-5", "subagentOrigin": "provider_native"})),
    ], ..Default::default() }).unwrap();

    let c = open_reader(&path).unwrap();
    let dashes = builtin();
    assert!(dashes.iter().any(|d| d.id == "t3"));
    let workflow = dashes.iter().find(|d| d.id == "t3-workflow").expect("t3-workflow dashboard");
    let opts = QueryOpts { from_ms: Some(now - 6 * 3_600_000), to_ms: Some(now), bucket_ms: Some(60_000), ..Default::default() };
    let panel = |title: &str| {
        let p = workflow.panels.iter().find(|p| p.title == title).unwrap_or_else(|| panic!("panel {title}"));
        run(&c, &p.sql, &opts).unwrap().rows
    };
    // Questions and approvals are separate waits. Only approvals have a decision.
    assert_eq!(panel("Waiting on questions"), vec![vec![serde_json::json!(10.0)]]);
    assert_eq!(panel("Waiting on approvals"), vec![vec![serde_json::json!(1.5)]]);
    assert_eq!(panel("Approvals accepted"), vec![vec![serde_json::json!(50.0)]]);
    // Read from the per-turn totals, which already count a nonzero exit as a failure.
    let tools = panel("Tool failures");
    assert_eq!(tools[0][0], serde_json::json!("command_execution"));
    assert_eq!(&tools[0][1..], &[serde_json::json!(2), serde_json::json!(1), serde_json::json!(50.0)]);
    assert_eq!(tools[1][0], serde_json::json!("pull_request_read"));
    assert_eq!(tools.len(), 2, "tools without failures are left out");
    assert_eq!(panel("Subagent models"), vec![
        vec![serde_json::json!("claude-opus-5-5"), serde_json::json!(1)],
        vec![serde_json::json!("claude-sonnet-5-5"), serde_json::json!(1)],
    ]);
    for d in &dashes {
        assert!(!d.panels.is_empty(), "{} has panels", d.id);
        let opts = QueryOpts { from_ms: Some(now - 6 * 3_600_000), to_ms: Some(now), bucket_ms: Some(60_000), ..Default::default() };
        for f in &d.filters {
            let r = run(&c, &f.sql, &opts).unwrap_or_else(|e| panic!("{} / filter {}: {e}", d.id, f.name));
            assert!(!r.rows.is_empty(), "{} / filter {} returned no rows on seeded data", d.id, f.name);
        }
        for p in &d.panels {
            let r = run(&c, &p.sql, &opts).unwrap_or_else(|e| panic!("{} / {}: {e}", d.id, p.title));
            if d.id == "t3" {
                assert_eq!(r.rows, vec![vec![serde_json::json!(now), serde_json::json!(3.0)]]);
                let earlier = QueryOpts { to_ms: Some(now - 1), ..opts };
                assert!(run(&c, &p.sql, &earlier).unwrap().rows.is_empty());
            }
            assert!(!r.rows.is_empty(), "{} / {} returned no rows on seeded data", d.id, p.title);
        }
    }
}

#[test]
fn dashboard_yaml_rejects_unknown_panel_type() {
    let y = "title: T\npanels:\n  - title: x\n    type: pie3d\n    sql: SELECT 1\n";
    assert!(parse("t", y).is_err());
    let ok = "title: T\npanels:\n  - title: x\n    type: stat\n    sql: SELECT 1\n";
    let d = parse("t", ok).unwrap();
    assert_eq!(d.panels[0].w, 3, "default width");
}

#[test]
fn only_loopback_binds_unless_allowed() {
    assert!(ensure_loopback("127.0.0.1:4318".parse().unwrap(), false).is_ok());
    assert!(ensure_loopback("[::1]:4318".parse().unwrap(), false).is_ok());
    assert!(ensure_loopback("0.0.0.0:4318".parse().unwrap(), false).is_err());
    assert!(ensure_loopback("192.168.1.5:4318".parse().unwrap(), false).is_err());
    assert!(ensure_loopback("0.0.0.0:4318".parse().unwrap(), true).is_ok());
}

#[test]
fn host_header_guard_blocks_dns_rebinding() {
    assert!(host_allowed("localhost:4319"));
    assert!(host_allowed("127.0.0.1:4319"));
    assert!(host_allowed("[::1]:4319"));
    assert!(host_allowed("localhost"));
    assert!(!host_allowed("evil.example.com:4319"));
    assert!(!host_allowed("localhost.evil.com"));
    assert!(!host_allowed(""));
}

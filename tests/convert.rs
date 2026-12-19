mod common;
use common::*;

use agent_ops::convert::{logs_to_events, metrics_to_points, normalize_event_name, MAX_ATTR_CHARS};
use agent_ops::model::Temporality;
use opentelemetry_proto::tonic::metrics::v1::AggregationTemporality;

#[test]
fn claude_code_api_request_maps_string_numbers_to_typed_columns() {
    let req = logs("claude-code", vec![cc_api_request(1_000, "s1", "claude-opus-5-5", 120, 900, 5000, 0.042, 1830.5)]);
    let ev = logs_to_events(&req, 0);
    assert_eq!(ev.len(), 1);
    let e = &ev[0];
    assert_eq!(e.ts_ms, 1_000);
    assert_eq!(e.service, "claude-code");
    assert_eq!(e.event_name, "api_request");
    assert_eq!(e.session_id.as_deref(), Some("s1"));
    assert_eq!(e.model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(e.input_tokens, Some(120));
    assert_eq!(e.output_tokens, Some(900));
    assert_eq!(e.cache_read_tokens, Some(5000));
    assert_eq!(e.cache_creation_tokens, Some(0));
    assert_eq!(e.cost_usd, Some(0.042));
    assert_eq!(e.duration_ms, Some(1830.5));
    // Extracted fields do not repeat in attrs.
    assert!(!e.attrs.contains_key("model"));
    assert!(!e.attrs.contains_key("session.id"));
    assert!(!e.attrs.contains_key("service.name"));
}

#[test]
fn tool_result_success_parses_string_and_bool() {
    let mut r2 = cc_tool_result(2_000, "s1", "Edit", true, 10.0);
    r2.attributes.retain(|kv| kv.key != "success");
    r2.attributes.push(b("success", false));
    let req = logs("claude-code", vec![cc_tool_result(1_000, "s1", "Bash", true, 250.0), r2]);
    let ev = logs_to_events(&req, 0);
    assert_eq!(ev[0].tool_name.as_deref(), Some("Bash"));
    assert_eq!(ev[0].success, Some(true));
    assert_eq!(ev[1].success, Some(false));
}

#[test]
fn codex_aliases_map_to_the_same_columns() {
    let rec = record(5_000, "codex.sse_event", vec![
        s("event.name", "codex.sse_event"),
        s("conversation.id", "c-9"),
        s("model", "gpt-6.3-astra"),
        i("input_token_count", 300),
        i("output_token_count", 40),
        i("cached_token_count", 200),
    ]);
    let ev = logs_to_events(&logs("codex_cli_rs", vec![rec]), 0);
    let e = &ev[0];
    assert_eq!(e.event_name, "sse_event");
    assert_eq!(e.session_id.as_deref(), Some("c-9"));
    assert_eq!(e.input_tokens, Some(100), "Codex input includes cached tokens; stored input excludes them, like Claude Code");
    assert_eq!(e.output_tokens, Some(40));
    assert_eq!(e.cache_read_tokens, Some(200));
}

#[test]
fn event_name_prefers_attribute_then_record_field_then_body() {
    let mut r = record(1, "claude_code.user_prompt", vec![]);
    assert_eq!(logs_to_events(&logs("claude-code", vec![r.clone()]), 0)[0].event_name, "user_prompt");
    r.event_name = "claude_code.api_error".into();
    assert_eq!(logs_to_events(&logs("claude-code", vec![r.clone()]), 0)[0].event_name, "api_error");
    r.attributes.push(s("event.name", "tool_decision"));
    assert_eq!(logs_to_events(&logs("claude-code", vec![r]), 0)[0].event_name, "tool_decision");
}

#[test]
fn codex_record_name_from_tracing_metadata_does_not_hide_event_name() {
    // opentelemetry-appender-tracing fills the record name from tracing metadata, not from event.name.
    let mut r = record(1, "", vec![s("event.name", "codex.sse_event"), s("event.kind", "response.completed")]);
    r.event_name = "event codex-rs/otel/src/events/session_telemetry.rs:1216".into();
    assert_eq!(logs_to_events(&logs("codex_cli_rs", vec![r]), 0)[0].event_name, "sse_event");
}

#[test]
fn codex_cache_write_and_turn_cost_map_to_columns() {
    let usage = record(1, "", vec![
        s("event.name", "codex.sse_event"),
        s("input_token_count", "1000"),
        i("cached_token_count", 800),
        i("cache_write_token_count", 50),
        s("output_token_count", "70"),
    ]);
    let cost = record(2, "", vec![s("event.name", "codex.turn_cost"), s("usage.estimated_usd", "0.0123"), s("conversation.id", "c-1")]);
    let ev = logs_to_events(&logs("codex_cli_rs", vec![usage, cost]), 0);
    assert_eq!((ev[0].input_tokens, ev[0].cache_read_tokens, ev[0].cache_creation_tokens), (Some(200), Some(800), Some(50)));
    assert_eq!(ev[1].event_name, "turn_cost");
    assert_eq!(ev[1].cost_usd, Some(0.0123));
}

#[test]
fn codex_input_never_goes_negative() {
    let r = record(1, "", vec![s("event.name", "codex.sse_event"), i("input_token_count", 10), i("cached_token_count", 50)]);
    assert_eq!(logs_to_events(&logs("codex_cli_rs", vec![r]), 0)[0].input_tokens, Some(0));
}

#[test]
fn normalize_strips_only_known_prefixes() {
    assert_eq!(normalize_event_name("claude_code.api_request"), "api_request");
    assert_eq!(normalize_event_name("codex.tool_result"), "tool_result");
    assert_eq!(normalize_event_name("grok_code.api_request"), "api_request");
    assert_eq!(normalize_event_name("grok_code.tool_result"), "tool_result");
    assert_eq!(normalize_event_name("hook.execution"), "hook.execution");
    assert_eq!(normalize_event_name(""), "unknown");
}

#[test]
fn grok_code_events_map_to_typed_columns_and_micros_cost() {
    let req = record(5_000, "", vec![
        s("event.name", "grok_code.api_request"),
        s("session.id", "g-1"),
        s("model", "grok-4.6"),
        i("input_tokens", 300),
        i("output_tokens", 40),
        i("cache_read_tokens", 200),
        i("cache_creation_tokens", 15),
        i("cost_usd_micros", 12_500),
        i("duration_ms", 420),
    ]);
    let tool = record(6_000, "", vec![
        s("event.name", "grok_code.tool_result"),
        s("session.id", "g-1"),
        s("tool_name", "run_terminal_cmd"),
        b("success", false),
        i("duration_ms", 85),
    ]);
    let ev = logs_to_events(&logs("grok-cli", vec![req, tool]), 0);
    assert_eq!(ev.len(), 2);
    let e = &ev[0];
    assert_eq!(e.service, "grok-cli");
    assert_eq!(e.event_name, "api_request");
    assert_eq!(e.session_id.as_deref(), Some("g-1"));
    assert_eq!(e.model.as_deref(), Some("grok-4.6"));
    assert_eq!(e.input_tokens, Some(300), "Grok input_tokens is already uncached");
    assert_eq!(e.output_tokens, Some(40));
    assert_eq!(e.cache_read_tokens, Some(200));
    assert_eq!(e.cache_creation_tokens, Some(15));
    assert!((e.cost_usd.unwrap() - 0.0125).abs() < 1e-12);
    assert_eq!(e.duration_ms, Some(420.0));
    assert!(!e.attrs.contains_key("cost_usd_micros"));

    let t = &ev[1];
    assert_eq!(t.event_name, "tool_result");
    assert_eq!(t.tool_name.as_deref(), Some("run_terminal_cmd"));
    assert_eq!(t.success, Some(false));
    assert_eq!(t.duration_ms, Some(85.0));
}

#[test]
fn missing_timestamp_falls_back_to_observed_then_now() {
    let mut r = record(0, "claude_code.api_request", vec![]);
    assert_eq!(logs_to_events(&logs("x", vec![r.clone()]), 777)[0].ts_ms, 777);
    r.observed_time_unix_nano = 55 * MS;
    assert_eq!(logs_to_events(&logs("x", vec![r]), 777)[0].ts_ms, 55);
}

#[test]
fn long_attribute_values_are_capped() {
    let big = "x".repeat(MAX_ATTR_CHARS * 3);
    let r = record(1, "claude_code.api_error", vec![s("error", &big)]);
    let e = &logs_to_events(&logs("claude-code", vec![r]), 0)[0];
    let v = e.attrs.get("error").unwrap().as_str().unwrap();
    assert!(v.chars().count() <= MAX_ATTR_CHARS + 16, "len {}", v.len());
    assert!(v.ends_with("…[truncated]"));
}

#[test]
fn record_attributes_override_resource_attributes() {
    let mut req = logs("claude-code", vec![record(1, "claude_code.api_request", vec![s("app.version", "2.0")])]);
    req.resource_logs[0].resource.as_mut().unwrap().attributes.push(s("app.version", "1.0"));
    let e = &logs_to_events(&req, 0)[0];
    assert_eq!(e.attrs.get("app.version").unwrap(), "2.0");
}

#[test]
fn metrics_carry_temporality_and_split_known_labels() {
    let mut req = metrics("claude-code", vec![
        sum_metric("claude_code.token.usage", AggregationTemporality::Delta, vec![
            sum_point(60_000, 0, 1500.0, vec![s("session.id", "s1"), s("model", "m"), s("type", "output")]),
        ]),
        sum_metric("claude_code.cost.usage", AggregationTemporality::Cumulative, vec![
            sum_point(60_000, 0, 0.5, vec![s("session.id", "s1"), s("model", "m")]),
        ]),
        gauge_metric("some.gauge", vec![sum_point(60_000, 0, 3.0, vec![])]),
    ]);
    let key = "a".repeat(64);
    req.resource_metrics[0].resource.as_mut().unwrap().attributes.push(s("agent_ops.project", &key));
    let (pts, skipped) = metrics_to_points(&req);
    assert_eq!(pts[0].attrs["agent_ops.project"], key);
    assert_eq!(skipped, 0);
    assert_eq!(pts.len(), 3);
    assert_eq!(pts[0].name, "claude_code.token.usage");
    assert_eq!(pts[0].temporality, Temporality::Delta);
    assert_eq!(pts[0].session_id.as_deref(), Some("s1"));
    assert_eq!(pts[0].kind.as_deref(), Some("output"));
    assert_eq!(pts[0].value, 1500.0);
    assert_eq!(pts[1].temporality, Temporality::Cumulative);
    assert_eq!(pts[2].temporality, Temporality::Gauge);
    assert_eq!(pts[0].series_key(), pts[0].clone().series_key());
    assert_ne!(pts[0].series_key(), pts[1].series_key());
}

#[test]
fn histograms_are_counted_as_skipped_not_dropped_silently() {
    use opentelemetry_proto::tonic::metrics::v1::{metric, Histogram, HistogramDataPoint, Metric};
    let m = Metric {
        name: "h".into(),
        data: Some(metric::Data::Histogram(Histogram { data_points: vec![HistogramDataPoint::default(); 2], aggregation_temporality: 1 })),
        ..Default::default()
    };
    let (pts, skipped) = metrics_to_points(&metrics("x", vec![m]));
    assert!(pts.is_empty());
    assert_eq!(skipped, 2);
}

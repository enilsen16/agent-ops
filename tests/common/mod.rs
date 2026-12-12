#![allow(dead_code)]
// Builders for OTLP requests shaped like Claude Code and Codex exports.

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, KeyValue};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::metrics::v1::{
    metric, number_data_point, AggregationTemporality, Gauge, Metric, NumberDataPoint,
    ResourceMetrics, ScopeMetrics, Sum,
};
use opentelemetry_proto::tonic::resource::v1::Resource;

pub const MS: u64 = 1_000_000;

pub fn s(k: &str, v: &str) -> KeyValue {
    KeyValue { key: k.into(), value: Some(AnyValue { value: Some(any_value::Value::StringValue(v.into())) }), ..Default::default() }
}
pub fn i(k: &str, v: i64) -> KeyValue {
    KeyValue { key: k.into(), value: Some(AnyValue { value: Some(any_value::Value::IntValue(v)) }), ..Default::default() }
}
pub fn d(k: &str, v: f64) -> KeyValue {
    KeyValue { key: k.into(), value: Some(AnyValue { value: Some(any_value::Value::DoubleValue(v)) }), ..Default::default() }
}
pub fn b(k: &str, v: bool) -> KeyValue {
    KeyValue { key: k.into(), value: Some(AnyValue { value: Some(any_value::Value::BoolValue(v)) }), ..Default::default() }
}

pub fn record(ts_ms: i64, body: &str, attrs: Vec<KeyValue>) -> LogRecord {
    LogRecord {
        time_unix_nano: ts_ms as u64 * MS,
        body: Some(AnyValue { value: Some(any_value::Value::StringValue(body.into())) }),
        attributes: attrs,
        ..Default::default()
    }
}

pub fn logs(service: &str, records: Vec<LogRecord>) -> ExportLogsServiceRequest {
    ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource { attributes: vec![s("service.name", service)], ..Default::default() }),
            scope_logs: vec![ScopeLogs { log_records: records, ..Default::default() }],
            ..Default::default()
        }],
    }
}

/// Claude Code sends numeric event fields as strings.
pub fn cc_api_request(ts_ms: i64, session: &str, model: &str, input: i64, output: i64, cache_read: i64, cost: f64, dur_ms: f64) -> LogRecord {
    record(ts_ms, "claude_code.api_request", vec![
        s("event.name", "api_request"),
        s("session.id", session),
        s("model", model),
        s("input_tokens", &input.to_string()),
        s("output_tokens", &output.to_string()),
        s("cache_read_tokens", &cache_read.to_string()),
        s("cache_creation_tokens", "0"),
        s("cost_usd", &cost.to_string()),
        s("duration_ms", &dur_ms.to_string()),
    ])
}

pub fn cc_tool_result(ts_ms: i64, session: &str, tool: &str, success: bool, dur_ms: f64) -> LogRecord {
    record(ts_ms, "claude_code.tool_result", vec![
        s("event.name", "tool_result"),
        s("session.id", session),
        s("tool_name", tool),
        s("success", if success { "true" } else { "false" }),
        s("duration_ms", &dur_ms.to_string()),
    ])
}

pub fn cc_api_error(ts_ms: i64, session: &str, model: &str) -> LogRecord {
    record(ts_ms, "claude_code.api_error", vec![
        s("event.name", "api_error"),
        s("session.id", session),
        s("model", model),
        s("error", "overloaded"),
        s("status_code", "529"),
    ])
}

pub fn sum_point(ts_ms: i64, start_ms: i64, value: f64, attrs: Vec<KeyValue>) -> NumberDataPoint {
    NumberDataPoint {
        start_time_unix_nano: start_ms as u64 * MS,
        time_unix_nano: ts_ms as u64 * MS,
        attributes: attrs,
        value: Some(number_data_point::Value::AsDouble(value)),
        ..Default::default()
    }
}

pub fn sum_metric(name: &str, temporality: AggregationTemporality, points: Vec<NumberDataPoint>) -> Metric {
    Metric {
        name: name.into(),
        data: Some(metric::Data::Sum(Sum { data_points: points, aggregation_temporality: temporality as i32, is_monotonic: true })),
        ..Default::default()
    }
}

pub fn gauge_metric(name: &str, points: Vec<NumberDataPoint>) -> Metric {
    Metric { name: name.into(), data: Some(metric::Data::Gauge(Gauge { data_points: points })), ..Default::default() }
}

pub fn metrics(service: &str, ms: Vec<Metric>) -> ExportMetricsServiceRequest {
    ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: Some(Resource { attributes: vec![s("service.name", service)], ..Default::default() }),
            scope_metrics: vec![ScopeMetrics { metrics: ms, ..Default::default() }],
            ..Default::default()
        }],
    }
}

pub fn temp_db(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("agent-ops-test-{}-{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("t.db")
}

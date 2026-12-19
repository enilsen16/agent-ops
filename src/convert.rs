//! OTLP protobuf requests to flat rows.

use crate::model::{Event, RawPoint, Span, Temporality};
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, KeyValue};
use opentelemetry_proto::tonic::metrics::v1::{metric, number_data_point, AggregationTemporality, NumberDataPoint};
use serde_json::{Map, Value};

/// Long prompt or tool-input attributes are cut so one event cannot bloat memory or the database.
pub const MAX_ATTR_CHARS: usize = 4096;

const KNOWN_PREFIXES: [&str; 3] = ["claude_code.", "codex.", "grok_code."];

// Claude Code names first, then Codex/Grok aliases.
const SESSION_KEYS: [&str; 2] = ["session.id", "conversation.id"];
const MODEL_KEYS: [&str; 2] = ["model", "slug"];
const INPUT_KEYS: [&str; 2] = ["input_tokens", "input_token_count"];
const OUTPUT_KEYS: [&str; 2] = ["output_tokens", "output_token_count"];
const CACHE_READ_KEYS: [&str; 2] = ["cache_read_tokens", "cached_token_count"];
const CACHE_CREATE_KEYS: [&str; 2] = ["cache_creation_tokens", "cache_write_token_count"];
const TOOL_KEYS: [&str; 1] = ["tool_name"];
const SUCCESS_KEYS: [&str; 1] = ["success"];
const DURATION_KEYS: [&str; 1] = ["duration_ms"];
const COST_KEYS: [&str; 2] = ["cost_usd", "usage.estimated_usd"];
const COST_MICROS_KEYS: [&str; 1] = ["cost_usd_micros"];
const DROP_KEYS: [&str; 2] = ["event.name", "service.name"];

/// Who the user is. Dropped by default, because agents read this data over SQL and the results
/// go to a remote model.
pub const IDENTITY_KEYS: &[&str] = &[
    "user.email", "user.account_uuid", "user.account_id", "user.id", "user.name",
    "organization.id", "team.id", "deployment.id", "enduser.id",
];

/// What the user said or ran. Replaced by `<key>_chars` by default.
pub const CONTENT_KEYS: &[&str] = &[
    "prompt", "tool_parameters", "tool_input", "tool_output", "tool_result", "full_command", "arguments",
    "api_request_body", "api_response_body", "request_body", "response_body", "response", "assistant_response",
    "text", "content",
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Privacy {
    pub keep_identity: bool,
    pub keep_content: bool,
}

pub fn normalize_event_name(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return "unknown".into();
    }
    for p in KNOWN_PREFIXES {
        if let Some(rest) = raw.strip_prefix(p) {
            return rest.to_string();
        }
    }
    raw.to_string()
}

fn any_to_json(v: &AnyValue) -> Value {
    match &v.value {
        Some(any_value::Value::StringValue(s)) => Value::String(cap(crate::redact::clean(s))),
        Some(any_value::Value::BoolValue(b)) => Value::Bool(*b),
        Some(any_value::Value::IntValue(i)) => Value::from(*i),
        Some(any_value::Value::DoubleValue(d)) => serde_json::Number::from_f64(*d).map(Value::Number).unwrap_or(Value::Null),
        Some(any_value::Value::ArrayValue(a)) => Value::Array(a.values.iter().map(any_to_json).collect()),
        Some(any_value::Value::KvlistValue(kv)) => Value::Object(kvs_to_map(&kv.values)),
        Some(any_value::Value::BytesValue(b)) => Value::String(format!("<{} bytes>", b.len())),
        // Newer proto revisions add variants (for example string references); keep them visible but opaque.
        #[allow(unreachable_patterns)]
        Some(_) => Value::Null,
        None => Value::Null,
    }
}

fn cap(s: &str) -> String {
    if s.len() <= MAX_ATTR_CHARS {
        return s.to_string();
    }
    match s.char_indices().nth(MAX_ATTR_CHARS) {
        None => s.to_string(),
        Some((idx, _)) => {
            let mut out = String::with_capacity(idx + "…[truncated]".len());
            out.push_str(&s[..idx]);
            out.push_str("…[truncated]");
            out
        }
    }
}

fn attribute_value(kv: &KeyValue) -> Value {
    if crate::redact::sensitive(&kv.key) {
        Value::String(crate::redact::MASK.into())
    } else {
        kv.value.as_ref().map(any_to_json).unwrap_or(Value::Null)
    }
}

fn kvs_to_map(kvs: &[KeyValue]) -> Map<String, Value> {
    let mut m = Map::new();
    for kv in kvs {
        m.insert(kv.key.clone(), attribute_value(kv));
    }
    m
}

fn scrubbed(kvs: &[KeyValue], p: &Privacy) -> Map<String, Value> {
    let mut m = Map::new();
    for kv in kvs {
        let key = kv.key.as_str();
        if !p.keep_identity && IDENTITY_KEYS.contains(&key) {
            continue;
        }
        if !p.keep_content && CONTENT_KEYS.contains(&key) {
            if let Some(AnyValue { value: Some(any_value::Value::StringValue(v)), .. }) = &kv.value {
                m.insert(format!("{key}_chars"), Value::from(v.chars().count()));
                continue;
            }
        }
        m.insert(kv.key.clone(), attribute_value(kv));
    }
    m
}

fn take_str(m: &mut Map<String, Value>, keys: &[&str]) -> Option<String> {
    let mut found = None;
    for k in keys {
        if let Some(v) = m.remove(*k) {
            if found.is_none() {
                found = match v {
                    Value::String(s) if !s.is_empty() => Some(s),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                };
            }
        }
    }
    found
}

fn take_f64(m: &mut Map<String, Value>, keys: &[&str]) -> Option<f64> {
    let mut found = None;
    for k in keys {
        if let Some(v) = m.remove(*k) {
            if found.is_none() {
                found = match v {
                    Value::Number(n) => n.as_f64(),
                    Value::String(s) => s.trim().parse::<f64>().ok(),
                    _ => None,
                };
            }
        }
    }
    found
}

fn take_i64(m: &mut Map<String, Value>, keys: &[&str]) -> Option<i64> {
    take_f64(m, keys).map(|f| f.round() as i64)
}

fn take_bool(m: &mut Map<String, Value>, keys: &[&str]) -> Option<bool> {
    let mut found = None;
    for k in keys {
        if let Some(v) = m.remove(*k) {
            if found.is_none() {
                found = match v {
                    Value::Bool(b) => Some(b),
                    Value::String(s) => match s.to_ascii_lowercase().as_str() {
                        "true" | "1" | "yes" => Some(true),
                        "false" | "0" | "no" => Some(false),
                        _ => None,
                    },
                    Value::Number(n) => n.as_i64().map(|i| i != 0),
                    _ => None,
                };
            }
        }
    }
    found
}

fn nanos_to_ms(n: u64) -> i64 {
    (n / 1_000_000) as i64
}

// T3 includes SQL text, URLs, process arguments and exception messages in
// some spans. Keep correlation fields and measurements, not arbitrary payloads.
fn t3_metadata(attrs: &mut Map<String, Value>, service: &str, pv: &Privacy) -> Option<String> {
    if !service.starts_with("t3code-") { return None; }
    if !pv.keep_content {
        attrs.retain(|key, v| (key == "agent_ops.project" && v.as_str().is_some_and(|s| s.len()==64 && s.bytes().all(|b| b.is_ascii_hexdigit())))
            || v.is_number() || v.is_boolean() || matches!(key.as_str(),
            "orchestration_v2.thread_id" | "orchestration_v2.run_id" | "orchestration_v2.command_type" |
            "threadId" | "runId" | "thread.id" | "t3.thread.id" | "rpc.method" | "rpc.system" |
            "rpc.system.name" | "mcp.method.name" | "http.request.method" | "http.route" |
            "db.system.name" | "git.operation" | "service.name" | "service.version" |
            "provider" | "model" | "exception.type" | "error.type" | "channel" | "event.name" |
            "operation" | "component" | "method" | "status" | "type" | "kind"));
    }
    ["orchestration_v2.thread_id", "threadId", "thread.id", "t3.thread.id"].iter()
        .find_map(|k| attrs.get(*k)?.as_str().map(String::from))
}

fn inherit_project(attrs: &mut Map<String, Value>, resource: &Map<String, Value>) {
    const KEY: &str = "agent_ops.project";
    if let Some(Value::String(key)) = resource.get(KEY) {
        if key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()) {
            attrs.entry(KEY).or_insert_with(|| Value::String(key.clone()));
        }
    }
}

fn service_of(resource_attrs: &Map<String, Value>) -> String {
    resource_attrs.get("service.name").and_then(|v| v.as_str()).unwrap_or("unknown").to_string()
}

pub fn logs_to_events(req: &ExportLogsServiceRequest, now_ms: i64) -> Vec<Event> {
    logs_to_events_with(req, now_ms, &Privacy::default())
}

pub fn logs_to_events_with(req: &ExportLogsServiceRequest, now_ms: i64, pv: &Privacy) -> Vec<Event> {
    let mut out = Vec::new();
    for rl in &req.resource_logs {
        let res = rl.resource.as_ref().map(|r| scrubbed(&r.attributes, pv)).unwrap_or_default();
        let service = service_of(&res);
        for sl in &rl.scope_logs {
            for rec in &sl.log_records {
                let mut attrs = res.clone();
                for (k, v) in scrubbed(&rec.attributes, pv) {
                    attrs.insert(k, v);
                }
                let thread = t3_metadata(&mut attrs, &service, pv);
                if !rec.trace_id.is_empty() { attrs.insert("trace_id".into(), Value::String(hex(&rec.trace_id))); }
                if !rec.span_id.is_empty() { attrs.insert("span_id".into(), Value::String(hex(&rec.span_id))); }
                if !rec.severity_text.is_empty() { attrs.insert("severity".into(), Value::String(rec.severity_text.clone())); }
                let body_name = rec.body.as_ref().and_then(|b| match &b.value {
                    Some(any_value::Value::StringValue(s)) => Some(s.clone()),
                    _ => None,
                });
                let attr_name = attrs.get("event.name").and_then(|v| v.as_str()).map(str::to_string);
                // Codex logs through tracing, whose OTLP bridge fills the record name from source
                // metadata, so the event.name attribute is the reliable name.
                let record_name = (!rec.event_name.is_empty()).then(|| rec.event_name.clone());
                let raw_name = if service.starts_with("t3code-") && !pv.keep_content {
                    // Only use short, static-looking log labels. Do not stringify complex bodies.
                    attr_name.or(record_name).or(body_name.filter(|s| s.len() <= 100 &&
                        s.bytes().all(|b| b.is_ascii_alphabetic() || b" .-_".contains(&b))))
                        .unwrap_or_else(|| "log".into())
                } else { attr_name.or(record_name).or(body_name).unwrap_or_default() };
                // Codex input_token_count includes cached tokens; Claude Code input_tokens does not.
                let input_includes_cached = attrs.contains_key("input_token_count") && !attrs.contains_key("input_tokens");
                let ts_ms = if rec.time_unix_nano > 0 {
                    nanos_to_ms(rec.time_unix_nano)
                } else if rec.observed_time_unix_nano > 0 {
                    nanos_to_ms(rec.observed_time_unix_nano)
                } else {
                    now_ms
                };
                let cost_usd = take_f64(&mut attrs, &COST_KEYS);
                let cost_micros = take_f64(&mut attrs, &COST_MICROS_KEYS);
                let mut e = Event {
                    ts_ms,
                    service: service.clone(),
                    event_name: normalize_event_name(crate::redact::clean(&raw_name)),
                    session_id: take_str(&mut attrs, &SESSION_KEYS).or(thread),
                    model: take_str(&mut attrs, &MODEL_KEYS),
                    tool_name: take_str(&mut attrs, &TOOL_KEYS),
                    success: take_bool(&mut attrs, &SUCCESS_KEYS),
                    duration_ms: take_f64(&mut attrs, &DURATION_KEYS),
                    input_tokens: take_i64(&mut attrs, &INPUT_KEYS),
                    output_tokens: take_i64(&mut attrs, &OUTPUT_KEYS),
                    cache_read_tokens: take_i64(&mut attrs, &CACHE_READ_KEYS),
                    cache_creation_tokens: take_i64(&mut attrs, &CACHE_CREATE_KEYS),
                    cost_usd: cost_usd.or_else(|| cost_micros.map(|m| m / 1_000_000.0)),
                    attrs: Map::new(),
                };
                if input_includes_cached {
                    if let (Some(i), Some(c)) = (e.input_tokens, e.cache_read_tokens) {
                        e.input_tokens = Some((i - c).max(0));
                    }
                }
                for k in DROP_KEYS {
                    attrs.remove(k);
                }
                e.attrs = attrs;
                out.push(e);
            }
        }
    }
    out
}

fn point_value(p: &NumberDataPoint) -> f64 {
    match p.value {
        Some(number_data_point::Value::AsDouble(d)) => d,
        Some(number_data_point::Value::AsInt(i)) => i as f64,
        None => 0.0,
    }
}

/// Returns number points plus the count of points of unsupported kinds (histograms, summaries).
pub fn metrics_to_points(req: &ExportMetricsServiceRequest) -> (Vec<RawPoint>, usize) {
    metrics_to_points_with(req, &Privacy::default())
}

pub fn metrics_to_points_with(req: &ExportMetricsServiceRequest, pv: &Privacy) -> (Vec<RawPoint>, usize) {
    let mut out = Vec::new();
    let mut skipped = 0usize;
    for rm in &req.resource_metrics {
        let res = rm.resource.as_ref().map(|r| kvs_to_map(&r.attributes)).unwrap_or_default();
        let service = service_of(&res);
        for sm in &rm.scope_metrics {
            for m in &sm.metrics {
                let (points, temporality) = match &m.data {
                    Some(metric::Data::Sum(s)) => {
                        let t = if s.aggregation_temporality == AggregationTemporality::Cumulative as i32 {
                            Temporality::Cumulative
                        } else {
                            Temporality::Delta
                        };
                        (&s.data_points, t)
                    }
                    Some(metric::Data::Gauge(g)) => (&g.data_points, Temporality::Gauge),
                    Some(metric::Data::Histogram(h)) => {
                        skipped += h.data_points.len();
                        continue;
                    }
                    Some(metric::Data::ExponentialHistogram(h)) => {
                        skipped += h.data_points.len();
                        continue;
                    }
                    Some(metric::Data::Summary(s)) => {
                        skipped += s.data_points.len();
                        continue;
                    }
                    None => continue,
                };
                for p in points {
                    let mut attrs = scrubbed(&p.attributes, pv);
                    inherit_project(&mut attrs, &res);
                    let thread = t3_metadata(&mut attrs, &service, pv);
                    out.push(RawPoint {
                        ts_ms: nanos_to_ms(p.time_unix_nano),
                        start_ms: nanos_to_ms(p.start_time_unix_nano),
                        service: service.clone(),
                        name: crate::redact::clean(&m.name).into(),
                        temporality,
                        session_id: take_str(&mut attrs, &SESSION_KEYS).or(thread),
                        model: take_str(&mut attrs, &MODEL_KEYS),
                        kind: take_str(&mut attrs, &["type"]),
                        value: point_value(p),
                        attrs,
                    });
                }
            }
        }
    }
    (out, skipped)
}

fn hex(b: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(b.len() * 2);
    for &x in b {
        out.push(LUT[(x >> 4) as usize] as char);
        out.push(LUT[(x & 0x0f) as usize] as char);
    }
    out
}

pub fn traces_to_spans(req: &ExportTraceServiceRequest) -> Vec<Span> {
    traces_to_spans_with(req, &Privacy::default())
}

pub fn traces_to_spans_with(req: &ExportTraceServiceRequest, pv: &Privacy) -> Vec<Span> {
    let mut out = Vec::new();
    for rs in &req.resource_spans {
        let res = rs.resource.as_ref().map(|r| kvs_to_map(&r.attributes)).unwrap_or_default();
        let service = service_of(&res);
        for ss in &rs.scope_spans {
            for sp in &ss.spans {
                let mut attrs = scrubbed(&sp.attributes, pv);
                inherit_project(&mut attrs, &res);
                let thread = t3_metadata(&mut attrs, &service, pv);
                if !sp.events.is_empty() { attrs.insert("otel.event_count".into(), Value::from(sp.events.len())); }
                if !sp.links.is_empty() {
                    attrs.insert("otel.links".into(), Value::Array(sp.links.iter().map(|l|
                        serde_json::json!({"trace_id":hex(&l.trace_id),"span_id":hex(&l.span_id)})).collect()));
                }
                out.push(Span {
                    trace_id: hex(&sp.trace_id),
                    span_id: hex(&sp.span_id),
                    parent_span_id: hex(&sp.parent_span_id),
                    service: service.clone(),
                    name: crate::redact::clean(&sp.name).into(),
                    start_ms: nanos_to_ms(sp.start_time_unix_nano),
                    end_ms: nanos_to_ms(sp.end_time_unix_nano),
                    status_code: sp.status.as_ref().map(|s| s.code).unwrap_or(0),
                    session_id: take_str(&mut attrs, &SESSION_KEYS).or(thread),
                    attrs,
                });
            }
        }
    }
    out
}

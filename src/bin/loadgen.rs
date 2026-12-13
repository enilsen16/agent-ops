//! Synthetic Claude Code telemetry for soak tests: OTLP/HTTP protobuf logs and delta metrics,
//! plus optional dashboard polling through the UI API.

use agent_ops::query::parse_duration_ms;
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, KeyValue};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::metrics::v1::{
    metric, number_data_point, AggregationTemporality, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, Sum,
};
use opentelemetry_proto::tonic::resource::v1::Resource;
use prost::Message;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

const MODELS: [(&str, f64, f64); 3] = [("claude-opus-5-5", 5.0, 25.0), ("claude-sonnet-5-5", 3.0, 15.0), ("claude-haiku-5-5", 1.0, 5.0)];
const TOOLS: [&str; 7] = ["Bash", "Edit", "Read", "Grep", "Write", "WebFetch", "Agent"];

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn f(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.f()
    }
    /// Skewed toward `lo`, like real token counts and latencies.
    fn skew(&mut self, lo: f64, hi: f64) -> f64 {
        lo * (hi / lo).powf(self.f().powf(1.6))
    }
}

fn s(k: &str, v: impl Into<String>) -> KeyValue {
    KeyValue { key: k.into(), value: Some(AnyValue { value: Some(any_value::Value::StringValue(v.into())) }), ..Default::default() }
}

struct Session {
    id: String,
    model: usize,
    ends_at_ms: i64,
    // Accumulated since the last metric export, sent as deltas.
    tokens: [f64; 4],
    cost: f64,
    lines_added: f64,
    lines_removed: f64,
}

fn new_session(r: &mut Rng, now: i64, n: u64) -> Session {
    let m = r.f();
    let model = if m < 0.5 { 0 } else if m < 0.9 { 1 } else { 2 };
    Session {
        id: format!("{:08x}-{n:04}", r.next() as u32),
        model,
        ends_at_ms: now + r.range(20.0 * 60e3, 180.0 * 60e3) as i64,
        tokens: [0.0; 4],
        cost: 0.0,
        lines_added: 0.0,
        lines_removed: 0.0,
    }
}

fn http(addr: &str, method: &str, path: &str, ctype: &str, body: &[u8]) -> std::io::Result<(u16, Vec<u8>)> {
    let mut c = TcpStream::connect(addr)?;
    c.set_read_timeout(Some(Duration::from_secs(30)))?;
    write!(c, "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())?;
    c.write_all(body)?;
    let mut buf = Vec::new();
    c.read_to_end(&mut buf)?;
    let head_end = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4).unwrap_or(buf.len());
    let status = std::str::from_utf8(&buf[..head_end.min(buf.len())]).ok().and_then(|h| h.split(' ').nth(1)).and_then(|c| c.parse().ok()).unwrap_or(0);
    Ok((status, buf[head_end..].to_vec()))
}

fn arg(args: &[String], name: &str, default: &str) -> String {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned().unwrap_or_else(|| default.into())
}

fn now_ms() -> i64 {
    agent_ops::now_ms()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let otlp = arg(&args, "--http", "127.0.0.1:4318");
    let ui = arg(&args, "--ui", "127.0.0.1:4319");
    let n_sessions: usize = arg(&args, "--sessions", "30").parse().unwrap();
    let rate: f64 = arg(&args, "--rate", "3").parse().unwrap(); // API requests/s across all sessions
    let duration = parse_duration_ms(&arg(&args, "--duration", "2m")).unwrap();
    let metrics_every = parse_duration_ms(&arg(&args, "--metrics-every", "60s")).unwrap();
    let dash_every = parse_duration_ms(&arg(&args, "--dash-every", "0s")).unwrap();
    let flush_every = 5_000i64; // Claude Code's default log export interval

    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    let t0 = now_ms();
    let mut serial = 0u64;
    let mut sessions: Vec<Session> = (0..n_sessions).map(|_| { serial += 1; new_session(&mut r, t0, serial) }).collect();
    let (mut sent_events, mut sent_points, mut rejected, mut dash_polls, mut dash_ms_total, mut dash_fail) = (0u64, 0u64, 0u64, 0u64, 0u128, 0u64);
    let (mut next_metrics, mut next_dash) = (t0 + metrics_every, t0 + dash_every.max(1));
    let started = Instant::now();

    while now_ms() - t0 < duration {
        let tick = now_ms();
        let per_session = rate * (flush_every as f64 / 1000.0) / n_sessions as f64;
        for sess in sessions.iter_mut() {
            let mut recs = Vec::new();
            let mut k = per_session;
            while k > 0.0 {
                if k < 1.0 && r.f() > k {
                    break;
                }
                k -= 1.0;
                let ts = tick - r.range(0.0, flush_every as f64) as i64;
                let (model, pin, pout) = MODELS[sess.model];
                let input = r.skew(20.0, 4_000.0).round();
                let output = r.skew(50.0, 6_000.0).round();
                let cache_read = r.skew(2_000.0, 180_000.0).round();
                let cache_create = if r.f() < 0.2 { r.skew(100.0, 20_000.0).round() } else { 0.0 };
                let cost = (input * pin + output * pout + cache_read * pin * 0.1 + cache_create * pin * 1.25) / 1e6;
                let dur = r.skew(400.0, 60_000.0);
                sess.tokens[0] += input;
                sess.tokens[1] += output;
                sess.tokens[2] += cache_read;
                sess.tokens[3] += cache_create;
                sess.cost += cost;
                let ns = |t: i64| t as u64 * 1_000_000;
                recs.push(LogRecord {
                    time_unix_nano: ns(ts),
                    body: Some(AnyValue { value: Some(any_value::Value::StringValue("claude_code.api_request".into())) }),
                    attributes: vec![
                        s("event.name", "api_request"), s("session.id", sess.id.clone()), s("model", model),
                        s("input_tokens", input.to_string()), s("output_tokens", output.to_string()),
                        s("cache_read_tokens", cache_read.to_string()), s("cache_creation_tokens", cache_create.to_string()),
                        s("cost_usd", format!("{cost:.6}")), s("duration_ms", format!("{dur:.0}")),
                    ],
                    ..Default::default()
                });
                let tool = TOOLS[(r.next() % TOOLS.len() as u64) as usize];
                let ok = r.f() > 0.08;
                if tool == "Edit" || tool == "Write" {
                    sess.lines_added += r.skew(1.0, 200.0).round();
                    sess.lines_removed += r.skew(1.0, 80.0).round();
                }
                recs.push(LogRecord {
                    time_unix_nano: ns(ts + 5),
                    body: Some(AnyValue { value: Some(any_value::Value::StringValue("claude_code.tool_result".into())) }),
                    attributes: vec![
                        s("event.name", "tool_result"), s("session.id", sess.id.clone()), s("tool_name", tool),
                        s("success", ok.to_string()), s("duration_ms", format!("{:.0}", r.skew(5.0, 30_000.0))),
                    ],
                    ..Default::default()
                });
                if r.f() < 0.01 {
                    recs.push(LogRecord {
                        time_unix_nano: ns(ts + 9),
                        body: Some(AnyValue { value: Some(any_value::Value::StringValue("claude_code.api_error".into())) }),
                        attributes: vec![s("event.name", "api_error"), s("session.id", sess.id.clone()), s("model", model), s("status_code", "529")],
                        ..Default::default()
                    });
                }
            }
            if recs.is_empty() {
                continue;
            }
            let n = recs.len() as u64;
            let req = ExportLogsServiceRequest {
                resource_logs: vec![ResourceLogs {
                    resource: Some(Resource { attributes: vec![s("service.name", "claude-code"), s("service.version", "loadgen")], ..Default::default() }),
                    scope_logs: vec![ScopeLogs { log_records: recs, ..Default::default() }],
                    ..Default::default()
                }],
            };
            match http(&otlp, "POST", "/v1/logs", "application/x-protobuf", &req.encode_to_vec()) {
                Ok((200, _)) => sent_events += n,
                Ok((code, _)) => { rejected += 1; eprintln!("logs: HTTP {code}") }
                Err(e) => { rejected += 1; eprintln!("logs: {e}") }
            }
        }

        if tick >= next_metrics {
            let start = next_metrics - metrics_every;
            let ns = |t: i64| t as u64 * 1_000_000;
            let mut ms = Vec::new();
            let pt = |v: f64, attrs: Vec<KeyValue>| NumberDataPoint {
                start_time_unix_nano: ns(start), time_unix_nano: ns(tick), attributes: attrs,
                value: Some(number_data_point::Value::AsDouble(v)), ..Default::default()
            };
            let mut tok = Vec::new();
            let mut cost = Vec::new();
            let mut loc = Vec::new();
            for sess in sessions.iter_mut() {
                let model = MODELS[sess.model].0;
                for (i, kind) in ["input", "output", "cacheRead", "cacheCreation"].iter().enumerate() {
                    if sess.tokens[i] > 0.0 {
                        tok.push(pt(sess.tokens[i], vec![s("session.id", sess.id.clone()), s("model", model), s("type", *kind)]));
                    }
                }
                if sess.cost > 0.0 {
                    cost.push(pt(sess.cost, vec![s("session.id", sess.id.clone()), s("model", model)]));
                }
                if sess.lines_added > 0.0 {
                    loc.push(pt(sess.lines_added, vec![s("session.id", sess.id.clone()), s("type", "added")]));
                    loc.push(pt(sess.lines_removed, vec![s("session.id", sess.id.clone()), s("type", "removed")]));
                }
                sess.tokens = [0.0; 4];
                sess.cost = 0.0;
                sess.lines_added = 0.0;
                sess.lines_removed = 0.0;
            }
            let sum = |name: &str, points: Vec<NumberDataPoint>| Metric {
                name: name.into(),
                data: Some(metric::Data::Sum(Sum { data_points: points, aggregation_temporality: AggregationTemporality::Delta as i32, is_monotonic: true })),
                ..Default::default()
            };
            let n = (tok.len() + cost.len() + loc.len()) as u64;
            ms.push(sum("claude_code.token.usage", tok));
            ms.push(sum("claude_code.cost.usage", cost));
            ms.push(sum("claude_code.lines_of_code.count", loc));
            let req = ExportMetricsServiceRequest {
                resource_metrics: vec![ResourceMetrics {
                    resource: Some(Resource { attributes: vec![s("service.name", "claude-code")], ..Default::default() }),
                    scope_metrics: vec![ScopeMetrics { metrics: ms, ..Default::default() }],
                    ..Default::default()
                }],
            };
            match http(&otlp, "POST", "/v1/metrics", "application/x-protobuf", &req.encode_to_vec()) {
                Ok((200, _)) => sent_points += n,
                Ok((code, _)) => { rejected += 1; eprintln!("metrics: HTTP {code}") }
                Err(e) => { rejected += 1; eprintln!("metrics: {e}") }
            }
            next_metrics += metrics_every;
        }

        if dash_every > 0 && tick >= next_dash {
            dash_polls += 1;
            // Every tenth poll uses a 7-day range, like someone widening the time picker.
            let range: i64 = if dash_polls % 10 == 0 { 7 * 86_400_000 } else { 6 * 3_600_000 };
            let bucket: i64 = [60_000i64, 300_000, 900_000, 3_600_000, 21_600_000].into_iter().find(|b| range / b <= 120).unwrap_or(21_600_000);
            let t = Instant::now();
            match http(&ui, "GET", "/api/dashboards/overview", "application/json", b"") {
                Ok((200, body)) => {
                    let d: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                    for p in d["panels"].as_array().cloned().unwrap_or_default() {
                        let q = serde_json::json!({ "sql": p["sql"], "from_ms": tick - range, "to_ms": tick, "bucket_ms": bucket });
                        match http(&ui, "POST", "/api/query", "application/json", q.to_string().as_bytes()) {
                            Ok((200, _)) => {}
                            Ok((code, b)) => { dash_fail += 1; eprintln!("panel {}: HTTP {code} {}", p["title"], String::from_utf8_lossy(&b)) }
                            Err(e) => { dash_fail += 1; eprintln!("panel: {e}") }
                        }
                    }
                }
                other => { dash_fail += 1; eprintln!("dashboard: {other:?}") }
            }
            dash_ms_total += t.elapsed().as_millis();
            next_dash += dash_every;
        }

        for sess in sessions.iter_mut() {
            if tick > sess.ends_at_ms {
                serial += 1;
                *sess = new_session(&mut r, tick, serial);
            }
        }
        let spent = now_ms() - tick;
        std::thread::sleep(Duration::from_millis((flush_every - spent).max(0) as u64));
    }
    println!(
        "{}",
        serde_json::json!({
            "elapsed_s": started.elapsed().as_secs(),
            "sessions_started": serial,
            "events_sent": sent_events,
            "metric_points_sent": sent_points,
            "rejected_requests": rejected,
            "dashboard_polls": dash_polls,
            "dashboard_avg_ms": if dash_polls > 0 { dash_ms_total / dash_polls as u128 } else { 0 },
            "dashboard_failures": dash_fail,
        })
    );
}

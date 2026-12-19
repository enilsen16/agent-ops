//! Incremental summaries. Each write batch is folded into per-minute and per-hour rows that
//! dashboards read instead of scanning raw events.

use crate::model::{Event, MetricPoint};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grain {
    Minute,
    Hour,
}

impl Grain {
    pub fn ms(self) -> i64 {
        match self {
            Grain::Minute => 60_000,
            Grain::Hour => 3_600_000,
        }
    }
    pub fn suffix(self) -> &'static str {
        match self {
            Grain::Minute => "minute",
            Grain::Hour => "hour",
        }
    }
}

pub fn bucket_start(ts_ms: i64, g: Grain) -> i64 {
    ts_ms.div_euclid(g.ms()) * g.ms()
}

/// Upper bounds (ms) of the API latency histogram. Buckets merge across time by addition.
pub const LATENCY_BOUNDS_MS: [i64; 14] = [100, 250, 500, 750, 1_000, 1_500, 2_500, 4_000, 6_000, 10_000, 15_000, 30_000, 60_000, 120_000];
pub const OVERFLOW_LE_MS: i64 = i64::MAX;

pub fn latency_le(ms: f64) -> i64 {
    LATENCY_BOUNDS_MS.iter().copied().find(|b| ms <= *b as f64).unwrap_or(OVERFLOW_LE_MS)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ApiKey {
    pub bucket_ms: i64,
    pub service: String,
    pub session_id: String,
    pub model: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ApiAgg {
    pub requests: i64,
    pub errors: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cost_usd: f64,
    pub duration_ms_sum: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolKey {
    pub bucket_ms: i64,
    pub service: String,
    pub session_id: String,
    pub tool_name: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolAgg {
    pub calls: i64,
    pub failures: i64,
    pub duration_ms_sum: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LatKey {
    pub bucket_ms: i64,
    pub service: String,
    pub model: String,
    pub le_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MetricKey {
    pub bucket_ms: i64,
    pub service: String,
    pub name: String,
    pub session_id: String,
    pub model: String,
    pub kind: String,
}

#[derive(Debug, Default)]
pub struct Rollups {
    pub api: HashMap<ApiKey, ApiAgg>,
    pub tool: HashMap<ToolKey, ToolAgg>,
    pub latency: HashMap<LatKey, i64>,
    pub metric: HashMap<MetricKey, f64>,
}

impl Rollups {
    /// Aggregates per-minute rollups into per-hour rollups without rescanning raw rows.
    pub fn to_hour(&self) -> Rollups {
        let mut r = Rollups::default();
        for (k, a) in &self.api {
            let entry = r
                .api
                .entry(ApiKey {
                    bucket_ms: bucket_start(k.bucket_ms, Grain::Hour),
                    service: k.service.clone(),
                    session_id: k.session_id.clone(),
                    model: k.model.clone(),
                })
                .or_default();
            entry.requests += a.requests;
            entry.errors += a.errors;
            entry.input_tokens += a.input_tokens;
            entry.output_tokens += a.output_tokens;
            entry.cache_read_tokens += a.cache_read_tokens;
            entry.cache_creation_tokens += a.cache_creation_tokens;
            entry.cost_usd += a.cost_usd;
            entry.duration_ms_sum += a.duration_ms_sum;
        }
        for (k, t) in &self.tool {
            let entry = r
                .tool
                .entry(ToolKey {
                    bucket_ms: bucket_start(k.bucket_ms, Grain::Hour),
                    service: k.service.clone(),
                    session_id: k.session_id.clone(),
                    tool_name: k.tool_name.clone(),
                })
                .or_default();
            entry.calls += t.calls;
            entry.failures += t.failures;
            entry.duration_ms_sum += t.duration_ms_sum;
        }
        for (k, &n) in &self.latency {
            *r.latency
                .entry(LatKey {
                    bucket_ms: bucket_start(k.bucket_ms, Grain::Hour),
                    service: k.service.clone(),
                    model: k.model.clone(),
                    le_ms: k.le_ms,
                })
                .or_default() += n;
        }
        for (k, &v) in &self.metric {
            *r.metric
                .entry(MetricKey {
                    bucket_ms: bucket_start(k.bucket_ms, Grain::Hour),
                    service: k.service.clone(),
                    name: k.name.clone(),
                    session_id: k.session_id.clone(),
                    model: k.model.clone(),
                    kind: k.kind.clone(),
                })
                .or_default() += v;
        }
        r
    }
}

fn has_tokens(e: &Event) -> bool {
    e.input_tokens.is_some() || e.output_tokens.is_some() || e.cache_read_tokens.is_some() || e.cache_creation_tokens.is_some()
}

fn failed_attempt(e: &Event) -> bool {
    let status = e
        .attrs
        .get("http.response.status_code")
        .or_else(|| e.attrs.get("status_code"))
        .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()));
    e.attrs.contains_key("error.message")
        || e.attrs.contains_key("error_message")
        || status.is_some_and(|s| s >= 400)
}

pub fn rollup(events: &[Event], points: &[MetricPoint], g: Grain) -> Rollups {
    let mut r = Rollups::default();
    for e in events {
        // Codex sends responses over websockets as well as HTTP; each is one model request.
        let is_req = e.event_name == "api_request" || e.event_name == "websocket_request";
        let is_err = e.event_name == "api_error" || (is_req && failed_attempt(e));
        // Codex reports tokens on sse_event and cost on turn_cost, so those count toward usage too.
        let is_api = is_req || is_err || has_tokens(e) || e.cost_usd.is_some();
        let is_tool = e.event_name == "tool_result";
        if !is_api && !is_tool {
            continue;
        }
        let bucket_ms = bucket_start(e.ts_ms, g);
        let session = e.session_id.as_deref().unwrap_or("");
        if is_api {
            let a = r
                .api
                .entry(ApiKey { bucket_ms, service: e.service.clone(), session_id: session.to_owned(), model: e.model.clone().unwrap_or_default() })
                .or_default();
            a.requests += is_req as i64;
            a.errors += is_err as i64;
            a.input_tokens += e.input_tokens.unwrap_or(0);
            a.output_tokens += e.output_tokens.unwrap_or(0);
            a.cache_read_tokens += e.cache_read_tokens.unwrap_or(0);
            a.cache_creation_tokens += e.cache_creation_tokens.unwrap_or(0);
            a.cost_usd += e.cost_usd.unwrap_or(0.0);
            if is_req {
                a.duration_ms_sum += e.duration_ms.unwrap_or(0.0);
                if let Some(d) = e.duration_ms {
                    *r.latency
                        .entry(LatKey { bucket_ms, service: e.service.clone(), model: e.model.clone().unwrap_or_default(), le_ms: latency_le(d) })
                        .or_default() += 1;
                }
            }
        }
        if is_tool {
            let t = r
                .tool
                .entry(ToolKey { bucket_ms, service: e.service.clone(), session_id: session.to_owned(), tool_name: e.tool_name.clone().unwrap_or_default() })
                .or_default();
            t.calls += 1;
            t.failures += (e.success == Some(false)) as i64;
            t.duration_ms_sum += e.duration_ms.unwrap_or(0.0);
        }
    }
    for p in points.iter().filter(|p| !p.is_gauge) {
        *r.metric
            .entry(MetricKey {
                bucket_ms: bucket_start(p.ts_ms, g),
                service: p.service.clone(),
                name: p.name.clone(),
                session_id: p.session_id.clone().unwrap_or_default(),
                model: p.model.clone().unwrap_or_default(),
                kind: p.kind.clone().unwrap_or_default(),
            })
            .or_default() += p.value;
    }
    r
}

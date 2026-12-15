use serde_json::{Map, Value};

/// One OTLP log record, with the fields that dashboards aggregate pulled out of the attributes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Event {
    pub ts_ms: i64,
    pub service: String,
    pub event_name: String,
    pub session_id: Option<String>,
    pub model: Option<String>,
    pub tool_name: Option<String>,
    pub success: Option<bool>,
    pub duration_ms: Option<f64>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub cost_usd: Option<f64>,
    pub attrs: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Temporality {
    Delta,
    Cumulative,
    Gauge,
}

/// A number data point as received, before cumulative series are turned into deltas.
#[derive(Debug, Clone, PartialEq)]
pub struct RawPoint {
    pub ts_ms: i64,
    pub start_ms: i64,
    pub service: String,
    pub name: String,
    pub temporality: Temporality,
    pub session_id: Option<String>,
    pub model: Option<String>,
    pub kind: Option<String>,
    pub value: f64,
    pub attrs: Map<String, Value>,
}

impl RawPoint {
    /// Identity of the time series this point belongs to.
    pub fn series_key(&self) -> String {
        let attrs = if self.attrs.is_empty() {
            "{}".to_string()
        } else {
            serde_json::to_string(&self.attrs).unwrap_or_else(|_| "{}".into())
        };
        format!(
            "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
            self.service,
            self.name,
            self.session_id.as_deref().unwrap_or(""),
            self.model.as_deref().unwrap_or(""),
            self.kind.as_deref().unwrap_or(""),
            attrs
        )
    }
}

/// A stored metric point: `value` is a delta for sums and the raw value for gauges.
#[derive(Debug, Clone, PartialEq)]
pub struct MetricPoint {
    pub ts_ms: i64,
    pub service: String,
    pub name: String,
    pub session_id: Option<String>,
    pub model: Option<String>,
    pub kind: Option<String>,
    pub value: f64,
    pub is_gauge: bool,
    pub attrs: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Span {
    pub trace_id: String,
    pub span_id: String,
    pub parent_span_id: String,
    pub service: String,
    pub name: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub status_code: i32,
    pub session_id: Option<String>,
    pub attrs: Map<String, Value>,
}

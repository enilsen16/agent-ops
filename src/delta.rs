//! Turns cumulative sums into deltas so every stored sum point can be added up directly.

use crate::model::{MetricPoint, RawPoint, Temporality};
use std::collections::HashMap;

struct Last {
    start_ms: i64,
    value: f64,
    seen_ms: i64,
}

#[derive(Default)]
pub struct DeltaTracker {
    series: HashMap<String, Last>,
}

impl DeltaTracker {
    pub fn apply(&mut self, p: RawPoint) -> Option<MetricPoint> {
        let value = match p.temporality {
            Temporality::Delta | Temporality::Gauge => p.value,
            Temporality::Cumulative => {
                let key = p.series_key();
                let delta = match self.series.get(&key) {
                    // A new start time or a drop means the exporter restarted: the value counts from zero again.
                    Some(last) if last.start_ms == p.start_ms && p.value >= last.value => p.value - last.value,
                    _ => p.value,
                };
                self.series.insert(key, Last { start_ms: p.start_ms, value: p.value, seen_ms: p.ts_ms });
                delta
            }
        };
        Some(MetricPoint {
            ts_ms: p.ts_ms,
            service: p.service,
            name: p.name,
            session_id: p.session_id,
            model: p.model,
            kind: p.kind,
            value,
            is_gauge: p.temporality == Temporality::Gauge,
            attrs: p.attrs,
        })
    }

    /// Drops state for series not seen since `before_ms`; sessions end and their series never come back.
    pub fn prune(&mut self, before_ms: i64) {
        self.series.retain(|_, l| l.seen_ms >= before_ms);
    }

    pub fn len(&self) -> usize {
        self.series.len()
    }

    pub fn is_empty(&self) -> bool {
        self.series.is_empty()
    }
}

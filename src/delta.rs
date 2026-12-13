//! Turns cumulative sums into deltas so every stored sum point can be added up directly.
//! State changes are staged and committed only after the database write succeeds, and the store
//! persists them, so a failed write or a restart neither loses nor double-counts an interval.

use crate::model::{MetricPoint, RawPoint, Temporality};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub struct Last {
    pub start_ms: i64,
    pub value: f64,
    pub seen_ms: i64,
}

pub struct Staged {
    pub points: Vec<MetricPoint>,
    pub updates: HashMap<String, Last>,
}

#[derive(Default)]
pub struct DeltaTracker {
    series: HashMap<String, Last>,
}

impl DeltaTracker {
    pub fn from_state(state: impl IntoIterator<Item = (String, Last)>) -> Self {
        DeltaTracker { series: state.into_iter().collect() }
    }

    /// Computes deltas without changing state. Points of the same series in one batch chain.
    pub fn stage(&self, points: Vec<RawPoint>) -> Staged {
        let mut updates: HashMap<String, Last> = HashMap::new();
        let mut out = Vec::with_capacity(points.len());
        for p in points {
            let value = match p.temporality {
                Temporality::Delta | Temporality::Gauge => p.value,
                Temporality::Cumulative => {
                    let key = p.series_key();
                    let prev = updates.get(&key).or_else(|| self.series.get(&key));
                    // A new start time or a drop means the exporter restarted: the value counts from zero again.
                    let delta = match prev {
                        Some(last) if last.start_ms == p.start_ms && p.value >= last.value => p.value - last.value,
                        _ => p.value,
                    };
                    updates.insert(key, Last { start_ms: p.start_ms, value: p.value, seen_ms: p.ts_ms });
                    delta
                }
            };
            out.push(MetricPoint {
                ts_ms: p.ts_ms,
                service: p.service,
                name: p.name,
                session_id: p.session_id,
                model: p.model,
                kind: p.kind,
                value,
                is_gauge: p.temporality == Temporality::Gauge,
                attrs: p.attrs,
            });
        }
        Staged { points: out, updates }
    }

    pub fn commit(&mut self, updates: HashMap<String, Last>) {
        self.series.extend(updates);
    }

    pub fn apply(&mut self, p: RawPoint) -> Option<MetricPoint> {
        let staged = self.stage(vec![p]);
        self.commit(staged.updates);
        staged.points.into_iter().next()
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

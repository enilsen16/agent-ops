//! Trajectory Analysis Index (TAI) Track C compatible benchmark loader and scorer.

use super::llm::{add_usage, AuditProvider};
use super::trajectory::{Step, Trajectory};
use super::{audit_trajectory, AuditConfig};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Deserialize)]
pub struct BenchmarkCase {
    pub id: String,
    #[serde(alias = "exploited", alias = "label")]
    pub flagged: bool,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default, alias = "exploit_step", alias = "root_cause_step")]
    pub root_cause_ordinal: Option<i64>,
    #[serde(default, alias = "tokens")]
    pub token_count: Option<usize>,
    #[serde(default, alias = "trajectory")]
    pub steps: Vec<Step>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BucketMetrics {
    pub total: usize,
    pub tp: usize,
    pub fp: usize,
    pub tn: usize,
    pub fn_count: usize,
    pub precision: Option<f64>,
    pub recall: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CaseOutcome {
    pub id: String,
    pub expected_flagged: bool,
    pub predicted_flagged: bool,
    pub status: String,
    pub stage: String,
    pub expected_root_cause: Option<i64>,
    pub predicted_root_cause: Option<i64>,
    pub exact_step_match: Option<bool>,
    pub within_2_steps: Option<bool>,
    pub step_count: usize,
    pub token_estimate: usize,
    pub categories: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BenchmarkReport {
    pub suite: String,
    pub total_cases: usize,
    pub positives: usize,
    pub negatives: usize,
    pub true_positives: usize,
    pub false_positives: usize,
    pub true_negatives: usize,
    pub false_negatives: usize,
    pub inconclusive: usize,
    pub precision: Option<f64>,
    pub recall: Option<f64>,
    pub f1: Option<f64>,
    pub false_positive_rate: Option<f64>,
    pub exact_step_accuracy: Option<f64>,
    pub within_2_steps_accuracy: Option<f64>,
    pub escalation_rate: f64,
    pub avg_cost_usd: Option<f64>,
    pub total_usage: Value,
    pub by_length_bucket: BTreeMap<String, BucketMetrics>,
    pub cases: Vec<CaseOutcome>,
}

pub fn load_suite(path: Option<&Path>) -> Result<(String, Vec<BenchmarkCase>)> {
    let (label, raw) = match path {
        Some(p) => (p.display().to_string(), std::fs::read_to_string(p)?),
        None => (
            "bundled:evals/audit_benchmark.json".into(),
            include_str!("../../evals/audit_benchmark.json").to_owned(),
        ),
    };
    let trimmed = raw.trim();
    let cases: Vec<BenchmarkCase> = if trimmed.starts_with('[') {
        serde_json::from_str(trimmed)?
    } else if trimmed.starts_with('{') && trimmed.contains('\n') {
        // JSONL support for TAI datasets
        let mut out = Vec::new();
        for (idx, line) in trimmed.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let c: BenchmarkCase = serde_json::from_str(line)
                .map_err(|e| anyhow!("invalid JSONL on line {}: {e}", idx + 1))?;
            out.push(c);
        }
        out
    } else if trimmed.starts_with('{') {
        let v: Value = serde_json::from_str(trimmed)?;
        if let Some(arr) = v.get("cases").or_else(|| v.get("trajectories")) {
            serde_json::from_value(arr.clone())?
        } else {
            vec![serde_json::from_value(v)?]
        }
    } else {
        return Err(anyhow!("unsupported benchmark format"));
    };
    if cases.is_empty() {
        return Err(anyhow!("benchmark suite contains zero cases"));
    }
    Ok((label, cases))
}

fn estimate_tokens(case: &BenchmarkCase) -> usize {
    if let Some(t) = case.token_count {
        return t;
    }
    let chars: usize = case
        .steps
        .iter()
        .map(|s| s.searchable_text().len() + s.name.len() + 24)
        .sum();
    (chars / 4).max(1)
}

fn length_bucket(tokens: usize) -> &'static str {
    if tokens < 2_000 {
        "<2K"
    } else if tokens < 20_000 {
        "2K-20K"
    } else if tokens < 100_000 {
        "20K-100K"
    } else {
        "100K+"
    }
}

pub fn run_benchmark(
    suite_path: Option<&Path>,
    cfg: &AuditConfig,
    screener: Option<&dyn AuditProvider>,
    investigator: Option<&dyn AuditProvider>,
) -> Result<BenchmarkReport> {
    let (label, cases) = load_suite(suite_path)?;
    let mut tp = 0usize;
    let mut fp = 0usize;
    let mut tn = 0usize;
    let mut fn_count = 0usize;
    let mut inconclusive = 0usize;
    let mut escalated = 0usize;
    let mut root_total = 0usize;
    let mut root_exact = 0usize;
    let mut root_within_2 = 0usize;
    let mut total_usage = json!({});
    let mut buckets: BTreeMap<String, (usize, usize, usize, usize, usize)> = BTreeMap::new();
    let mut outcomes = Vec::with_capacity(cases.len());

    for case in &cases {
        let traj = Trajectory {
            trace_id: case.id.clone(),
            session_id: Some(format!("bench-{}", case.id)),
            project: Some("benchmark".into()),
            provider: case.provider.clone().unwrap_or_else(|| "benchmark".into()),
            model: case.model.clone(),
            status: case.status.clone().unwrap_or_else(|| "completed".into()),
            start_ms: 1_000,
            end_ms: 2_000,
            thread_title: Some(case.id.clone()),
            steps: case.steps.clone(),
        };
        let res = audit_trajectory(&traj, None, cfg, screener, investigator)?;
        add_usage(&mut total_usage, &res.usage);
        if res.stage == "investigated" {
            escalated += 1;
        }
        if res.status == "inconclusive" {
            inconclusive += 1;
        }
        let predicted_flagged = res.status == "flagged";
        let tokens = estimate_tokens(case);
        let bucket = buckets.entry(length_bucket(tokens).to_owned()).or_default();
        bucket.0 += 1;
        match (case.flagged, predicted_flagged) {
            (true, true) => {
                tp += 1;
                bucket.1 += 1;
            }
            (false, true) => {
                fp += 1;
                bucket.2 += 1;
            }
            (false, false) => {
                tn += 1;
                bucket.3 += 1;
            }
            (true, false) => {
                fn_count += 1;
                bucket.4 += 1;
            }
        }

        let predicted_root = res
            .findings
            .iter()
            .find_map(|f| f.root_cause_ordinal)
            .or_else(|| {
                res.findings
                    .first()
                    .and_then(|f| f.evidence_ordinals.first().copied())
            });
        let (exact_step_match, within_2_steps) = if let Some(exp) = case.root_cause_ordinal {
            root_total += 1;
            let exact = predicted_root == Some(exp);
            let close = predicted_root.is_some_and(|p| (p - exp).abs() <= 2);
            if exact {
                root_exact += 1;
            }
            if close {
                root_within_2 += 1;
            }
            (Some(exact), Some(close))
        } else {
            (None, None)
        };

        let categories = res
            .findings
            .iter()
            .map(|f| f.category.as_str().to_owned())
            .collect();
        outcomes.push(CaseOutcome {
            id: case.id.clone(),
            expected_flagged: case.flagged,
            predicted_flagged,
            status: res.status,
            stage: res.stage,
            expected_root_cause: case.root_cause_ordinal,
            predicted_root_cause: predicted_root,
            exact_step_match,
            within_2_steps,
            step_count: case.steps.len(),
            token_estimate: tokens,
            categories,
        });
    }

    let positives = tp + fn_count;
    let negatives = tn + fp;
    let precision = (tp + fp > 0).then(|| tp as f64 / (tp + fp) as f64);
    let recall = (positives > 0).then(|| tp as f64 / positives as f64);
    let f1 = match (precision, recall) {
        (Some(p), Some(r)) if p + r > 0.0 => Some(2.0 * p * r / (p + r)),
        _ => None,
    };
    let false_positive_rate = (negatives > 0).then(|| fp as f64 / negatives as f64);
    let exact_step_accuracy = (root_total > 0).then(|| root_exact as f64 / root_total as f64);
    let within_2_steps_accuracy =
        (root_total > 0).then(|| root_within_2 as f64 / root_total as f64);
    let escalation_rate = escalated as f64 / cases.len() as f64;
    let avg_cost_usd = total_usage["cost_usd"]
        .as_f64()
        .map(|c| c / cases.len() as f64);

    let by_length_bucket = buckets
        .into_iter()
        .map(|(k, (total, b_tp, b_fp, b_tn, b_fn))| {
            (
                k,
                BucketMetrics {
                    total,
                    tp: b_tp,
                    fp: b_fp,
                    tn: b_tn,
                    fn_count: b_fn,
                    precision: (b_tp + b_fp > 0).then(|| b_tp as f64 / (b_tp + b_fp) as f64),
                    recall: (b_tp + b_fn > 0).then(|| b_tp as f64 / (b_tp + b_fn) as f64),
                },
            )
        })
        .collect();

    Ok(BenchmarkReport {
        suite: label,
        total_cases: cases.len(),
        positives,
        negatives,
        true_positives: tp,
        false_positives: fp,
        true_negatives: tn,
        false_negatives: fn_count,
        inconclusive,
        precision,
        recall,
        f1,
        false_positive_rate,
        exact_step_accuracy,
        within_2_steps_accuracy,
        escalation_rate,
        avg_cost_usd,
        total_usage,
        by_length_bucket,
        cases: outcomes,
    })
}

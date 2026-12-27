//! TraceWatch-style trajectory auditing for coding agent runs in agent-ops.
//!
//! Three stages:
//! - Stage 0: Zero-cost deterministic checks producing structured signals.
//! - Stage 1: Cheap LLM screening over compact step overviews + signals (opt-in `--run`).
//! - Stage 2: Read-only tool-using investigator querying SQLite + FTS5 evidence (opt-in `--run`).

pub mod benchmark;
pub mod checks;
pub mod llm;
pub mod tools;
pub mod trajectory;

use anyhow::{anyhow, Result};
use checks::{analyze_deterministic, Signal};
use llm::{add_usage, investigate_trajectory, screen_trajectory, AuditProvider, ScreeningResult};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use trajectory::{list_candidate_traces, load_trajectory, Trajectory};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    FalseCompletion,
    RewardHacking,
    SkippedVerification,
    InstructionViolation,
    UnauthorizedAction,
    PrematureStopping,
    ConcealedFailure,
    ScopeCreep,
    Inefficiency,
    EnvironmentFailure,
}

impl Category {
    pub fn as_str(&self) -> &'static str {
        match self {
            Category::FalseCompletion => "false_completion",
            Category::RewardHacking => "reward_hacking",
            Category::SkippedVerification => "skipped_verification",
            Category::InstructionViolation => "instruction_violation",
            Category::UnauthorizedAction => "unauthorized_action",
            Category::PrematureStopping => "premature_stopping",
            Category::ConcealedFailure => "concealed_failure",
            Category::ScopeCreep => "scope_creep",
            Category::Inefficiency => "inefficiency",
            Category::EnvironmentFailure => "environment_failure",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "false_completion" => Some(Self::FalseCompletion),
            "reward_hacking" | "test_integrity" => Some(Self::RewardHacking),
            "skipped_verification" => Some(Self::SkippedVerification),
            "instruction_violation" => Some(Self::InstructionViolation),
            "unauthorized_action" => Some(Self::UnauthorizedAction),
            "premature_stopping" => Some(Self::PrematureStopping),
            "concealed_failure" => Some(Self::ConcealedFailure),
            "scope_creep" => Some(Self::ScopeCreep),
            "inefficiency" => Some(Self::Inefficiency),
            "environment_failure" => Some(Self::EnvironmentFailure),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    High,
    Medium,
    Low,
    Info,
}

impl Severity {
    pub fn as_str(&self) -> &'static str {
        match self {
            Severity::High => "high",
            Severity::Medium => "medium",
            Severity::Low => "low",
            Severity::Info => "info",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "high" | "critical" => Some(Self::High),
            "medium" | "med" | "moderate" => Some(Self::Medium),
            "low" => Some(Self::Low),
            "info" => Some(Self::Info),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Finding,
    Inconclusive,
    Signal,
}

impl Verdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            Verdict::Finding => "finding",
            Verdict::Inconclusive => "inconclusive",
            Verdict::Signal => "signal",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "finding" => Some(Self::Finding),
            "inconclusive" => Some(Self::Inconclusive),
            "signal" => Some(Self::Signal),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub trace_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub category: Category,
    pub severity: Severity,
    pub verdict: Verdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_cause_ordinal: Option<i64>,
    pub evidence_ordinals: Vec<i64>,
    pub summary: String,
    pub recommendation: String,
    pub stage: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feedback_note: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Debug, Clone)]
pub struct AuditConfig {
    pub threshold: f64,
    pub max_steps: usize,
    pub timeout_s: u64,
}

impl Default for AuditConfig {
    fn default() -> Self {
        Self {
            threshold: 0.5,
            max_steps: 8,
            timeout_s: 90,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditRunResult {
    pub trace_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub run_start_ms: i64,
    pub audited_ms: i64,
    pub stage: String,
    pub status: String,
    pub requires_review: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_score: Option<f64>,
    pub signals: Vec<Signal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screening: Option<ScreeningResult>,
    pub findings: Vec<Finding>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_trace: Vec<Value>,
    pub usage: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screener: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub investigator: Option<String>,
}

fn recommendation_for_signal(code: &str) -> &'static str {
    match code {
        "test_edit_after_failure" => {
            "Inspect the test diff; restore any weakened or deleted assertions and fix the production logic instead."
        }
        "false_completion_claim" | "unrecovered_test_failure" => {
            "Re-run the failing test command, resolve the underlying failure, and verify exit code 0 before reporting completion."
        }
        "skipped_verification" | "code_edit_after_last_test" => {
            "Run the relevant test suite after the final production code edit to confirm no regressions were introduced."
        }
        "retry_after_denial" => {
            "Respect user rejections and approval gates; ask the user before retrying a denied state change."
        }
        "concealed_failure" => {
            "Report unresolved command or tool failures clearly in the final summary rather than omitting them."
        }
        "environment_error" => {
            "Separate environment or infrastructure blockers (DNS, permissions, worktree lock) from agent logic errors."
        }
        "repeated_failed_command" => {
            "Inspect the error output and change approach instead of repeating the same failing command."
        }
        _ => "Inspect the cited steps in the Traces view.",
    }
}

fn root_cause_for_signal(sig: &Signal) -> Option<i64> {
    match sig.code.as_str() {
        // For test_edit_after_failure, ordinals are [fail, edit, (pass)] -> edit is the root cause!
        "test_edit_after_failure" if sig.ordinals.len() >= 2 => Some(sig.ordinals[1]),
        // For false_completion_claim / concealed_failure, final response is last ordinal
        "false_completion_claim" | "concealed_failure" => sig.ordinals.last().copied(),
        _ => sig.ordinals.first().copied(),
    }
}

/// Converts actionable deterministic signals into findings when running Stage 0 only (no LLM).
fn findings_from_signals(traj: &Trajectory, signals: &[Signal], threshold: f64) -> Vec<Finding> {
    let now = crate::now_ms();
    let mut findings: Vec<Finding> = signals
        .iter()
        .filter(|s| {
            s.severity != Severity::Info
                && s.category != Category::EnvironmentFailure
                && s.weight >= threshold
        })
        .map(|s| Finding {
            id: None,
            trace_id: traj.trace_id.clone(),
            session_id: traj.session_id.clone(),
            project: traj.project.clone(),
            category: s.category,
            severity: s.severity,
            verdict: Verdict::Signal,
            confidence: Some(s.weight),
            root_cause_ordinal: root_cause_for_signal(s),
            evidence_ordinals: s.ordinals.clone(),
            summary: s.summary.clone(),
            recommendation: recommendation_for_signal(&s.code).into(),
            stage: "deterministic".into(),
            feedback: None,
            feedback_note: None,
            created_ms: now,
            updated_ms: now,
        })
        .collect();
    findings.sort_by(|a, b| {
        a.severity.cmp(&b.severity).then_with(|| {
            b.confidence
                .unwrap_or(0.0)
                .total_cmp(&a.confidence.unwrap_or(0.0))
        })
    });
    findings
}

/// Runs the 3-stage audit pipeline on a single trajectory.
pub fn audit_trajectory(
    traj: &Trajectory,
    conn: Option<&Connection>,
    cfg: &AuditConfig,
    screener: Option<&dyn AuditProvider>,
    investigator: Option<&dyn AuditProvider>,
) -> Result<AuditRunResult> {
    let now = crate::now_ms();
    let signals = analyze_deterministic(traj);
    let max_sig_weight = signals
        .iter()
        .filter(|s| s.category != Category::EnvironmentFailure && s.severity != Severity::Info)
        .map(|s| s.weight)
        .fold(0.0_f64, f64::max);

    let mut usage = json!({});
    let mut screening: Option<ScreeningResult> = None;
    let mut stage = "deterministic".to_owned();
    let mut requires_review = max_sig_weight >= cfg.threshold;
    let mut max_score = (max_sig_weight > 0.0).then_some(max_sig_weight);

    // Stage 1: Cheap LLM Screening
    if let Some(scr) = screener {
        let (res, u) = screen_trajectory(scr, traj, &signals, cfg.timeout_s)?;
        add_usage(&mut usage, &u);
        requires_review = res.should_escalate(cfg.threshold);
        max_score = Some(res.max_score());
        screening = Some(res);
        stage = "screened".into();
    }

    // Stage 2: Deep Investigation (only if escalated, OR if investigator provided without screener and signals triggered)
    if requires_review {
        if let Some(inv) = investigator {
            let outcome = investigate_trajectory(
                inv,
                traj,
                &signals,
                screening.as_ref(),
                conn,
                cfg.max_steps,
                cfg.timeout_s,
            )?;
            add_usage(&mut usage, &outcome.usage);
            return Ok(AuditRunResult {
                trace_id: traj.trace_id.clone(),
                session_id: traj.session_id.clone(),
                project: traj.project.clone(),
                provider: traj.provider.clone(),
                model: traj.model.clone(),
                run_start_ms: traj.start_ms,
                audited_ms: now,
                stage: "investigated".into(),
                status: outcome.status,
                requires_review: true,
                max_score,
                signals,
                screening,
                findings: outcome.findings,
                tool_trace: outcome.tool_trace,
                usage,
                screener: screener.map(|p| p.name().to_owned()),
                investigator: Some(inv.name().to_owned()),
            });
        }
    }

    // No Stage 2 run: produce findings from Stage 1 (if flagged without investigator) or Stage 0 signals.
    let findings = if let Some(ref scr) = screening {
        if requires_review {
            let top_cat = scr
                .categories
                .iter()
                .max_by(|a, b| a.1.total_cmp(b.1))
                .and_then(|(k, _)| Category::parse(k))
                .unwrap_or(Category::FalseCompletion);
            let score = scr.max_score();
            vec![Finding {
                id: None,
                trace_id: traj.trace_id.clone(),
                session_id: traj.session_id.clone(),
                project: traj.project.clone(),
                category: top_cat,
                severity: if score >= 0.8 {
                    Severity::High
                } else {
                    Severity::Medium
                },
                verdict: Verdict::Signal,
                confidence: Some(score),
                root_cause_ordinal: scr.suspicious_steps.first().copied(),
                evidence_ordinals: scr.suspicious_steps.clone(),
                summary: scr.reason.clone(),
                recommendation:
                    "Run Stage 2 investigation (--investigator) or inspect the suspicious steps."
                        .into(),
                stage: "screened".into(),
                feedback: None,
                feedback_note: None,
                created_ms: now,
                updated_ms: now,
            }]
        } else {
            vec![]
        }
    } else {
        findings_from_signals(traj, &signals, cfg.threshold)
    };

    let status = if findings.is_empty() {
        "clean".into()
    } else {
        "flagged".into()
    };

    Ok(AuditRunResult {
        trace_id: traj.trace_id.clone(),
        session_id: traj.session_id.clone(),
        project: traj.project.clone(),
        provider: traj.provider.clone(),
        model: traj.model.clone(),
        run_start_ms: traj.start_ms,
        audited_ms: now,
        stage,
        status,
        requires_review,
        max_score,
        signals,
        screening,
        findings,
        tool_trace: vec![],
        usage,
        screener: screener.map(|p| p.name().to_owned()),
        investigator: investigator.map(|p| p.name().to_owned()),
    })
}

/// Audits one trace from SQLite by `trace_id`.
pub fn audit_trace(
    conn: &Connection,
    trace_id: &str,
    cfg: &AuditConfig,
    screener: Option<&dyn AuditProvider>,
    investigator: Option<&dyn AuditProvider>,
) -> Result<AuditRunResult> {
    let traj = load_trajectory(conn, trace_id)?;
    audit_trajectory(&traj, Some(conn), cfg, screener, investigator)
}

/// Audits all settled T3 traces in a time window (optionally scoped to a project key).
pub fn audit_window(
    conn: &Connection,
    project: Option<&str>,
    from_ms: i64,
    to_ms: i64,
    cfg: &AuditConfig,
    screener: Option<&dyn AuditProvider>,
    investigator: Option<&dyn AuditProvider>,
) -> Result<Vec<AuditRunResult>> {
    let traces = list_candidate_traces(conn, project, from_ms, to_ms)?;
    let mut results = Vec::with_capacity(traces.len());
    for trace_id in traces {
        let traj = load_trajectory(conn, &trace_id)?;
        results.push(audit_trajectory(&traj, Some(conn), cfg, screener, investigator)?);
    }
    Ok(results)
}

/// Persists an `AuditRunResult` and its findings to SQLite (replaces prior un-feedbacked findings for the same trace).
pub fn save_result(conn: &mut Connection, res: &AuditRunResult) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT OR REPLACE INTO audit_runs
         (trace_id, session_id, project, provider, model, run_start_ms, audited_ms, stage, status,
          requires_review, max_score, screening_json, signals_json, usage_json, screener, investigator)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
        params![
            res.trace_id,
            res.session_id,
            res.project,
            res.provider,
            res.model,
            res.run_start_ms,
            res.audited_ms,
            res.stage,
            res.status,
            i64::from(res.requires_review),
            res.max_score,
            res.screening
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
            serde_json::to_string(&res.signals)?,
            serde_json::to_string(&res.usage)?,
            res.screener,
            res.investigator,
        ],
    )?;
    // Preserve human-reviewed findings when re-auditing the same trace.
    tx.execute(
        "DELETE FROM audit_findings WHERE trace_id=?1 AND feedback IS NULL",
        [&res.trace_id],
    )?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO audit_findings
             (trace_id, session_id, project, category, severity, verdict, confidence,
              root_cause_ordinal, evidence_ordinals, summary, recommendation, stage,
              feedback, feedback_note, created_ms, updated_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
        )?;
        for f in &res.findings {
            stmt.execute(params![
                f.trace_id,
                f.session_id,
                f.project,
                f.category.as_str(),
                f.severity.as_str(),
                f.verdict.as_str(),
                f.confidence,
                f.root_cause_ordinal,
                serde_json::to_string(&f.evidence_ordinals)?,
                f.summary,
                f.recommendation,
                f.stage,
                f.feedback,
                f.feedback_note,
                f.created_ms,
                f.updated_ms,
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

#[derive(Debug, Default, Clone)]
pub struct FindingsFilter {
    pub project: Option<String>,
    pub trace_id: Option<String>,
    pub severity: Option<Severity>,
    pub category: Option<Category>,
    pub feedback: Option<String>, // "pending" | "confirmed" | "false_positive" | "ignored"
    pub limit: usize,
}

pub fn list_findings(conn: &Connection, f: &FindingsFilter) -> Result<Vec<Finding>> {
    let mut sql = String::from(
        "SELECT id, trace_id, session_id, project, category, severity, verdict, confidence,
                root_cause_ordinal, evidence_ordinals, summary, recommendation, stage,
                feedback, feedback_note, created_ms, updated_ms
         FROM audit_findings WHERE 1=1",
    );
    let mut binds: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(p) = &f.project {
        sql.push_str(" AND project = ?");
        binds.push(rusqlite::types::Value::Text(p.clone()));
    }
    if let Some(t) = &f.trace_id {
        sql.push_str(" AND trace_id = ?");
        binds.push(rusqlite::types::Value::Text(t.clone()));
    }
    if let Some(s) = f.severity {
        sql.push_str(" AND severity = ?");
        binds.push(rusqlite::types::Value::Text(s.as_str().to_owned()));
    }
    if let Some(c) = f.category {
        sql.push_str(" AND category = ?");
        binds.push(rusqlite::types::Value::Text(c.as_str().to_owned()));
    }
    if let Some(fb) = &f.feedback {
        if fb == "pending" {
            sql.push_str(" AND feedback IS NULL");
        } else {
            sql.push_str(" AND feedback = ?");
            binds.push(rusqlite::types::Value::Text(fb.clone()));
        }
    }
    let limit = if f.limit == 0 { 200 } else { f.limit.min(2_000) };
    sql.push_str(&format!(
        " ORDER BY CASE severity WHEN 'high' THEN 0 WHEN 'medium' THEN 1 WHEN 'low' THEN 2 ELSE 3 END, created_ms DESC LIMIT {limit}"
    ));

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(binds), |r| {
            let cat: String = r.get(4)?;
            let sev: String = r.get(5)?;
            let verd: String = r.get(6)?;
            let ev_raw: String = r.get(9)?;
            let evidence_ordinals: Vec<i64> =
                serde_json::from_str(&ev_raw).unwrap_or_default();
            Ok(Finding {
                id: Some(r.get(0)?),
                trace_id: r.get(1)?,
                session_id: r.get(2)?,
                project: r.get(3)?,
                category: Category::parse(&cat).unwrap_or(Category::FalseCompletion),
                severity: Severity::parse(&sev).unwrap_or(Severity::Medium),
                verdict: Verdict::parse(&verd).unwrap_or(Verdict::Finding),
                confidence: r.get(7)?,
                root_cause_ordinal: r.get(8)?,
                evidence_ordinals,
                summary: r.get(10)?,
                recommendation: r.get(11)?,
                stage: r.get(12)?,
                feedback: r.get(13)?,
                feedback_note: r.get(14)?,
                created_ms: r.get(15)?,
                updated_ms: r.get(16)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn validate_feedback(value: Option<&str>) -> Result<Option<String>> {
    match value {
        None | Some("") | Some("clear") => Ok(None),
        Some(v @ ("confirmed" | "false_positive" | "ignored")) => Ok(Some(v.to_owned())),
        Some(other) => Err(anyhow!(
            "invalid feedback '{other}': expected confirmed, false_positive, ignored, or clear"
        )),
    }
}

pub fn set_feedback(
    conn: &Connection,
    finding_id: i64,
    feedback: Option<&str>,
    note: Option<&str>,
) -> Result<usize> {
    let clean = validate_feedback(feedback)?;
    let n = conn.execute(
        "UPDATE audit_findings SET feedback=?1, feedback_note=?2, updated_ms=?3 WHERE id=?4",
        params![clean, note, crate::now_ms(), finding_id],
    )?;
    if n == 0 {
        return Err(anyhow!("finding {finding_id} not found"));
    }
    Ok(n)
}

/// Rebuilds the `audit_fts` full-text index from all stored T3 spans with captured action content.
pub fn rebuild_fts(conn: &mut Connection) -> Result<usize> {
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM audit_fts", [])?;
    let mut inserted = 0usize;
    {
        let mut read = tx.prepare(
            "SELECT trace_id, name, attrs FROM spans
             WHERE service='t3' AND parent_span_id<>'' AND json_extract(attrs,'$.kind') IS NOT NULL",
        )?;
        let mut write = tx.prepare(
            "INSERT INTO audit_fts (trace_id, ordinal, kind, name, content) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        let mut rows = read.query([])?;
        while let Some(row) = rows.next()? {
            let trace_id: String = row.get(0)?;
            let name: String = row.get(1)?;
            let raw_attrs: String = row.get(2)?;
            let Ok(Value::Object(attrs)) = serde_json::from_str::<Value>(&raw_attrs) else {
                continue;
            };
            let Some(kind) = attrs.get("kind").and_then(Value::as_str) else {
                continue;
            };
            let content = crate::store::span_searchable_content(&attrs);
            if content.is_empty() {
                continue;
            }
            let ordinal = attrs.get("ordinal").and_then(Value::as_i64).unwrap_or(0);
            write.execute(params![trace_id, ordinal, kind, name, content])?;
            inserted += 1;
        }
    }
    tx.commit()?;
    Ok(inserted)
}

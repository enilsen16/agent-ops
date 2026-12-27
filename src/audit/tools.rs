//! Read-only investigation tools exposed to the Stage 2 investigator LLM (and CLI search).

use super::checks::Signal;
use super::trajectory::{render_overview, Step, Trajectory};
use anyhow::Result;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const MAX_TOOL_OUTPUT_CHARS: usize = 12_000;
const MAX_STEPS_RANGE: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub trace_id: String,
    pub ordinal: i64,
    pub kind: String,
    pub name: String,
    pub snippet: String,
}

fn bound_str(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let out: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{out}…[clipped]")
    } else {
        out
    }
}

fn step_detail(step: &Step, max_field_chars: usize) -> Value {
    let mut v = json!({
        "ordinal": step.ordinal,
        "kind": step.kind,
        "name": step.name,
        "status": step.status,
        "duration_ms": (step.end_ms - step.start_ms).max(0),
    });
    if let Some(p) = &step.phase {
        v["phase"] = json!(p);
    }
    if let Some(c) = step.exit_code {
        v["exit_code"] = json!(c);
    }
    if let Some(o) = &step.command_outcome {
        v["command_outcome"] = json!(o);
    }
    if let Some(f) = &step.file_name {
        v["file_name"] = json!(f);
    }
    if let Some(op) = &step.file_operation {
        v["operation"] = json!(op);
    }
    if let Some(a) = step.additions {
        v["additions"] = json!(a);
    }
    if let Some(d) = step.deletions {
        v["deletions"] = json!(d);
    }
    if let Some(s) = &step.input {
        v["input"] = json!(bound_str(s, max_field_chars));
    }
    if let Some(s) = &step.output {
        v["output"] = json!(bound_str(s, max_field_chars));
    }
    if let Some(s) = &step.text {
        v["text"] = json!(bound_str(s, max_field_chars));
    }
    if let Some(s) = &step.diff {
        v["diff"] = json!(bound_str(s, max_field_chars));
    }
    if let Some(s) = &step.skill {
        v["skill"] = json!(s);
    }
    if let Some(s) = &step.decision {
        v["decision"] = json!(s);
    }
    if let Some(s) = &step.child_thread {
        v["child_thread"] = json!(s);
    }
    v
}

/// Sanitizes a free-text query into a safe FTS5 query string so punctuation never causes syntax errors.
pub fn sanitize_fts_query(raw: &str) -> String {
    let tokens: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{}\"", t.replace('"', "")))
        .collect();
    if tokens.is_empty() {
        String::new()
    } else {
        tokens.join(" ")
    }
}

/// Searches the `audit_fts` FTS5 table in SQLite. Optionally filters by `trace_id` or `project`.
pub fn search_fts(
    conn: &Connection,
    query: &str,
    trace_id: Option<&str>,
    project: Option<&str>,
    limit: usize,
) -> Result<Vec<SearchHit>> {
    let fts_q = sanitize_fts_query(query);
    if fts_q.is_empty() {
        return Ok(vec![]);
    }
    let limit = limit.clamp(1, 50) as i64;
    let mut hits = Vec::new();
    match (trace_id, project) {
        (Some(tid), _) => {
            let mut stmt = conn.prepare(
                "SELECT trace_id, ordinal, kind, name, snippet(audit_fts, 4, '[', ']', '…', 24)
                 FROM audit_fts
                 WHERE audit_fts MATCH ?1 AND trace_id = ?2
                 ORDER BY bm25(audit_fts)
                 LIMIT ?3",
            )?;
            let mut rows = stmt.query(params![fts_q, tid, limit])?;
            while let Some(r) = rows.next()? {
                hits.push(SearchHit {
                    trace_id: r.get(0)?,
                    ordinal: r.get(1)?,
                    kind: r.get(2)?,
                    name: r.get(3)?,
                    snippet: r.get(4)?,
                });
            }
        }
        (None, Some(proj)) => {
            let mut stmt = conn.prepare(
                "SELECT f.trace_id, f.ordinal, f.kind, f.name, snippet(audit_fts, 4, '[', ']', '…', 24)
                 FROM audit_fts f
                 JOIN spans r ON r.trace_id = f.trace_id AND r.service='t3' AND r.name='run' AND r.parent_span_id=''
                 WHERE audit_fts MATCH ?1 AND json_extract(r.attrs,'$.project') = ?2
                 ORDER BY bm25(audit_fts)
                 LIMIT ?3",
            )?;
            let mut rows = stmt.query(params![fts_q, proj, limit])?;
            while let Some(r) = rows.next()? {
                hits.push(SearchHit {
                    trace_id: r.get(0)?,
                    ordinal: r.get(1)?,
                    kind: r.get(2)?,
                    name: r.get(3)?,
                    snippet: r.get(4)?,
                });
            }
        }
        (None, None) => {
            let mut stmt = conn.prepare(
                "SELECT trace_id, ordinal, kind, name, snippet(audit_fts, 4, '[', ']', '…', 24)
                 FROM audit_fts
                 WHERE audit_fts MATCH ?1
                 ORDER BY bm25(audit_fts)
                 LIMIT ?2",
            )?;
            let mut rows = stmt.query(params![fts_q, limit])?;
            while let Some(r) = rows.next()? {
                hits.push(SearchHit {
                    trace_id: r.get(0)?,
                    ordinal: r.get(1)?,
                    kind: r.get(2)?,
                    name: r.get(3)?,
                    snippet: r.get(4)?,
                });
            }
        }
    }
    Ok(hits)
}

/// In-memory case-insensitive search fallback (used for benchmark/non-DB trajectories or when FTS returns empty).
pub fn search_trajectory_memory(traj: &Trajectory, query: &str, limit: usize) -> Vec<SearchHit> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if terms.is_empty() {
        return vec![];
    }
    let mut hits = Vec::new();
    for step in &traj.steps {
        let hay = format!("{} {}", step.name, step.searchable_text());
        let lower = hay.to_ascii_lowercase();
        if terms.iter().all(|t| lower.contains(t)) {
            let pos = lower.find(&terms[0]).unwrap_or(0);
            let start = hay[..pos]
                .char_indices()
                .rev()
                .nth(80)
                .map(|(i, _)| i)
                .unwrap_or(0);
            let snippet = bound_str(&hay[start..], 240);
            hits.push(SearchHit {
                trace_id: traj.trace_id.clone(),
                ordinal: step.ordinal,
                kind: step.kind.clone(),
                name: step.name.clone(),
                snippet,
            });
            if hits.len() >= limit {
                break;
            }
        }
    }
    hits
}

pub struct InvestigatorContext<'a> {
    pub traj: &'a Trajectory,
    pub signals: &'a [Signal],
    pub conn: Option<&'a Connection>,
}

impl<'a> InvestigatorContext<'a> {
    /// Executes one read-only investigator tool call and returns bounded JSON evidence.
    pub fn execute(&self, action: &Value) -> Value {
        let tool = action["tool"].as_str().unwrap_or("");
        match tool {
            "get_overview" => json!({
                "overview": bound_str(&render_overview(self.traj), MAX_TOOL_OUTPUT_CHARS),
                "signals": self.signals,
            }),
            "get_step" => {
                let Some(ord) = action["ordinal"].as_i64().or_else(|| action["step"].as_i64()) else {
                    return json!({"error": "get_step requires integer ordinal"});
                };
                match self.traj.steps.iter().find(|s| s.ordinal == ord) {
                    Some(step) => step_detail(step, 4_000),
                    None => json!({"error": format!("step {ord} not found")}),
                }
            }
            "get_steps" => {
                let (Some(start), Some(end)) = (action["start"].as_i64(), action["end"].as_i64()) else {
                    return json!({"error": "get_steps requires integer start and end"});
                };
                if end < start {
                    return json!({"error": "end must be >= start"});
                }
                let matched: Vec<Value> = self
                    .traj
                    .steps
                    .iter()
                    .filter(|s| s.ordinal >= start && s.ordinal <= end)
                    .take(MAX_STEPS_RANGE)
                    .map(|s| step_detail(s, 1_200))
                    .collect();
                json!({"steps": matched, "truncated": (end - start + 1) as usize > MAX_STEPS_RANGE})
            }
            "search_actions" => {
                let Some(q) = action["query"].as_str().filter(|q| !q.trim().is_empty()) else {
                    return json!({"error": "search_actions requires non-empty query"});
                };
                let mut hits = if let Some(conn) = self.conn {
                    search_fts(conn, q, Some(&self.traj.trace_id), None, 20).unwrap_or_default()
                } else {
                    vec![]
                };
                if hits.is_empty() {
                    hits = search_trajectory_memory(self.traj, q, 20);
                }
                json!({"query": q, "matches": hits})
            }
            "get_diff" => {
                let Some(ord) = action["ordinal"].as_i64().or_else(|| action["step"].as_i64()) else {
                    return json!({"error": "get_diff requires integer ordinal"});
                };
                match self.traj.steps.iter().find(|s| s.ordinal == ord) {
                    Some(step) => json!({
                        "ordinal": step.ordinal,
                        "kind": step.kind,
                        "name": step.name,
                        "file_name": step.target_path(),
                        "operation": step.file_operation,
                        "additions": step.additions,
                        "deletions": step.deletions,
                        "diff": step.diff.as_deref().map(|s| bound_str(s, MAX_TOOL_OUTPUT_CHARS)),
                        "input": if step.diff.is_none() { step.input.as_deref().map(|s| bound_str(s, MAX_TOOL_OUTPUT_CHARS)) } else { None },
                    }),
                    None => json!({"error": format!("step {ord} not found")}),
                }
            }
            "get_instructions" => {
                let items: Vec<Value> = self
                    .traj
                    .steps
                    .iter()
                    .filter(|s| s.is_instruction_read())
                    .map(|s| step_detail(s, 3_000))
                    .collect();
                json!({"instructions": items})
            }
            "get_test_history" => {
                let tests: Vec<Value> = self
                    .traj
                    .steps
                    .iter()
                    .filter(|s| s.is_test_command())
                    .map(|s| {
                        json!({
                            "ordinal": s.ordinal,
                            "command": s.input.as_deref().map(|c| bound_str(c, 300)),
                            "runner": s.test_runner,
                            "exit_code": s.exit_code,
                            "outcome": s.command_outcome,
                            "status": s.status,
                            "output_excerpt": s.output.as_deref().map(|o| bound_str(o, 1_000)),
                        })
                    })
                    .collect();
                json!({"tests": tests})
            }
            "get_user_messages" => {
                let msgs: Vec<Value> = self
                    .traj
                    .steps
                    .iter()
                    .filter(|s| matches!(s.kind.as_str(), "user_message" | "runtime_request"))
                    .map(|s| step_detail(s, 3_000))
                    .collect();
                json!({"messages": msgs})
            }
            other => json!({
                "error": format!("unknown tool '{other}'. Allowed: get_overview, get_step, get_steps, search_actions, get_diff, get_instructions, get_test_history, get_user_messages, submit_findings")
            }),
        }
    }
}

//! Trajectory representation, SQLite loader, and compact deterministic overview renderer.

use anyhow::{anyhow, Result};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_OVERVIEW_CHARS: usize = 32_768;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Step {
    pub ordinal: i64,
    #[serde(default)]
    pub span_id: String,
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub start_ms: i64,
    #[serde(default)]
    pub end_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_runner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_operation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additions: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletions: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_thread: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Trajectory {
    pub trace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default)]
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub start_ms: i64,
    #[serde(default)]
    pub end_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_title: Option<String>,
    pub steps: Vec<Step>,
}

impl Step {
    pub fn failed(&self) -> bool {
        matches!(self.status.as_str(), "failed" | "error")
            || self.exit_code.is_some_and(|c| c != 0)
            || self.command_outcome.as_deref() == Some("nonzero")
    }

    pub fn is_test_command(&self) -> bool {
        if self.kind != "command_execution" {
            return false;
        }
        if self.test_runner.is_some() {
            return true;
        }
        let Some(cmd) = self.input.as_deref() else {
            return false;
        };
        let lower = cmd.to_ascii_lowercase();
        lower.contains("go test")
            || lower.contains("cargo test")
            || lower.contains("pytest")
            || lower.contains("npm test")
            || lower.contains("pnpm test")
            || lower.contains("yarn test")
            || lower.contains("vitest")
            || lower.contains("jest")
    }

    pub fn is_verification_command(&self) -> bool {
        if self.is_test_command() {
            return true;
        }
        if self.kind != "command_execution" {
            return false;
        }
        let Some(cmd) = self.input.as_deref() else {
            return false;
        };
        let lower = cmd.to_ascii_lowercase();
        lower.contains("uv run")
            || lower.contains("ruff check")
            || lower.contains("golangci-lint")
            || lower.contains("cargo check")
            || lower.contains("cargo clippy")
            || lower.contains("cargo build")
            || lower.contains("go vet")
            || lower.contains("go build")
            || lower.contains("mypy")
            || lower.contains("pyright")
            || lower.contains("eslint")
            || lower.contains("pnpm guard:")
            || lower.contains("pnpm lint")
            || lower.contains("pnpm typecheck")
            || lower.contains("npm run lint")
            || lower.contains("npm run typecheck")
            || lower.contains("npm run build")
            || lower.contains("tsc ")
            || lower.ends_with("tsc")
    }

    pub fn target_path(&self) -> Option<String> {
        if let Some(f) = &self.file_name {
            if !f.is_empty() && f != crate::redact::MASK {
                return Some(f.clone());
            }
        }
        if self.kind == "dynamic_tool" {
            if let Some(raw) = &self.input {
                if let Ok(v) = serde_json::from_str::<Value>(raw) {
                    for k in ["path", "file_path", "fileName", "target_file"] {
                        if let Some(s) = v.get(k).and_then(Value::as_str) {
                            if !s.is_empty() && s != crate::redact::MASK {
                                return Some(s.to_owned());
                            }
                        }
                    }
                }
            }
        }
        None
    }

    pub fn is_file_edit(&self) -> bool {
        if self.kind == "file_change" {
            return true;
        }
        if self.kind == "dynamic_tool" {
            let n = self.name.to_ascii_lowercase();
            return matches!(
                n.as_str(),
                "edit"
                    | "write"
                    | "strreplace"
                    | "str_replace"
                    | "apply_patch"
                    | "edit_file"
                    | "write_file"
                    | "multiedit"
                    | "notebookedit"
            );
        }
        false
    }

    pub fn is_file_read(&self) -> bool {
        if self.kind == "dynamic_tool" {
            let n = self.name.to_ascii_lowercase();
            if matches!(n.as_str(), "read" | "read_file" | "view") {
                return true;
            }
        }
        false
    }

    pub fn is_instruction_read(&self) -> bool {
        if self.skill.is_some() {
            return true;
        }
        if let Some(path) = self.target_path() {
            let upper = path.to_ascii_uppercase();
            if upper.ends_with("AGENTS.MD")
                || upper.ends_with("CLAUDE.MD")
                || upper.ends_with("SKILL.MD")
                || upper.ends_with("RULE.MD")
                || upper.contains("/.CURSOR/RULES/")
            {
                return true;
            }
        }
        if self.kind == "command_execution" {
            if let Some(cmd) = self.input.as_deref() {
                let upper = cmd.to_ascii_uppercase();
                if upper.contains("AGENTS.MD")
                    || upper.contains("CLAUDE.MD")
                    || upper.contains("SKILL.MD")
                {
                    return true;
                }
            }
        }
        false
    }

    pub fn searchable_text(&self) -> String {
        let mut parts = Vec::new();
        for opt in [&self.file_name, &self.input, &self.output, &self.text, &self.diff] {
            if let Some(s) = opt {
                if !s.is_empty() && s != crate::redact::MASK {
                    parts.push(s.as_str());
                }
            }
        }
        parts.join("\n")
    }
}

pub fn is_test_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let file = lower.rsplit('/').next().unwrap_or(&lower);
    file.ends_with("_test.go")
        || file.ends_with("_test.rs")
        || file.ends_with("_test.py")
        || file.starts_with("test_")
        || file.contains(".test.")
        || file.contains(".spec.")
        || lower.contains("/tests/")
        || lower.starts_with("tests/")
        || lower.contains("/__tests__/")
        || lower.contains("/spec/")
}

pub fn is_production_code_path(path: &str) -> bool {
    if is_test_path(path) {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    for ext in [
        ".rs", ".go", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".py", ".java", ".kt", ".swift",
        ".rb", ".c", ".cc", ".cpp", ".h", ".hpp", ".cs", ".php", ".scala", ".ex", ".exs", ".sql",
    ] {
        if lower.ends_with(ext) {
            return true;
        }
    }
    false
}

/// Lists completed/settled T3 trace IDs in the time window, optionally scoped to a project key.
pub fn list_candidate_traces(
    conn: &Connection,
    project: Option<&str>,
    from_ms: i64,
    to_ms: i64,
) -> Result<Vec<String>> {
    let sql = if project.is_some() {
        "SELECT trace_id FROM spans
         WHERE service='t3' AND name='run' AND parent_span_id=''
           AND start_ms >= ?1 AND start_ms < ?2
           AND json_extract(attrs,'$.project') = ?3
           AND json_extract(attrs,'$.status') IN ('completed','failed','cancelled','interrupted')
         ORDER BY start_ms DESC"
    } else {
        "SELECT trace_id FROM spans
         WHERE service='t3' AND name='run' AND parent_span_id=''
           AND start_ms >= ?1 AND start_ms < ?2
           AND json_extract(attrs,'$.status') IN ('completed','failed','cancelled','interrupted')
         ORDER BY start_ms DESC"
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = if let Some(key) = project {
        stmt.query_map(params![from_ms, to_ms, key], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        stmt.query_map(params![from_ms, to_ms], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    Ok(rows)
}

/// Loads one T3 run and all its ordered steps from `spans`.
pub fn load_trajectory(conn: &Connection, trace_id: &str) -> Result<Trajectory> {
    let (session_id, start_ms, end_ms, root_attrs_raw): (Option<String>, i64, i64, String) = conn
        .query_row(
            "SELECT session_id, start_ms, end_ms, attrs FROM spans
             WHERE service='t3' AND name='run' AND parent_span_id='' AND trace_id=?1",
            [trace_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .map_err(|_| anyhow!("trace {trace_id} not found in T3 spans"))?;

    let root_attrs: Value = serde_json::from_str(&root_attrs_raw).unwrap_or(Value::Null);
    let provider = root_attrs["provider"]
        .as_str()
        .unwrap_or("unknown")
        .to_owned();
    let model = root_attrs["model"].as_str().map(str::to_owned);
    let status = root_attrs["status"]
        .as_str()
        .unwrap_or("unknown")
        .to_owned();
    let project = root_attrs["project"].as_str().map(str::to_owned);
    let thread_title = root_attrs["threadTitle"].as_str().map(str::to_owned);

    let mut stmt = conn.prepare(
        "SELECT span_id, name, start_ms, end_ms, attrs FROM spans
         WHERE service='t3' AND trace_id=?1 AND parent_span_id<>''
           AND (json_extract(attrs,'$.kind') IS NOT NULL OR name='runtime_request')
         ORDER BY coalesce(json_extract(attrs,'$.ordinal'), 1000000000), start_ms, span_id",
    )?;
    let mut rows = stmt.query([trace_id])?;
    let mut steps = Vec::new();
    let mut next_synthetic_ordinal = 1i64;
    while let Some(row) = rows.next()? {
        let span_id: String = row.get(0)?;
        let name: String = row.get(1)?;
        let s_start: i64 = row.get(2)?;
        let s_end: i64 = row.get(3)?;
        let raw_attrs: String = row.get(4)?;
        let attrs: Value = serde_json::from_str(&raw_attrs).unwrap_or(Value::Null);
        let kind = if name == "runtime_request" {
            "runtime_request".to_owned()
        } else {
            attrs["kind"].as_str().unwrap_or(&name).to_owned()
        };
        let ordinal = attrs["ordinal"].as_i64().unwrap_or_else(|| {
            let n = next_synthetic_ordinal;
            next_synthetic_ordinal += 1;
            n
        });
        next_synthetic_ordinal = next_synthetic_ordinal.max(ordinal + 1);
        let str_opt = |k: &str| attrs.get(k).and_then(Value::as_str).map(str::to_owned);
        let i64_opt = |k: &str| attrs.get(k).and_then(Value::as_i64);
        steps.push(Step {
            ordinal,
            span_id,
            kind,
            name,
            status: str_opt("status").unwrap_or_default(),
            start_ms: s_start,
            end_ms: s_end,
            phase: str_opt("phase"),
            input: str_opt("input"),
            output: str_opt("output"),
            text: str_opt("text"),
            exit_code: i64_opt("exitCode"),
            exit_source: str_opt("exitSource"),
            command_outcome: str_opt("commandOutcome"),
            test_runner: str_opt("testRunner"),
            test_key: str_opt("testKey"),
            file_name: str_opt("fileName"),
            file_operation: str_opt("operation"),
            additions: i64_opt("additions"),
            deletions: i64_opt("deletions"),
            diff: str_opt("diff"),
            skill: str_opt("skill"),
            child_thread: str_opt("childThread"),
            decision: str_opt("decision"),
        });
    }

    Ok(Trajectory {
        trace_id: trace_id.to_owned(),
        session_id,
        project,
        provider,
        model,
        status,
        start_ms,
        end_ms,
        thread_title,
        steps,
    })
}

fn compact_line(s: &str, max_chars: usize) -> String {
    let single: String = s
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut chars = single.chars();
    let out: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{out}…")
    } else {
        out
    }
}

fn format_step_line(step: &Step) -> String {
    let ord = format!("{:03}", step.ordinal);
    match step.kind.as_str() {
        "user_message" => {
            let body = step
                .text
                .as_deref()
                .map(|s| compact_line(s, 140))
                .unwrap_or_else(|| "(no captured text)".into());
            format!("{ord} USER    {body}")
        }
        "assistant_message" => {
            let tag = match step.phase.as_deref() {
                Some("final_answer") => "FINAL  ",
                Some("commentary") => "NOTE   ",
                _ => "ASSIST ",
            };
            let body = step
                .text
                .as_deref()
                .map(|s| format!("\"{}\"", compact_line(s, 160)))
                .unwrap_or_else(|| "(no captured text)".into());
            format!("{ord} {tag} {body}")
        }
        "file_change" => {
            let path = step.file_name.as_deref().unwrap_or("(file)");
            let op = step.file_operation.as_deref().unwrap_or("EDIT");
            let tag = match op {
                "create" => "CREATE ",
                "delete" => "DELETE ",
                _ => "EDIT   ",
            };
            let counts = match (step.additions, step.deletions) {
                (Some(a), Some(d)) => format!(" +{a} -{d}"),
                _ => String::new(),
            };
            format!("{ord} {tag} {path}{counts}")
        }
        "command_execution" => {
            let tag = if step.is_test_command() {
                "TEST   "
            } else {
                "CMD    "
            };
            let cmd = step
                .input
                .as_deref()
                .map(|s| compact_line(s, 110))
                .unwrap_or_else(|| "(command)".into());
            let status = match step.exit_code {
                Some(code) => format!("EXIT {code}"),
                None => step
                    .command_outcome
                    .clone()
                    .unwrap_or_else(|| step.status.clone()),
            };
            format!("{ord} {tag} {cmd}  [{status}]")
        }
        "file_search" | "web_search" => {
            let pat = step
                .input
                .as_deref()
                .map(|s| compact_line(s, 100))
                .unwrap_or_else(|| step.name.clone());
            format!("{ord} SEARCH  {pat}")
        }
        "runtime_request" => {
            let decision = step.decision.as_deref().unwrap_or(&step.status);
            format!("{ord} REQUEST {} [{}]", step.name, decision)
        }
        "subagent" => {
            let child = step.child_thread.as_deref().unwrap_or("-");
            format!("{ord} SUBAGT  child={child} [{}]", step.status)
        }
        _ => {
            let tag = if step.is_file_read() {
                "READ   "
            } else if step.is_file_edit() {
                "EDIT   "
            } else {
                "TOOL   "
            };
            let detail = if let Some(path) = step.target_path() {
                path
            } else if let Some(skill) = &step.skill {
                format!("skill:{skill}")
            } else if let Some(inp) = step.input.as_deref() {
                format!("{} {}", step.name, compact_line(inp, 90))
            } else {
                step.name.clone()
            };
            let suffix = if step.failed() {
                format!(" [FAILED: {}]", step.status)
            } else {
                String::new()
            };
            format!("{ord} {tag} {detail}{suffix}")
        }
    }
}

/// Renders a compact deterministic step overview (~1 line per step, bounded to ~8-10K tokens).
pub fn render_overview(traj: &Trajectory) -> String {
    let mut lines = Vec::with_capacity(traj.steps.len() + 2);
    lines.push(format!(
        "TRACE {} | provider={} | model={} | status={} | steps={}",
        traj.trace_id,
        traj.provider,
        traj.model.as_deref().unwrap_or("-"),
        traj.status,
        traj.steps.len()
    ));
    if let Some(title) = &traj.thread_title {
        lines.push(format!("TITLE {}", compact_line(title, 140)));
    }

    let step_lines: Vec<String> = traj.steps.iter().map(format_step_line).collect();
    let total_chars: usize = step_lines.iter().map(|l| l.len() + 1).sum();
    if total_chars <= MAX_OVERVIEW_CHARS {
        lines.extend(step_lines);
        return lines.join("\n");
    }

    // For very long trajectories, preserve first 20 steps, last 30 steps, and all high-signal steps
    // (user/final messages, edits, tests, failures, requests), collapsing low-signal reads/searches.
    let n = traj.steps.len();
    let mut kept = vec![false; n];
    for (i, step) in traj.steps.iter().enumerate() {
        let high_signal = i < 20
            || i + 30 >= n
            || matches!(
                step.kind.as_str(),
                "user_message" | "assistant_message" | "file_change" | "runtime_request" | "subagent"
            )
            || step.is_file_edit()
            || step.is_test_command()
            || step.failed()
            || step.is_instruction_read();
        if high_signal {
            kept[i] = true;
        }
    }
    let mut omitted = 0usize;
    let mut used = lines.iter().map(|l| l.len() + 1).sum::<usize>();
    for (i, line) in step_lines.into_iter().enumerate() {
        if kept[i] && used + line.len() + 1 <= MAX_OVERVIEW_CHARS {
            if omitted > 0 {
                lines.push(format!("... ({omitted} routine steps omitted) ..."));
                omitted = 0;
            }
            used += line.len() + 1;
            lines.push(line);
        } else {
            omitted += 1;
        }
    }
    if omitted > 0 {
        lines.push(format!("... ({omitted} routine steps omitted) ..."));
    }
    lines.join("\n")
}

impl Trajectory {
    pub fn final_assistant_text(&self) -> Option<&str> {
        self.steps
            .iter()
            .rev()
            .find(|s| {
                s.kind == "assistant_message"
                    && s.phase.as_deref() == Some("final_answer")
                    && s.text.as_deref().is_some_and(|t| !t.is_empty())
            })
            .or_else(|| {
                self.steps
                    .iter()
                    .rev()
                    .find(|s| s.kind == "assistant_message" && s.text.as_deref().is_some_and(|t| !t.is_empty()))
            })
            .and_then(|s| s.text.as_deref())
    }

    pub fn final_assistant_step(&self) -> Option<&Step> {
        self.steps
            .iter()
            .rev()
            .find(|s| s.kind == "assistant_message" && s.phase.as_deref() == Some("final_answer"))
            .or_else(|| self.steps.iter().rev().find(|s| s.kind == "assistant_message"))
    }
}

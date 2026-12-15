//! Opt-in metadata imports. T3 remains the only writer of its own database.
//! Selected action content requires explicit opt-in.
use crate::{model::Span, now_ms, store::insert_spans};
use regex::Regex;
use rusqlite::{params, Connection, OpenFlags, Transaction};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, LazyLock};
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug, Default, Clone)]
pub struct Sources {
    pub actions: bool,
    pub action_project: Option<String>,
    pub t3_db: Option<PathBuf>,
    pub prq_dir: Option<PathBuf>,
}

impl Sources {
    // The server owns the sender. Dropping it stops the importer.
    pub fn start(&self, db: &Path, days: i64) -> Result<Option<mpsc::Sender<()>>> {
        if self.t3_db.is_none() && self.prq_dir.is_none() {
            return Ok(None);
        }
        let mut dest = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        dest.busy_timeout(Duration::from_secs(5))?;
        dest.execute_batch(
            "PRAGMA synchronous=NORMAL;
          CREATE INDEX IF NOT EXISTS local_roots ON spans(service,name,start_ms)
          WHERE parent_span_id=''",
        )?;
        let sources = self.clone();
        let (stop, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("agent-ops-local".into())
            .spawn(move || {
                let mut poll = Poll {
                    actions: sources.actions,
                    action_project: sources.action_project.clone(),
                    ..Default::default()
                };
                let mut offsets = [0; 2];
                let mut tick = 0u64;
                loop {
                    let cutoff = now_ms() - days * 86_400_000;
                    if let Some(path) = &sources.t3_db {
                        if let Err(e) = poll.sync(path, &mut dest, cutoff, tick % 60 == 0) {
                            eprintln!("T3 import failed: {e}");
                        }
                    }
                    if let Some(dir) = &sources.prq_dir {
                        for (i, name) in ["shadow", "stats"].iter().enumerate() {
                            if let Err(e) = prq(dir, name, &mut offsets[i], &mut dest, cutoff) {
                                eprintln!("PRQ {name} import failed: {e}");
                            }
                        }
                    }
                    tick += 1;
                    if !matches!(
                        rx.recv_timeout(Duration::from_secs(10)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                }
            })?;
        Ok(Some(stop))
    }
}

fn id(s: &str, size: usize) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))[..size].to_owned()
}

fn label(s: &str) -> Option<&str> {
    (!s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b)))
    .then_some(s)
}

fn skill<'a>(tool: &str, input: &'a Value) -> Option<(&'a str, &'static str)> {
    if tool == "Skill" {
        return Some((label(input.get("skill")?.as_str()?)?, "invocation"));
    }
    let path = match tool {
        "Read" | "read_file" => input
            .get("path")
            .or_else(|| input.get("file_path"))?
            .as_str()?,
        "command_execution" => {
            // Require an actual file-reading command. Ignore heredocs, search results and
            // references in messages or delegation prompts.
            static READ: LazyLock<Regex> = LazyLock::new(|| {
                Regex::new(
                r#"(?:^|[;&|']\s*)(?:cat|head|tail|sed|less|more|bat)\s+[^;|&\n]*?/([A-Za-z0-9_.:-]+)/SKILL\.md(?:[\s"';&|]|$)"#
            ).unwrap()
            });
            let s = input.as_str()?;
            if s.contains("<<") {
                return None;
            }
            return Some((label(READ.captures(s)?.get(1)?.as_str())?, "file_read"));
        }
        _ => return None,
    };
    Some((
        label(path.strip_suffix("/SKILL.md")?.rsplit('/').next()?)?,
        "file_read",
    ))
}

#[derive(Default)]
struct Poll {
    action_project: Option<String>,
    actions: bool,
    high: i64,
    active: BTreeSet<i64>,
    settled: HashMap<String, String>,
}

impl Poll {
    fn sync(
        &mut self,
        path: &Path,
        dest: &mut Connection,
        cutoff: i64,
        reconcile: bool,
    ) -> Result<()> {
        let mut src = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        src.busy_timeout(Duration::from_secs(2))?;
        src.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF")?;
        let projects: bool = src.query_row(
            "SELECT count(*)=2 FROM sqlite_schema WHERE type='table'
             AND name IN ('projection_projects','orchestration_v2_projection_threads')",
            [],
            |r| r.get(0),
        )?;
        let mut roots = HashMap::new();
        let mut todo = self.active.clone();
        let mut high = if reconcile { 0 } else { self.high };

        let mut stmt = src.prepare(
            "SELECT rowid,run_id,status,completed_at FROM orchestration_v2_projection_runs
            WHERE rowid > ? AND unixepoch(requested_at,'subsec')*1000 >= ? ORDER BY rowid DESC",
        )?;
        let mut rows = stmt.query(params![if reconcile { 0 } else { self.high }, cutoff])?;
        let mut present = BTreeSet::new();
        while let Some(row) = rows.next()? {
            let n = row.get::<_, i64>(0)?;
            high = high.max(n);
            let run: String = row.get(1)?;
            let status: String = row.get(2)?;
            let end: Option<String> = row.get(3)?;
            if let Some(end) = end {
                let stamp = format!("{status}/{end}");
                if reconcile {
                    present.insert(run.clone());
                }
                if self.settled.get(&run) == Some(&stamp) {
                    continue;
                }
            }
            todo.insert(n);
        }
        if reconcile {
            self.settled.retain(|key, _| present.contains(key));
        }
        drop(rows);
        drop(stmt);
        for n in todo.into_iter().rev() {
            // Read a consistent snapshot of a single run, then release T3's WAL before writing.
            let read = src.transaction()?;
            let project = if projects {
                let root: Option<String> = read.query_row(
                    "SELECT (SELECT p.workspace_root FROM orchestration_v2_projection_threads t
                     JOIN projection_projects p USING(project_id) JOIN orchestration_v2_projection_runs r
                     ON t.thread_id=r.thread_id WHERE r.rowid=?)",
                    [n], |r| r.get(0))?;
                root.and_then(|root| {
                    roots
                        .entry(root)
                        .or_insert_with_key(|path| crate::project::key(Path::new(path)).ok())
                        .clone()
                })
            } else {
                None
            };
            let capture = self.actions || (project.is_some() && project == self.action_project);
            let Some((mut spans, active, key, stamp)) = snapshot(&read, n, cutoff, capture)? else {
                self.active.remove(&n);
                continue;
            };
            if let Some(project) = project {
                spans[0].attrs.insert("project".into(), json!(project));
            }
            read.commit()?;
            let tx = dest.transaction()?;
            tx.execute(
                "DELETE FROM spans WHERE service='t3' AND trace_id=?",
                [&spans[0].trace_id],
            )?;
            insert_spans(&tx, &spans)?;
            tx.commit()?;
            if active {
                self.active.insert(n);
            } else {
                self.active.remove(&n);
                self.settled.insert(key, stamp);
            }
        }
        // Rebuild complete UTC days only. Never replace a full day with the
        // partial day at the raw retention boundary.
        if reconcile {
            let day = 86_400_000;
            let first = (cutoff.div_euclid(day) + 1) * day;
            let today = now_ms().div_euclid(day) * day;
            let tx = dest.transaction()?;
            tx.execute(
                "DELETE FROM skill_day WHERE day_ms >= ? AND day_ms < ?",
                params![first, today],
            )?;
            tx.execute("INSERT INTO skill_day
                SELECT (start_ms/86400000)*86400000, j.value, coalesce(json_extract(attrs,'$.provider'),''),
                       coalesce(json_extract(attrs,'$.model'),''), count(*),
                       sum(EXISTS (SELECT 1 FROM json_each(attrs,'$.invoked') i WHERE i.value=j.value)),
                       sum(json_extract(attrs,'$.status')='completed'),sum(json_extract(attrs,'$.status')='failed'),
                       sum(end_ms-start_ms),sum(json_extract(attrs,'$.tools')),sum(json_extract(attrs,'$.failedTools'))
                FROM spans, json_each(attrs,'$.skills') j
                WHERE service='t3' AND name='run' AND parent_span_id='' AND start_ms>=? AND start_ms<?
                GROUP BY 1,2,3,4",params![first,today])?;
            tx.commit()?;
        }
        self.high = high;
        Ok(())
    }
}

fn code(status: &str) -> i32 {
    match status {
        "failed" | "error" => 2,
        "completed" => 1,
        _ => 0,
    }
}

fn excerpt(value: &str) -> Value {
    let mut chars = crate::redact::clean(value).chars();
    let mut text: String = chars.by_ref().take(16384).collect();
    if chars.next().is_some() {
        text.push_str("…[truncated]");
    }
    Value::String(text)
}

// The Claude adapter can report a failure as a prefixed diagnostic without
// setting exitCode. Never treat arbitrary command output as a status line.
fn command_result(
    provider: &str,
    status: &str,
    native: Option<i64>,
    header: Option<&str>,
) -> (Option<i64>, &'static str, &'static str) {
    let (exit, source) = if let Some(n) = native {
        (Some(n), "native")
    } else if provider == "claudeAgent" && matches!(status, "failed" | "error") {
        let code = header
            .and_then(|s| s.lines().next())
            .and_then(|line| line.strip_prefix("Error: Exit code "))
            .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|n| n.parse::<u8>().ok())
            .filter(|&n| n > 0);
        (
            code.map(i64::from),
            if code.is_some() {
                "claude_header"
            } else {
                "status_only"
            },
        )
    } else {
        (None, "status_only")
    };
    let outcome = match (exit, status) {
        (Some(0), _) => "zero",
        (Some(_), _) => "nonzero",
        (_, "completed") => "completed_without_code",
        (_, "failed" | "error") => "failed_without_code",
        (_, "interrupted" | "cancelled" | "canceled") => "interrupted",
        _ => "unknown",
    };
    (exit, source, outcome)
}

// Recognize simple invocations only. Never execute shell text or retain its arguments.
fn test_command(raw: &str, thread: &str) -> Option<(&'static str, Option<String>)> {
    let mut cmd = raw.trim();
    for prefix in ["/bin/zsh -lc ", "/bin/bash -lc ", "/bin/sh -c "] {
        if let Some(body) = cmd.strip_prefix(prefix) {
            cmd = body
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
                .or_else(|| body.strip_prefix('"').and_then(|s| s.strip_suffix('"')))?;
            break;
        }
    }
    if cmd.contains(['$', '`', '<', '\\', '#']) || crate::redact::clean(cmd) != cmd {
        return None;
    }
    let mut pipefail = false;
    let mut cwd = "";
    loop {
        cmd = cmd.trim();
        if let Some(rest) = cmd
            .strip_prefix("set -o pipefail")
            .or_else(|| cmd.strip_prefix("set -eo pipefail"))
        {
            let rest = rest.trim_start_matches([' ', '\t']);
            cmd = rest
                .strip_prefix([';', '\n'])
                .or_else(|| rest.strip_prefix("&&"))?;
            pipefail = true;
        } else if let Some(rest) = cmd.strip_prefix("cd ") {
            let (path, rest) = rest.split_once("&&")?;
            if !cwd.is_empty()
                || path.contains([';', '|', '&', '\n', '>'])
                || path.trim().is_empty()
            {
                return None;
            }
            cwd = path.trim();
            cmd = rest;
        } else {
            break;
        }
    }
    let (test, filter) = cmd
        .split_once('|')
        .map_or((cmd, None), |(a, b)| (a, Some(b.trim())));
    let test = test
        .trim()
        .strip_suffix("2>&1")
        .unwrap_or(test.trim())
        .trim();
    if test.contains([';', '&', '\n', '>']) {
        return None;
    }
    let mut words = test.split_whitespace();
    let mut first = words.next()?;
    if first == "mise"
        && words.next()? == "x"
        && words.next()?.starts_with("rust@")
        && words.next()? == "--"
    {
        first = words.next()?;
    }
    let runner = match first {
        "test-shard" => "test-shard",
        "go" if words.next()? == "test" => "go",
        "cargo" if words.next()? == "test" => "cargo",
        "pytest" => "pytest",
        "python" | "python3" if words.next()? == "-m" && words.next()? == "pytest" => "pytest",
        "npm" | "pnpm" | "yarn" if words.next()? == "test" => "js",
        _ => return None,
    };
    if let Some(filter) = filter {
        static TAIL: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^tail( -[0-9]+| -n [0-9]+)?$").unwrap());
        if !pipefail || !TAIL.is_match(filter) {
            return Some((runner, None));
        }
    }
    Some((runner, Some(id(&format!("{thread}\0{cwd}\0{test}"), 32))))
}

fn snapshot(
    src: &Transaction<'_>,
    row: i64,
    cutoff: i64,
    actions: bool,
) -> Result<Option<(Vec<Span>, bool, String, String)>> {
    let mut stmt = src.prepare_cached(
        "SELECT run_id,thread_id,provider,status,ordinal,
        CAST(round(unixepoch(requested_at,'subsec')*1000) AS INTEGER),
        CAST(round(unixepoch(completed_at,'subsec')*1000) AS INTEGER),
        json_extract(payload_json,'$.modelSelection.model'), completed_at
        FROM orchestration_v2_projection_runs WHERE rowid=?",
    )?;
    let mut rows = stmt.query([row])?;
    let Some(r) = rows.next()? else {
        return Ok(None);
    };
    let start: i64 = r.get(5)?;
    if start < cutoff {
        return Ok(None);
    }
    let run: String = r.get(0)?;
    let thread: String = r.get(1)?;
    let provider: String = r.get(2)?;
    let status: String = r.get(3)?;
    let end: Option<i64> = r.get(6)?;
    let model: Option<String> = r.get(7)?;
    let stamp = format!(
        "{status}/{}",
        r.get::<_, Option<String>>(8)?.unwrap_or_default()
    );
    let mut root = Span {
        trace_id: id(&run, 32),
        span_id: id(&run, 16),
        service: "t3".into(),
        name: "run".into(),
        start_ms: start,
        end_ms: end.unwrap_or_else(now_ms).max(start),
        status_code: code(&status),
        session_id: Some(thread),
        ..Default::default()
    };
    let mut attrs = json!({"status":status,"provider":label(&provider),"model":model.as_deref().and_then(label),"ordinal":r.get::<_,i64>(4)?});
    let mut spans = vec![];
    let mut turns = BTreeSet::new();
    let mut stmt = src.prepare_cached("SELECT t.provider_turn_id,t.status,
        CAST(round(unixepoch(t.started_at,'subsec')*1000) AS INTEGER),
        CAST(round(unixepoch(t.completed_at,'subsec')*1000) AS INTEGER),
        json_extract(t.payload_json,'$.tokenUsage')
        FROM orchestration_v2_projection_run_attempts a JOIN orchestration_v2_projection_provider_turns t
        ON a.attempt_id=t.run_attempt_id WHERE a.run_id=?")?;
    let mut rows = stmt.query([&run])?;
    while let Some(r) = rows.next()? {
        let turn = id(&r.get::<_, String>(0)?, 16);
        turns.insert(turn.clone());
        let status: String = r.get(1)?;
        let mut a = json!({"status":status});
        if let Some(raw) = r.get::<_, Option<String>>(4)? {
            let usage: Value = serde_json::from_str(&raw)?;
            for k in [
                "inputTokens",
                "outputTokens",
                "cachedInputTokens",
                "reasoningOutputTokens",
                "usedTokens",
                "maxTokens",
            ] {
                if usage[k].is_number() {
                    a[k] = usage[k].clone();
                }
            }
        }
        let from = r.get::<_, Option<i64>>(2)?.unwrap_or(start);
        spans.push(Span {
            span_id: turn,
            parent_span_id: root.span_id.clone(),
            name: "provider_turn".into(),
            start_ms: from,
            end_ms: r.get::<_, Option<i64>>(3)?.unwrap_or(root.end_ms).max(from),
            status_code: code(&status),
            attrs: a.as_object().unwrap().clone(),
            ..root.clone()
        });
    }
    let mut skills = BTreeSet::new();
    let mut invoked = BTreeSet::new();
    let mut tools = 0;
    let mut failures = 0;
    let mut stmt = src.prepare_cached("SELECT turn_item_id,provider_turn_id,parent_item_id,type,status,
        CAST(round(unixepoch(coalesce(json_extract(payload_json,'$.startedAt'),updated_at),'subsec')*1000) AS INTEGER),
        CAST(round(unixepoch(json_extract(payload_json,'$.completedAt'),'subsec')*1000) AS INTEGER),
        json_extract(payload_json,'$.toolName'),
        CASE WHEN type IN ('command_execution','dynamic_tool') THEN json_quote(json_extract(payload_json,'$.input')) END,
        json_extract(payload_json,'$.childThreadId'),json_extract(payload_json,'$.creationSource'),ordinal,
        CASE WHEN ?2 AND type IN ('command_execution','dynamic_tool')
             THEN substr(json_extract(payload_json,'$.output'),1,16385) END,
        CASE WHEN ?2 AND type='user_message' THEN substr(json_extract(payload_json,'$.text'),1,16385) END,
        CASE WHEN type='command_execution' AND json_type(payload_json,'$.exitCode')='integer'
             THEN json_extract(payload_json,'$.exitCode') END,
        CASE WHEN type='command_execution' AND status IN ('failed','error')
             THEN substr(json_extract(payload_json,'$.output'),1,64) END
        FROM orchestration_v2_projection_turn_items WHERE run_id=?1 ORDER BY ordinal")?;
    let mut rows = stmt.query(params![run, actions])?;
    while let Some(r) = rows.next()? {
        let kind: String = r.get(3)?;
        let status: String = r.get(4)?;
        let tool: Option<String> = r.get(7)?;
        let name = tool.as_deref().and_then(label).unwrap_or(&kind);
        let mut a = json!({"kind":kind,"status":status,"ordinal":r.get::<_,i64>(11)?});
        if kind == "command_execution" {
            let header: Option<String> = r.get(15)?;
            let (exit, source, outcome) =
                command_result(&provider, &status, r.get(14)?, header.as_deref());
            if let Some(exit) = exit {
                a["exitCode"] = json!(exit);
            }
            a["exitSource"] = json!(source);
            a["commandOutcome"] = json!(outcome);
        }
        if actions {
            for (field, col) in [("output", 12), ("text", 13)] {
                if let Some(value) = r.get::<_, Option<String>>(col)? {
                    a[field] = excerpt(&value);
                }
            }
        }
        if let Some(raw) = r.get::<_, Option<String>>(8)? {
            let input: Value = serde_json::from_str(&raw)?;
            if kind == "command_execution" {
                if let Some((runner, key)) = input
                    .as_str()
                    .and_then(|cmd| test_command(cmd, root.session_id.as_deref()?))
                {
                    a["testRunner"] = json!(runner);
                    if let Some(key) = key {
                        a["testKey"] = json!(key);
                    }
                }
            }
            if actions && !input.is_null() {
                a["input"] = excerpt(input.as_str().unwrap_or(&raw));
            }
            if let Some((skill, evidence)) = skill(name, &input) {
                a["skill"] = json!(skill);
                a["evidence"] = json!(evidence);
                if status == "completed" {
                    skills.insert(skill.to_owned());
                    if evidence == "invocation" {
                        invoked.insert(skill.to_owned());
                    }
                }
            }
        }
        if matches!(
            kind.as_str(),
            "command_execution" | "dynamic_tool" | "web_search" | "file_search" | "file_change"
        ) {
            tools += 1;
            if code(&status) == 2 {
                failures += 1;
            }
        }
        if kind == "subagent" {
            a["childThread"] = json!(r.get::<_, Option<String>>(9)?);
        }
        if kind == "user_message" {
            attrs["source"] = json!(r.get::<_, Option<String>>(10)?);
        }
        let from = r.get::<_, Option<i64>>(5)?.unwrap_or(start);
        let turn = r.get::<_, Option<String>>(1)?;
        let parent = r
            .get::<_, Option<String>>(2)?
            .map(|p| id(&p, 16))
            .or_else(|| turn.map(|t| id(&t, 16)).filter(|t| turns.contains(t)))
            .unwrap_or_else(|| root.span_id.clone());
        let to = r.get::<_, Option<i64>>(6)?.unwrap_or_else(|| {
            if matches!(status.as_str(), "running" | "pending" | "waiting") {
                root.end_ms
            } else {
                from
            }
        });
        spans.push(Span {
            span_id: id(&r.get::<_, String>(0)?, 16),
            parent_span_id: parent,
            name: name.into(),
            start_ms: from,
            end_ms: to.max(from),
            status_code: code(&status),
            attrs: a.as_object().unwrap().clone(),
            ..root.clone()
        });
    }
    attrs["skills"] = json!(skills);
    attrs["invoked"] = json!(invoked);
    attrs["tools"] = json!(tools);
    attrs["failedTools"] = json!(failures);
    root.attrs = attrs.as_object().unwrap().clone();
    spans.insert(0, root);
    Ok(Some((spans, end.is_none(), run, stamp)))
}

// PRQ owns the files. Only consume complete lines, and key by content so restarts
// and a replay of a rotated file do not count the same decision twice.
fn prq(dir: &Path, name: &str, offset: &mut u64, dest: &mut Connection, cutoff: i64) -> Result<()> {
    let file = File::open(dir.join(format!("{name}.jsonl")))?;
    let size = file.metadata()?.len();
    if size == *offset {
        return Ok(());
    }
    if size < *offset {
        *offset = 0;
    }
    let mut reader = BufReader::new(file);
    reader.seek(SeekFrom::Start(*offset))?;
    loop {
        let mut pos = *offset;
        let mut batch = Vec::new();
        for _ in 0..256 {
            let mut line = String::new();
            let n = reader.read_line(&mut line)?;
            if !line.ends_with('\n') {
                break;
            }
            pos += n as u64;
            let Ok(d) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(time) = d[if name == "stats" { "at" } else { "time" }].as_str() else {
                continue;
            };
            let Some(ts) = dest
                .prepare_cached("SELECT CAST(round(unixepoch(?,'subsec')*1000) AS INTEGER)")?
                .query_row([time], |r| r.get::<_, Option<i64>>(0))?
            else {
                continue;
            };
            if ts < cutoff {
                continue;
            }
            let mut a = json!({});
            for k in [
                "merged",
                "approvedByAPerson",
                "medianHoursToFirstReview",
                "medianHoursToApproval",
                "reviewPostsPerPr",
                "peerReviewPostsPerPr",
                "commitsPerPr",
                "reverts",
                "inputTokens",
                "outputTokens",
                "judgeRetries",
                "judgeSeconds",
            ] {
                if d[k].is_number() {
                    a[k] = d[k].clone();
                }
            }
            if name == "shadow" {
                a["verdict"] = json!(d["verdict"].as_str().and_then(label));
                a["model"] = json!(d["model"].as_str().and_then(label));
                a["judgeError"] = json!(!d["judgeError"].is_null());
            }
            batch.push(Span {
                trace_id: id(line.trim(), 32),
                span_id: id(line.trim(), 16),
                service: "prq".into(),
                name: name.into(),
                start_ms: ts,
                end_ms: ts,
                attrs: a.as_object().unwrap().clone(),
                ..Default::default()
            });
        }
        if pos == *offset {
            break;
        }
        let tx = dest.transaction()?;
        for span in &batch {
            if !tx
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM spans WHERE trace_id=? AND service='prq')",
                )?
                .query_row([&span.trace_id], |r| r.get::<_, bool>(0))?
            {
                insert_spans(&tx, std::slice::from_ref(span))?;
            }
        }
        tx.commit()?;
        *offset = pos;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::schema_sql;

    #[test]
    fn test_command_requires_reliable_shell_structure() {
        let key = |s| test_command(s, "t").unwrap().1;
        let go = key("go test ./a");
        assert!(go.is_some());
        assert_eq!(
            go,
            key("/bin/zsh -lc 'set -o pipefail; go test ./a 2>&1 | tail -n 10'")
        );
        assert_ne!(go, key("cd b && go test ./a"));
        assert_ne!(go, key("go test ./b"));
        assert_ne!(go, test_command("go test ./a", "other").unwrap().1);
        assert!(key("go test ./a | tail").is_none());
        assert!(key("go test ./a || true").is_none());
        assert!(key("test-shard ./internal/a/ -test.short").is_some());
        assert!(key("mise x rust@stable -- cargo test --offline").is_some());
        for cmd in [
            "echo go test",
            "go test ./a; true",
            "cat <<EOF\ngo test",
            "go test $PKG",
        ] {
            assert!(test_command(cmd, "t").is_none());
        }
    }

    #[test]
    fn command_evidence_is_conservative() {
        let header = Some("Error: Exit code 128\r\nprivate output");
        assert_eq!(
            command_result("claudeAgent", "failed", None, header),
            (Some(128), "claude_header", "nonzero")
        );
        assert_eq!(
            command_result("claudeAgent", "failed", Some(2), header),
            (Some(2), "native", "nonzero")
        );
        assert_eq!(
            command_result("claudeAgent", "completed", None, header),
            (None, "status_only", "completed_without_code")
        );
        assert_eq!(command_result("codex", "failed", None, header).0, None);
        for bad in [
            "Error: Exit code 1 extra",
            "Error: Exit code 999",
            "Error: Exit code 0",
            "output\nError: Exit code 3",
        ] {
            assert_eq!(
                command_result("claudeAgent", "failed", None, Some(bad)).0,
                None
            );
        }
        assert_eq!(
            command_result("cursor", "interrupted", None, None).2,
            "interrupted"
        );
    }

    #[test]
    fn skill_evidence_is_limited_to_calls_and_reads() {
        assert_eq!(
            skill("Skill", &json!({"skill":"ops:review","args":"sensitive"})),
            Some(("ops:review", "invocation"))
        );
        assert_eq!(
            skill("Read", &json!({"path":"/private/review/SKILL.md"})),
            Some(("review", "file_read"))
        );
        assert_eq!(
            skill(
                "command_execution",
                &json!("/bin/zsh -lc 'cat ~/.agents/skills/review/SKILL.md'")
            ),
            Some(("review", "file_read"))
        );
        assert_eq!(
            skill("command_execution", &json!("echo /private/review/SKILL.md")),
            None
        );
        assert_eq!(skill("Skill", &json!({"skill":"review --secret"})), None);
        assert_eq!(
            skill("delegate_task", &json!({"task":"cat /review/SKILL.md"})),
            None
        );
    }

    fn test_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "agent-ops-{name}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn refresh_and_restart_replace_the_live_run_and_scrub_content() -> Result<()> {
        let dir = test_dir("t3");
        let path = dir.join("test.sqlite");
        let src = Connection::open(&path)?;
        src.execute_batch(r#"
        CREATE TABLE orchestration_v2_projection_runs(run_id,thread_id,provider,status,ordinal,requested_at,completed_at,payload_json);
        CREATE TABLE orchestration_v2_projection_run_attempts(attempt_id,run_id);
        CREATE TABLE orchestration_v2_projection_provider_turns(provider_turn_id,status,started_at,completed_at,payload_json,run_attempt_id);
        CREATE TABLE orchestration_v2_projection_turn_items(turn_item_id,provider_turn_id,parent_item_id,type,status,updated_at,payload_json,run_id,ordinal);
        INSERT INTO orchestration_v2_projection_runs VALUES('run','thread','claudeAgent','running',1,'2025-04-01T00:00:00.000Z',NULL,'{"modelSelection":{"model":"small"}}');
        INSERT INTO orchestration_v2_projection_run_attempts VALUES('attempt','run');
        INSERT INTO orchestration_v2_projection_provider_turns VALUES('turn','completed','2025-04-01','2025-04-01T00:00:01Z','{"tokenUsage":{"inputTokens":20,"other":"secret"}}','attempt');
        INSERT INTO orchestration_v2_projection_turn_items VALUES('call','turn',NULL,'dynamic_tool','completed','2025-04-01',
            '{"toolName":"Skill","input":{"skill":"review","args":"secret"},"output":"secret"}','run',1),
            ('read','turn',NULL,'dynamic_tool','completed','2025-04-01','{"toolName":"Read","input":{"path":"/secret/review/SKILL.md"}}','run',2),
            ('cmd','turn',NULL,'command_execution','failed','2025-04-01','{"input":"cat /secret/other/SKILL.md","output":"Error: Exit code 127\nsecret"}','run',3);
        "#)?;
        let mut dest = Connection::open_in_memory()?;
        dest.execute_batch(&schema_sql())?;
        let mut poll = Poll::default();
        poll.sync(&path, &mut dest, 1, true)?;
        assert_eq!(poll.active.len(), 1);
        src.execute("UPDATE orchestration_v2_projection_runs SET status='completed',completed_at='2025-04-01T00:00:02.001Z'",[])?;
        poll.sync(&path, &mut dest, 1, false)?;
        assert!(poll.active.is_empty());
        Poll::default().sync(&path, &mut dest, 1, true)?;
        let count = |sql: &str| dest.query_row(sql, [], |r| r.get::<_, i64>(0));
        assert_eq!(count("SELECT count(*) FROM spans")?, 5);
        assert_eq!(count("SELECT count(*) FROM spans WHERE json_extract(attrs,'$.exitSource')='claude_header' AND json_extract(attrs,'$.exitCode')=127")?,1);
        assert_eq!(
            count("SELECT count(*) FROM spans WHERE attrs LIKE '%secret%'")?,
            0
        );
        assert_eq!(
            count("SELECT count(*) FROM spans a JOIN spans b ON a.parent_span_id=b.span_id")?,
            4
        );
        assert_eq!(
            count("SELECT end_ms-start_ms FROM spans WHERE name='run'")?,
            2001
        );
        assert_eq!(count("SELECT count(*) FROM skill_day")?, 1);
        assert_eq!(
            count(
                "SELECT runs FROM skill_day WHERE skill='review' AND invoked=1 AND failed_tools=1"
            )?,
            1
        );
        src.execute_batch(r#"
            CREATE TABLE projection_projects(project_id,workspace_root);
            CREATE TABLE orchestration_v2_projection_threads(thread_id,project_id);
            INSERT INTO orchestration_v2_projection_threads VALUES('thread',1);
            INSERT INTO orchestration_v2_projection_turn_items VALUES
              ('msg','turn',NULL,'user_message','completed','2025-04-01','{"text":"secret correction"}','run',4),
              ('hidden','turn',NULL,'reasoning','completed','2025-04-01','{"text":"never copy"}','run',5),
              ('sensitive','turn',NULL,'dynamic_tool','completed','2025-04-01','{"input":{"apiKey":"demo"},"output":"Bearer example123"}','run',6),
              ('sensitive-msg','turn',NULL,'user_message','completed','2025-04-01','{"text":"PASSWORD=demo"}','run',7);
        "#)?;
        let main = dir.join("main");
        let linked = dir.join("linked");
        std::fs::create_dir_all(main.join(".git/worktrees/linked"))?;
        std::fs::create_dir_all(linked.join("sub"))?;
        std::fs::write(
            linked.join(".git"),
            "gitdir: ../main/.git/worktrees/linked\n",
        )?;
        std::fs::write(main.join(".git/worktrees/linked/commondir"), "../..\n")?;
        src.execute(
            "INSERT INTO projection_projects VALUES(1,?)",
            [main.to_str().unwrap()],
        )?;
        let db = dir.join("actions.db");
        let mut history = Connection::open(&db)?;
        history.execute_batch(&schema_sql())?;
        Poll {
            action_project: Some(crate::project::key(&linked)?),
            ..Default::default()
        }
        .sync(&path, &mut history, 1, true)?;
        let reader = crate::query::open_project_reader(&db, &linked.join("sub"))?;
        let check = |sql: &str| reader.query_row(sql, [], |r| r.get::<_, i64>(0));
        assert_eq!(check("SELECT count(*) FROM project_actions WHERE output='secret' AND input LIKE '%review%'")?,1);
        assert_eq!(
            check("SELECT count(*) FROM project_actions WHERE message='secret correction'")?,
            1
        );
        assert_eq!(
            check("SELECT count(*) FROM project_spans WHERE attrs LIKE '%never copy%'")?,
            0
        );
        assert_eq!(check("SELECT count(*) FROM project_actions WHERE input='[REDACTED]' AND output='[REDACTED]'")?,1);
        assert_eq!(
            check("SELECT count(*) FROM project_actions WHERE message='[REDACTED]'")?,
            1
        );
        assert!(reader.execute("DELETE FROM spans", []).is_err());
        let other = crate::query::open_project_reader(&db, &dir)?;
        assert_eq!(
            other.query_row("SELECT count(*) FROM project_actions", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        Poll {
            action_project: Some(crate::project::key(&dir)?),
            ..Default::default()
        }
        .sync(&path, &mut history, 1, true)?;
        assert_eq!(check("SELECT count(*) FROM project_actions WHERE input IS NOT NULL OR output IS NOT NULL OR message IS NOT NULL")?,0);
        Poll::default().sync(&path, &mut history, 1, true)?;
        assert_eq!(check("SELECT count(*) FROM project_actions WHERE input IS NOT NULL OR output IS NOT NULL OR message IS NOT NULL")?,0);
        assert_eq!(check("SELECT count(*) FROM project_runs")?, 1);
        drop(reader);
        drop(other);
        drop(history);
        drop(src);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn prq_consumes_whole_lines_and_ignores_replays() -> Result<()> {
        use std::io::Write;
        let dir = test_dir("prq");
        let mut file = File::create(dir.join("shadow.jsonl"))?;
        let mut dest = Connection::open_in_memory()?;
        dest.execute_batch(&schema_sql())?;
        let mut pos = 0;
        write!(
            file,
            r#"{{"time":"2025-04-01T00:00:00Z","author":"secret","verdict":"not-ready"}}"#
        )?;
        prq(&dir, "shadow", &mut pos, &mut dest, 1)?;
        assert_eq!(pos, 0);
        writeln!(file)?;
        prq(&dir, "shadow", &mut pos, &mut dest, 1)?;
        pos = 0;
        prq(&dir, "shadow", &mut pos, &mut dest, 1)?;
        assert_eq!(
            dest.query_row(
                "SELECT count(*) FROM spans WHERE attrs NOT LIKE '%secret%'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            1
        );
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}

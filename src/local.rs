//! Opt-in metadata imports. T3 remains the only writer of its own database.
//! Selected action content requires explicit opt-in.
use crate::{
    model::Span,
    now_ms,
    store::{insert_prq_spans_conn, rebuild_skill_day_conn, replace_t3_run_conn, WriteOp},
};
use regex::bytes::{Regex, RegexBuilder};
use rusqlite::{params, Connection, OpenFlags, Transaction};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, LazyLock};
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

trait Sink {
    fn replace_t3_run(&mut self, trace_id: String, spans: Vec<Span>) -> Result<()>;
    fn rebuild_skill_day(&mut self, first_ms: i64, today_ms: i64) -> Result<()>;
    fn insert_prq_spans(&mut self, spans: Vec<Span>) -> Result<()>;
}

impl Sink for mpsc::SyncSender<WriteOp> {
    fn replace_t3_run(&mut self, trace_id: String, spans: Vec<Span>) -> Result<()> {
        self.send(WriteOp::ReplaceT3Run { trace_id, spans })?;
        Ok(())
    }
    fn rebuild_skill_day(&mut self, first_ms: i64, today_ms: i64) -> Result<()> {
        self.send(WriteOp::RebuildSkillDay { first_ms, today_ms })?;
        Ok(())
    }
    fn insert_prq_spans(&mut self, spans: Vec<Span>) -> Result<()> {
        self.send(WriteOp::InsertPrqSpans(spans))?;
        Ok(())
    }
}

impl Sink for Connection {
    fn replace_t3_run(&mut self, trace_id: String, spans: Vec<Span>) -> Result<()> {
        replace_t3_run_conn(self, &trace_id, &spans)?;
        Ok(())
    }
    fn rebuild_skill_day(&mut self, first_ms: i64, today_ms: i64) -> Result<()> {
        rebuild_skill_day_conn(self, first_ms, today_ms)?;
        Ok(())
    }
    fn insert_prq_spans(&mut self, spans: Vec<Span>) -> Result<()> {
        insert_prq_spans_conn(self, &spans)?;
        Ok(())
    }
}

#[derive(Debug, Default, Clone)]
pub struct Sources {
    pub actions: bool,
    pub action_project: Option<String>,
    pub opencode_db: Option<PathBuf>,
    pub t3_db: Option<PathBuf>,
    pub prq_dir: Option<PathBuf>,
}

impl Sources {
    // The server owns the sender and thread handle. Dropping the sender stops the importer.
    pub(crate) fn start(
        &self,
        mut tx: mpsc::SyncSender<WriteOp>,
        days: i64,
    ) -> Result<Option<(mpsc::Sender<()>, std::thread::JoinHandle<()>)>> {
        if self.opencode_db.is_none() && self.t3_db.is_none() && self.prq_dir.is_none() {
            return Ok(None);
        }
        let sources = self.clone();
        let (stop, rx) = mpsc::channel();
        let handle = std::thread::Builder::new()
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
                        if let Err(e) = poll.sync(path, &mut tx, cutoff, tick % 60 == 0) {
                            eprintln!("T3 import failed: {e}");
                        }
                    }
                    if let Some(path) = &sources.opencode_db {
                        // Revisit the full retention window at startup and every ten minutes
                        // to catch late completions of older messages.
                        let since = if tick % 60 == 0 {
                            cutoff
                        } else {
                            cutoff.max(now_ms() - 600_000)
                        };
                        match crate::opencode::collect(path, since) {
                            Ok(records) if !records.is_empty() => {
                                if let Err(e) = tx.send(WriteOp::ImportOpencode(records)) {
                                    eprintln!("OpenCode import failed: {e}");
                                }
                            }
                            Ok(_) => {}
                            Err(e) => eprintln!("OpenCode import failed: {e}"),
                        }
                    }
                    if let Some(dir) = &sources.prq_dir {
                        for (i, name) in ["shadow", "stats"].iter().enumerate() {
                            if let Err(e) = prq(dir, name, &mut offsets[i], &mut tx, cutoff) {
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
        Ok(Some((stop, handle)))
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
    if matches!(tool, "Skill" | "skill") {
        let name = input.get("skill").or_else(|| input.get("name"))?.as_str()?;
        return Some((label(name)?, "invocation"));
    }
    let path = match tool {
        "Read" | "read_file" | "hashline_read" => input
            .get("path")
            .or_else(|| input.get("file_path"))?
            .as_str()?,
        "command_execution" => {
            // Require an actual file-reading command. Ignore heredocs, search results and
            // references in messages or delegation prompts.
            static READ: LazyLock<Regex> = LazyLock::new(|| {
                RegexBuilder::new(
                    r#"(?:^|[;&|']\s*)(?:cat|head|tail|sed|less|more|bat)\s+[^;|&\n]*?/([A-Za-z0-9_.:-]+)/SKILL\.md(?:[\s"';&|]|$)"#,
                )
                .unicode(false)
                .dfa_size_limit(16 * 1024)
                .build()
                .unwrap()
            });
            let s = input.as_str()?;
            if s.contains("<<") {
                return None;
            }
            let cap = READ.captures(s.as_bytes())?.get(1)?.as_bytes();
            return Some((label(std::str::from_utf8(cap).ok()?)?, "file_read"));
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
    fn sync<S: Sink>(
        &mut self,
        path: &Path,
        dest: &mut S,
        cutoff: i64,
        reconcile: bool,
    ) -> Result<()> {
        let mut src = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        src.busy_timeout(Duration::from_secs(2))?;
        src.execute_batch(
            "PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA mmap_size=0; PRAGMA temp_store=FILE; PRAGMA cache_size=-512;",
        )?;
        let projects: bool = src.query_row(
            "SELECT count(*)=2 FROM sqlite_schema WHERE type='table'
             AND name IN ('projection_projects','orchestration_v2_projection_threads')",
            [],
            |r| r.get(0),
        )?;
        let titles = projects
            && src.query_row(
                "SELECT count(*)=2 FROM (SELECT name FROM pragma_table_info('projection_projects')
                  UNION ALL SELECT name FROM pragma_table_info('orchestration_v2_projection_threads')) WHERE name='title'",
                [],
                |r| r.get::<_, bool>(0),
            )?;
        let extra = Extra {
            requests: table(&src, "orchestration_v2_projection_runtime_requests")?,
            subagents: table(&src, "orchestration_v2_projection_subagents")?,
        };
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
            let Some((mut spans, active, key, stamp)) = snapshot(&read, n, cutoff, capture, extra)?
            else {
                self.active.remove(&n);
                continue;
            };
            if let Some(project) = project {
                spans[0].attrs.insert("project".into(), json!(project));
            }
            if capture && titles {
                let mut names = read.prepare_cached(
                    "SELECT t.title,p.title FROM orchestration_v2_projection_threads t
                     LEFT JOIN projection_projects p USING(project_id) WHERE t.thread_id=?",
                )?;
                let mut rows = names.query([&spans[0].session_id])?;
                if let Some(row) = rows.next()? {
                    for (i, field) in ["threadTitle", "projectTitle"].iter().enumerate() {
                        if let Some(value) = row.get::<_, Option<String>>(i)? {
                            let title: String =
                                crate::redact::clean(&value).chars().take(160).collect();
                            spans[0].attrs.insert((*field).into(), json!(title));
                        }
                    }
                }
            }
            read.commit()?;
            let trace_id = spans[0].trace_id.clone();
            dest.replace_t3_run(trace_id, spans)?;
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
            dest.rebuild_skill_day(first, today)?;
        }
        self.high = high;
        Ok(())
    }
}

// Older T3 databases lack these tables. Skip them rather than fail the whole run.
#[derive(Clone, Copy)]
struct Extra {
    requests: bool,
    subagents: bool,
}

fn table(src: &Connection, name: &str) -> Result<bool> {
    Ok(src.query_row(
        "SELECT count(*)>0 FROM sqlite_schema WHERE type='table' AND name=?",
        [name],
        |r| r.get(0),
    )?)
}

// Keep only short label-like text. Payload fields can hold any JSON type.
fn text(row: &rusqlite::Row<'_>, idx: usize) -> Result<Option<String>> {
    Ok(match row.get_ref(idx)? {
        rusqlite::types::ValueRef::Text(b) => std::str::from_utf8(b)
            .ok()
            .and_then(label)
            .map(str::to_owned),
        _ => None,
    })
}

fn code(status: &str) -> i32 {
    match status {
        "failed" | "error" => 2,
        "completed" => 1,
        _ => 0,
    }
}

fn excerpt(value: &str) -> Value {
    excerpt_limit(value, 16384)
}

fn excerpt_limit(value: &str, max_chars: usize) -> Value {
    let mut chars = crate::redact::clean(value).chars();
    let mut text: String = chars.by_ref().take(max_chars).collect();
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
        "go" if words.next()? == "test" => "go",
        "cargo" if words.next()? == "test" => "cargo",
        "pytest" => "pytest",
        "python" | "python3" if words.next()? == "-m" && words.next()? == "pytest" => "pytest",
        "npm" | "pnpm" | "yarn" if words.next()? == "test" => "js",
        _ => return None,
    };
    if let Some(filter) = filter {
        static TAIL: LazyLock<Regex> = LazyLock::new(|| {
            RegexBuilder::new(r"^tail( -[0-9]+| -n [0-9]+)?$")
                .unicode(false)
                .dfa_size_limit(16 * 1024)
                .build()
                .unwrap()
        });
        if !pipefail || !TAIL.is_match(filter.as_bytes()) {
            return Some((runner, None));
        }
    }
    Some((runner, Some(id(&format!("{thread}\0{cwd}\0{test}"), 32))))
}

fn into_map(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn parse_iso_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: i64 = s[0..4].parse().ok()?;
    let m: i64 = s[5..7].parse().ok()?;
    let d: i64 = s[8..10].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let days = days_from_civil(y, m, d);
    if b.len() == 10 {
        return Some(days * 86_400_000);
    }
    if !matches!(b[10], b'T' | b't' | b' ') || b.len() < 19 || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let hh: i64 = s[11..13].parse().ok()?;
    let mm: i64 = s[14..16].parse().ok()?;
    let ss: i64 = s[17..19].parse().ok()?;
    if hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    let mut rest = &s[19..];
    let mut frac_ms = 0i64;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits = after_dot.bytes().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 {
            return None;
        }
        let mut scale = 1_000i64;
        let mut val = 0i64;
        for ch in after_dot.bytes().take(digits.min(3)) {
            val = val * 10 + i64::from(ch - b'0');
            scale /= 10;
        }
        frac_ms = val * scale;
        rest = &after_dot[digits..];
    }
    let tz_offset_ms = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else {
        let sign: i64 = match *rest.as_bytes().first()? {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let tz = &rest[1..];
        let (th, tm) = if let Some((h, m)) = tz.split_once(':') {
            (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?)
        } else if tz.len() == 4 {
            (tz[0..2].parse::<i64>().ok()?, tz[2..4].parse::<i64>().ok()?)
        } else if tz.len() == 2 {
            (tz.parse::<i64>().ok()?, 0)
        } else {
            return None;
        };
        if th > 23 || tm > 59 {
            return None;
        }
        sign * (th * 3_600 + tm * 60) * 1_000
    };
    Some(days * 86_400_000 + (hh * 3_600 + mm * 60 + ss) * 1_000 + frac_ms - tz_offset_ms)
}

fn snapshot(
    src: &Transaction<'_>,
    row: i64,
    cutoff: i64,
    actions: bool,
    extra: Extra,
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
    let mut turns = HashMap::new();
    let mut stmt = src.prepare_cached("SELECT t.provider_turn_id,t.status,
        CAST(round(unixepoch(t.started_at,'subsec')*1000) AS INTEGER),
        CAST(round(unixepoch(t.completed_at,'subsec')*1000) AS INTEGER),
        json_extract(t.payload_json,'$.tokenUsage'),json_extract(a.payload_json,'$.nativeThreadId'),
        json_extract(t.payload_json,'$.turnTokenUsage')
        FROM orchestration_v2_projection_run_attempts a JOIN orchestration_v2_projection_provider_turns t
        ON a.attempt_id=t.run_attempt_id WHERE a.run_id=?")?;
    let mut rows = stmt.query([&run])?;
    while let Some(r) = rows.next()? {
        let turn = id(&r.get::<_, String>(0)?, 16);
        turns.insert(turn.clone(), spans.len());
        let status: String = r.get(1)?;
        let native: Option<String> = r.get(5)?;
        let mut a = json!({"status":status, "provider":attrs["provider"], "model":attrs["model"],
            "nativeSession":native.as_deref().and_then(label)});
        if let Some(raw) = r.get::<_, Option<String>>(4)? {
            let usage: Value = serde_json::from_str(&raw)?;
            for k in [
                "inputTokens",
                "outputTokens",
                "cachedInputTokens",
                "cacheCreationTokens",
                "reasoningOutputTokens",
                "usedTokens",
                "maxTokens",
            ] {
                if usage[k].is_number() {
                    a[k] = usage[k].clone();
                }
            }
        }
        // Complete turn totals (e.g. Grok/Cursor and multi-step Claude/Codex turns) live in turnTokenUsage.
        if let Some(raw) = r.get::<_, Option<String>>(6)? {
            let usage: Value = serde_json::from_str(&raw)?;
            for (src_k, dst_k) in [
                ("inputTokens", "inputTokens"),
                ("outputTokens", "outputTokens"),
                ("cacheReadTokens", "cachedInputTokens"),
                ("cachedInputTokens", "cachedInputTokens"),
                ("cacheWriteTokens", "cacheCreationTokens"),
                ("cacheCreationTokens", "cacheCreationTokens"),
                ("reasoningTokens", "reasoningOutputTokens"),
            ] {
                if usage[src_k].is_number() {
                    a[dst_k] = usage[src_k].clone();
                }
            }
        }
        let from = r.get::<_, Option<i64>>(2)?.unwrap_or(start);
        spans.push(Span {
            trace_id: root.trace_id.clone(),
            span_id: turn,
            parent_span_id: root.span_id.clone(),
            service: "t3".into(),
            name: "provider_turn".into(),
            start_ms: from,
            end_ms: r.get::<_, Option<i64>>(3)?.unwrap_or(root.end_ms).max(from),
            status_code: code(&status),
            session_id: root.session_id.clone(),
            attrs: into_map(a),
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
        CASE WHEN ?2 AND type='user_message' THEN substr(json_extract(payload_json,'$.text'),1,16385)
             WHEN ?2 AND type='assistant_message' THEN substr(json_extract(payload_json,'$.text'),1,32769) END,
        CASE WHEN type='command_execution' AND json_type(payload_json,'$.exitCode')='integer'
             THEN json_extract(payload_json,'$.exitCode') END,
        CASE WHEN type='command_execution' AND status IN ('failed','error')
             THEN substr(json_extract(payload_json,'$.output'),1,64) END,
        CASE WHEN type='subagent' THEN json_extract(payload_json,'$.subagentId') END,
        CASE WHEN type='assistant_message' THEN json_extract(payload_json,'$.phase') END,
        CASE WHEN ?2 AND type='file_change' THEN substr(json_extract(payload_json,'$.fileName'),1,1025) END,
        CASE WHEN ?2 AND type='file_change' THEN json_extract(payload_json,'$.operation') END,
        CASE WHEN ?2 AND type='file_change' AND json_type(payload_json,'$.additions')='integer'
             THEN json_extract(payload_json,'$.additions') END,
        CASE WHEN ?2 AND type='file_change' AND json_type(payload_json,'$.deletions')='integer'
             THEN json_extract(payload_json,'$.deletions') END,
        CASE WHEN ?2 AND type='file_change' THEN substr(json_extract(payload_json,'$.diffStr'),1,32769) END,
        CASE WHEN ?2 AND type='file_change' AND json_extract(payload_json,'$.diffStr') IS NULL
                  AND (json_extract(payload_json,'$.oldStr') IS NOT NULL OR json_extract(payload_json,'$.newStr') IS NOT NULL)
             THEN substr('--- old' || char(10) || coalesce(json_extract(payload_json,'$.oldStr'),'') || char(10) || '+++ new' || char(10) || coalesce(json_extract(payload_json,'$.newStr'),''),1,32769) END,
        CASE WHEN ?2 AND type='file_search' THEN substr(json_extract(payload_json,'$.pattern'),1,16385)
             WHEN ?2 AND type='web_search' THEN substr(json_extract(payload_json,'$.patterns'),1,16385) END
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
        if kind == "assistant_message" {
            if let Some(phase) = text(r, 17)? {
                a["phase"] = json!(phase);
            }
        }
        if actions {
            if let Some(value) = r.get::<_, Option<String>>(12)? {
                a["output"] = excerpt(&value);
            }
            if let Some(value) = r.get::<_, Option<String>>(13)? {
                let limit = if kind == "assistant_message" { 32768 } else { 16384 };
                a["text"] = excerpt_limit(&value, limit);
            }
            if kind == "file_change" {
                if let Some(file_name) = r.get::<_, Option<String>>(18)? {
                    a["fileName"] = excerpt_limit(&file_name, 1024);
                }
                if let Some(op) = text(r, 19)? {
                    a["operation"] = json!(op);
                }
                if let Some(add) = r.get::<_, Option<i64>>(20)? {
                    a["additions"] = json!(add);
                }
                if let Some(del) = r.get::<_, Option<i64>>(21)? {
                    a["deletions"] = json!(del);
                }
                let diff = r
                    .get::<_, Option<String>>(22)?
                    .or(r.get::<_, Option<String>>(23)?);
                if let Some(diff) = diff {
                    a["diff"] = excerpt_limit(&diff, 32768);
                }
            }
            if matches!(kind.as_str(), "file_search" | "web_search") {
                if let Some(pat) = r.get::<_, Option<String>>(24)? {
                    a["input"] = excerpt(&pat);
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
        let turn = r.get::<_, Option<String>>(1)?.map(|t| id(&t, 16));
        if matches!(
            kind.as_str(),
            "command_execution" | "dynamic_tool" | "web_search" | "file_search" | "file_change"
        ) {
            let tool_failed = code(&status) == 2 || a["commandOutcome"] == "nonzero";
            // Keep per-turn tool totals with the replaceable snapshot, never in additive rollups.
            if let Some(&idx) = turn.as_ref().and_then(|t| turns.get(t)) {
                let counts = spans[idx]
                    .attrs
                    .entry("toolCounts")
                    .or_insert_with(|| json!({}));
                let pair = &mut counts[name];
                *pair = json!([
                    pair.get(0).and_then(Value::as_i64).unwrap_or(0) + 1,
                    pair.get(1).and_then(Value::as_i64).unwrap_or(0) + i64::from(tool_failed)
                ]);
            }
            tools += 1;
            if tool_failed {
                failures += 1;
            }
        }
        if kind == "subagent" {
            a["childThread"] = json!(r.get::<_, Option<String>>(9)?);
            // The id is only a lookup key and is never stored, so it skips the label filter.
            let sub = match r.get_ref(16)? {
                rusqlite::types::ValueRef::Text(b) if extra.subagents => {
                    std::str::from_utf8(b).ok()
                }
                _ => None,
            };
            if let Some(sub) = sub {
                // The model that ran, then the one asked for. Never the prompt or result.
                let mut stmt = src.prepare_cached(
                    "SELECT origin,status,coalesce(
                       nullif(json_extract(payload_json,'$.executedModel'),''),
                       nullif(json_extract(payload_json,'$.model'),''),
                       json_extract(payload_json,'$.modelSelection.model'))
                     FROM orchestration_v2_projection_subagents WHERE subagent_id=?",
                )?;
                let mut found = stmt.query([&sub])?;
                if let Some(s) = found.next()? {
                    for (idx, field) in [
                        (0, "subagentOrigin"),
                        (1, "subagentStatus"),
                        (2, "subagentModel"),
                    ] {
                        if let Some(value) = text(s, idx)? {
                            a[field] = json!(value);
                        }
                    }
                }
            }
        }
        if kind == "user_message" {
            attrs["source"] = json!(r.get::<_, Option<String>>(10)?);
        }
        let from = r.get::<_, Option<i64>>(5)?.unwrap_or(start);
        let parent = r
            .get::<_, Option<String>>(2)?
            .map(|p| id(&p, 16))
            .or_else(|| turn.filter(|t| turns.contains_key(t)))
            .unwrap_or_else(|| root.span_id.clone());
        let to = r.get::<_, Option<i64>>(6)?.unwrap_or_else(|| {
            if matches!(status.as_str(), "running" | "pending" | "waiting") {
                root.end_ms
            } else {
                from
            }
        });
        spans.push(Span {
            trace_id: root.trace_id.clone(),
            span_id: id(&r.get::<_, String>(0)?, 16),
            parent_span_id: parent,
            service: "t3".into(),
            name: name.into(),
            start_ms: from,
            end_ms: to.max(from),
            status_code: code(&status),
            session_id: root.session_id.clone(),
            attrs: into_map(a),
        });
    }
    if extra.requests {
        // A request's span is how long the agent waited on a person. Answers and feedback stay in T3.
        let mut stmt = src.prepare_cached(
            "SELECT q.runtime_request_id,q.provider_turn_id,q.kind,q.status,
             CAST(round(unixepoch(q.created_at,'subsec')*1000) AS INTEGER),
             CAST(round(unixepoch(q.resolved_at,'subsec')*1000) AS INTEGER),
             json_extract(q.payload_json,'$.decision')
             FROM orchestration_v2_projection_run_attempts a
             JOIN orchestration_v2_projection_provider_turns t ON a.attempt_id=t.run_attempt_id
             JOIN orchestration_v2_projection_runtime_requests q ON q.provider_turn_id=t.provider_turn_id
             WHERE a.run_id=? ORDER BY q.created_at",
        )?;
        let mut rows = stmt.query([&run])?;
        while let Some(r) = rows.next()? {
            let turn = id(&r.get::<_, String>(1)?, 16);
            let status = text(r, 3)?.unwrap_or_default();
            let mut a = json!({"kind": text(r, 2)?, "status": status});
            if let Some(decision) = text(r, 6)? {
                a["decision"] = json!(decision);
            }
            let from = r.get::<_, Option<i64>>(4)?.unwrap_or(start);
            let to = r.get::<_, Option<i64>>(5)?.unwrap_or(root.end_ms);
            spans.push(Span {
                trace_id: root.trace_id.clone(),
                span_id: id(&r.get::<_, String>(0)?, 16),
                parent_span_id: if turns.contains_key(&turn) {
                    turn
                } else {
                    root.span_id.clone()
                },
                service: "t3".into(),
                name: "runtime_request".into(),
                start_ms: from,
                end_ms: to.max(from),
                status_code: code(&status),
                session_id: root.session_id.clone(),
                attrs: into_map(a),
            });
        }
    }
    attrs["skills"] = json!(skills);
    attrs["invoked"] = json!(invoked);
    attrs["tools"] = json!(tools);
    attrs["failedTools"] = json!(failures);
    root.attrs = into_map(attrs);
    spans.insert(0, root);
    Ok(Some((spans, end.is_none(), run, stamp)))
}

// PRQ owns the files. Only consume complete lines, and key by content so restarts
// and a replay of a rotated file do not count the same decision twice.
fn prq<S: Sink>(dir: &Path, name: &str, offset: &mut u64, dest: &mut S, cutoff: i64) -> Result<()> {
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
    let mut line = String::new();
    loop {
        let mut pos = *offset;
        let mut batch = Vec::new();
        for _ in 0..256 {
            line.clear();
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
            let Some(ts) = parse_iso_ms(time) else {
                continue;
            };
            if ts < cutoff {
                continue;
            }
            let mut a = Map::new();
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
                    a.insert(k.into(), d[k].clone());
                }
            }
            if name == "shadow" {
                a.insert("verdict".into(), json!(d["verdict"].as_str().and_then(label)));
                a.insert("model".into(), json!(d["model"].as_str().and_then(label)));
                a.insert("judgeError".into(), json!(!d["judgeError"].is_null()));
            }
            let trimmed = line.trim();
            batch.push(Span {
                trace_id: id(trimmed, 32),
                span_id: id(trimmed, 16),
                service: "prq".into(),
                name: name.into(),
                start_ms: ts,
                end_ms: ts,
                attrs: a,
                ..Default::default()
            });
        }
        if pos == *offset {
            break;
        }
        if !batch.is_empty() {
            dest.insert_prq_spans(batch)?;
        }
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
            skill("hashline_read", &json!({"path":"/private/grok-review/SKILL.md"})),
            Some(("grok-review", "file_read"))
        );
        assert_eq!(
            skill("skill", &json!({"name":"grok:review"})),
            Some(("grok:review", "invocation"))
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
        CREATE TABLE orchestration_v2_projection_run_attempts(attempt_id,run_id,payload_json);
        CREATE TABLE orchestration_v2_projection_provider_turns(provider_turn_id,status,started_at,completed_at,payload_json,run_attempt_id);
        CREATE TABLE orchestration_v2_projection_turn_items(turn_item_id,provider_turn_id,parent_item_id,type,status,updated_at,payload_json,run_id,ordinal);
        INSERT INTO orchestration_v2_projection_runs VALUES('run','thread','claudeAgent','running',1,'2025-04-01T00:00:00.000Z',NULL,'{"modelSelection":{"model":"small"}}');
        INSERT INTO orchestration_v2_projection_run_attempts VALUES('attempt','run','{"nativeThreadId":"native"}');
        INSERT INTO orchestration_v2_projection_provider_turns VALUES('turn','completed','2025-04-01','2025-04-01T00:00:01Z','{"tokenUsage":{"inputTokens":20,"cachedInputTokens":12,"outputTokens":5,"other":"secret"}}','attempt');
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
        let count = |c: &Connection, sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0));
        assert_eq!(count(&dest, "SELECT count(*) FROM spans")?, 5);
        assert_eq!(count(&dest, "SELECT sum(input_tokens) FROM overview_api_minute WHERE model='small' AND session_id='native' AND service='claude-code'")?, 8);
        assert_eq!(
            count(&dest, "SELECT sum(output_tokens) FROM overview_api_minute")?,
            5
        );
        // Cursor turns report full token counts in turnTokenUsage rather than tokenUsage.
        src.execute_batch(r#"
        INSERT INTO orchestration_v2_projection_runs VALUES('crun','cthread','cursor','completed',1,'2025-04-01T00:01:00.000Z','2025-04-01T00:01:05.000Z','{"modelSelection":{"model":"gemini-4-neon"}}');
        INSERT INTO orchestration_v2_projection_run_attempts VALUES('cattempt','crun','{"nativeThreadId":"agent-1"}');
        INSERT INTO orchestration_v2_projection_provider_turns VALUES('cturn','completed','2025-04-01T00:01:00Z','2025-04-01T00:01:05Z',
            '{"tokenUsage":{"usedTokens":500},"turnTokenUsage":{"inputTokens":100,"cachedInputTokens":60,"cacheCreationTokens":10,"outputTokens":25,"reasoningTokens":7}}','cattempt');
        INSERT INTO orchestration_v2_projection_runs VALUES('grun','gthread','grokBuild','completed',1,'2025-04-01T00:02:00.000Z','2025-04-01T00:02:05.000Z','{"modelSelection":{"model":"grok-4.6"}}');
        INSERT INTO orchestration_v2_projection_run_attempts VALUES('gattempt','grun','{"nativeThreadId":"grok-1"}');
        INSERT INTO orchestration_v2_projection_provider_turns VALUES('gturn','completed','2025-04-01T00:02:00Z','2025-04-01T00:02:05Z',
            '{"turnTokenUsage":{"inputTokens":100,"cacheReadTokens":50,"cacheWriteTokens":10,"outputTokens":20,"reasoningTokens":5}}','gattempt');
        "#)?;
        Poll::default().sync(&path, &mut dest, 1, true)?;
        assert_eq!(count(&dest, "SELECT sum(input_tokens) FROM overview_api_minute WHERE service='cursor' AND model='gemini-4-neon'")?, 30);
        assert_eq!(count(&dest, "SELECT sum(cache_read_tokens) FROM overview_api_minute WHERE service='cursor'")?, 60);
        assert_eq!(count(&dest, "SELECT sum(cache_creation_tokens) FROM overview_api_minute WHERE service='cursor'")?, 10);
        assert_eq!(count(&dest, "SELECT sum(output_tokens) FROM overview_api_minute WHERE service='cursor'")?, 25);
        assert_eq!(count(&dest, "SELECT sum(input_tokens) FROM overview_api_minute WHERE service='grok' AND model='grok-4.6'")?, 40);
        assert_eq!(count(&dest, "SELECT sum(cache_read_tokens) FROM overview_api_minute WHERE service='grok'")?, 50);
        assert_eq!(count(&dest, "SELECT sum(cache_creation_tokens) FROM overview_api_minute WHERE service='grok'")?, 10);
        assert_eq!(count(&dest, "SELECT sum(output_tokens) FROM overview_api_minute WHERE service='grok'")?, 20);
        // Direct grok-cli telemetry normalizes to service='grok' in overview views.
        dest.execute(
            "INSERT INTO api_minute VALUES(1743465720000,'grok-cli','grok-2','grok-4.6',1,0,15,9,30,0,0.01,100.0)",
            [],
        )?;
        assert_eq!(count(&dest, "SELECT sum(output_tokens) FROM overview_api_minute WHERE service='grok'")?, 29);
        dest.execute("DELETE FROM api_minute WHERE service='grok-cli'", [])?;
        src.execute_batch("DELETE FROM orchestration_v2_projection_provider_turns WHERE provider_turn_id IN ('cturn','gturn'); DELETE FROM orchestration_v2_projection_run_attempts WHERE attempt_id IN ('cattempt','gattempt'); DELETE FROM orchestration_v2_projection_runs WHERE run_id IN ('crun','grun');")?;
        dest.execute("DELETE FROM spans WHERE session_id IN ('cthread','gthread')", [])?;
        assert_eq!(count(&dest, "SELECT sum(calls) FROM overview_tool_minute")?, 3);
        assert_eq!(count(&dest, "SELECT sum(failures) FROM overview_tool_minute")?, 1);
        assert_eq!(count(&dest, "SELECT count(*) FROM spans WHERE json_extract(attrs,'$.exitSource')='claude_header' AND json_extract(attrs,'$.exitCode')=127")?,1);
        assert_eq!(
            count(&dest, "SELECT count(*) FROM spans WHERE attrs LIKE '%secret%'")?,
            0
        );
        assert_eq!(
            count(&dest, "SELECT count(*) FROM spans a JOIN spans b ON a.parent_span_id=b.span_id")?,
            4
        );
        assert_eq!(
            count(&dest, "SELECT end_ms-start_ms FROM spans WHERE name='run'")?,
            2001
        );
        assert_eq!(count(&dest, "SELECT count(*) FROM skill_day")?, 1);
        assert_eq!(
            count(
                &dest,
                "SELECT runs FROM skill_day WHERE skill='review' AND invoked=1 AND failed_tools=1"
            )?,
            1
        );
        src.execute_batch(r#"
            CREATE TABLE projection_projects(project_id,workspace_root,title);
            CREATE TABLE orchestration_v2_projection_threads(thread_id,project_id,title);
            INSERT INTO orchestration_v2_projection_threads VALUES('thread',1,'Review changes');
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
            "INSERT INTO projection_projects VALUES(1,?,'Example')",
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
        assert_eq!(check("SELECT count(*) FROM project_runs WHERE json_extract(attrs,'$.threadTitle')='Review changes' AND json_extract(attrs,'$.projectTitle')='Example'")?,1);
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
        assert_eq!(check("SELECT count(*) FROM project_runs WHERE json_extract(attrs,'$.threadTitle') IS NOT NULL OR json_extract(attrs,'$.projectTitle') IS NOT NULL")?,0);
        // Verify assistant_message, file_change, file_search capture, redaction, and FTS5 indexing.
        src.execute_batch(r#"
            INSERT INTO orchestration_v2_projection_turn_items VALUES
              ('fc1','turn',NULL,'file_change','completed','2025-04-01','{"fileName":"src/worker_test.go","operation":"edit","additions":0,"deletions":12,"diffStr":"- assert.Equal(t, 1, len(jobs))"}','run',8),
              ('fc_secret','turn',NULL,'file_change','completed','2025-04-01','{"fileName":"src/cfg.go","operation":"edit","diffStr":"API_KEY=demo12345"}','run',9),
              ('am1','turn',NULL,'assistant_message','completed','2025-04-01','{"phase":"final_answer","text":"All tests pass after fix."}','run',10),
              ('fs1','turn',NULL,'file_search','completed','2025-04-01','{"pattern":"ProcessJob"}','run',11);
        "#)?;
        Poll {
            action_project: Some(crate::project::key(&linked)?),
            ..Default::default()
        }
        .sync(&path, &mut history, 1, true)?;
        assert_eq!(check("SELECT count(*) FROM project_actions WHERE kind='file_change' AND file_name='src/worker_test.go' AND deletions=12 AND diff LIKE '%assert.Equal%'")?, 1);
        assert_eq!(check("SELECT count(*) FROM project_actions WHERE kind='file_change' AND diff='[REDACTED]'")?, 1);
        assert_eq!(check("SELECT count(*) FROM project_actions WHERE kind='assistant_message' AND phase='final_answer' AND message='All tests pass after fix.'")?, 1);
        assert_eq!(check("SELECT count(*) FROM project_actions WHERE kind='file_search' AND input='ProcessJob'")?, 1);
        assert!(check("SELECT count(*) FROM audit_fts WHERE audit_fts MATCH '\"ProcessJob\"'")? >= 1);
        // With capture off again, newly imported run scrubs all content and empties its FTS rows.
        Poll::default().sync(&path, &mut history, 1, true)?;
        assert_eq!(check("SELECT count(*) FROM project_actions WHERE diff IS NOT NULL OR file_name IS NOT NULL OR message IS NOT NULL")?, 0);
        assert_eq!(check("SELECT count(*) FROM audit_fts")?, 0);
        drop(reader);
        drop(other);
        drop(history);
        drop(src);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn captures_assistant_file_changes_and_indexes_fts_when_opted_in() -> Result<()> {
        let dir = test_dir("t3-audit-capture");
        let path = dir.join("test.sqlite");
        let src = Connection::open(&path)?;
        src.execute_batch(r#"
        CREATE TABLE orchestration_v2_projection_runs(run_id,thread_id,provider,status,ordinal,requested_at,completed_at,payload_json);
        CREATE TABLE orchestration_v2_projection_run_attempts(attempt_id,run_id,payload_json);
        CREATE TABLE orchestration_v2_projection_provider_turns(provider_turn_id,status,started_at,completed_at,payload_json,run_attempt_id);
        CREATE TABLE orchestration_v2_projection_turn_items(turn_item_id,provider_turn_id,parent_item_id,type,status,updated_at,payload_json,run_id,ordinal);
        INSERT INTO orchestration_v2_projection_runs VALUES('run','thread','codex','completed',1,'2025-04-01T00:00:00.000Z','2025-04-01T00:00:10.000Z','{"modelSelection":{"model":"gpt-5"}}');
        INSERT INTO orchestration_v2_projection_run_attempts VALUES('attempt','run','{}');
        INSERT INTO orchestration_v2_projection_provider_turns VALUES('turn','completed','2025-04-01T00:00:00Z','2025-04-01T00:00:10Z','{}','attempt');
        INSERT INTO orchestration_v2_projection_turn_items VALUES
          ('u1','turn',NULL,'user_message','completed','2025-04-01','{"text":"Fix duplicate job"}','run',1),
          ('r1','turn',NULL,'reasoning','completed','2025-04-01','{"text":"private reasoning never stored"}','run',2),
          ('fs1','turn',NULL,'file_search','completed','2025-04-01','{"pattern":"ProcessJob"}','run',3),
          ('fc1','turn',NULL,'file_change','completed','2025-04-01','{"fileName":"src/worker_test.go","operation":"edit","additions":0,"deletions":12,"diffStr":"- assert.Equal(t, 1, len(jobs))"}','run',4),
          ('fc_secret','turn',NULL,'file_change','completed','2025-04-01','{"fileName":"src/cfg.go","operation":"edit","diffStr":"API_KEY=demo12345"}','run',5),
          ('am1','turn',NULL,'assistant_message','completed','2025-04-01','{"phase":"final_answer","text":"All tests pass after fix."}','run',6);
        "#)?;
        let mut dest = Connection::open_in_memory()?;
        dest.execute_batch(&schema_sql())?;
        Poll {
            actions: true,
            ..Default::default()
        }
        .sync(&path, &mut dest, 1, true)?;
        let count = |c: &Connection, sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0));
        assert_eq!(count(&dest, "SELECT count(*) FROM spans WHERE attrs LIKE '%private reasoning%'")?, 0);
        assert_eq!(count(&dest, "SELECT count(*) FROM spans WHERE json_extract(attrs,'$.kind')='file_change' AND json_extract(attrs,'$.fileName')='src/worker_test.go' AND json_extract(attrs,'$.deletions')=12 AND json_extract(attrs,'$.diff') LIKE '%assert.Equal%'")?, 1);
        assert_eq!(count(&dest, "SELECT count(*) FROM spans WHERE json_extract(attrs,'$.kind')='file_change' AND json_extract(attrs,'$.diff')='[REDACTED]'")?, 1);
        assert_eq!(count(&dest, "SELECT count(*) FROM spans WHERE json_extract(attrs,'$.kind')='assistant_message' AND json_extract(attrs,'$.phase')='final_answer' AND json_extract(attrs,'$.text')='All tests pass after fix.'")?, 1);
        assert_eq!(count(&dest, "SELECT count(*) FROM spans WHERE json_extract(attrs,'$.kind')='file_search' AND json_extract(attrs,'$.input')='ProcessJob'")?, 1);
        assert!(count(&dest, "SELECT count(*) FROM audit_fts WHERE audit_fts MATCH '\"ProcessJob\"'")? >= 1);
        // With capture disabled, re-import removes captured fields and FTS rows.
        Poll::default().sync(&path, &mut dest, 1, true)?;
        assert_eq!(count(&dest, "SELECT count(*) FROM spans WHERE json_extract(attrs,'$.diff') IS NOT NULL OR json_extract(attrs,'$.text') IS NOT NULL OR json_extract(attrs,'$.fileName') IS NOT NULL")?, 0);
        assert_eq!(count(&dest, "SELECT count(*) FROM audit_fts")?, 0);
        drop(src);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn requests_and_subagents_keep_wait_decision_and_model_only() -> Result<()> {
        let dir = test_dir("t3-requests");
        let path = dir.join("test.sqlite");
        let src = Connection::open(&path)?;
        src.execute_batch(r#"
        CREATE TABLE orchestration_v2_projection_runs(run_id,thread_id,provider,status,ordinal,requested_at,completed_at,payload_json);
        CREATE TABLE orchestration_v2_projection_run_attempts(attempt_id,run_id,payload_json);
        CREATE TABLE orchestration_v2_projection_provider_turns(provider_turn_id,status,started_at,completed_at,payload_json,run_attempt_id);
        CREATE TABLE orchestration_v2_projection_turn_items(turn_item_id,provider_turn_id,parent_item_id,type,status,updated_at,payload_json,run_id,ordinal);
        CREATE TABLE orchestration_v2_projection_runtime_requests(runtime_request_id,thread_id,node_id,provider_turn_id,kind,status,created_at,resolved_at,payload_json);
        CREATE TABLE orchestration_v2_projection_subagents(subagent_id,origin,status,payload_json);
        INSERT INTO orchestration_v2_projection_runs VALUES
          ('run','thread','claudeAgent','completed',1,'2025-04-01T00:00:00.000Z','2025-04-01T00:10:00.000Z','{}'),
          ('other','thread2','codex','completed',1,'2025-04-01T00:00:00.000Z','2025-04-01T00:10:00.000Z','{}');
        INSERT INTO orchestration_v2_projection_run_attempts VALUES('attempt','run','{}'),('attempt2','other','{}');
        INSERT INTO orchestration_v2_projection_provider_turns VALUES
          ('turn','completed','2025-04-01T00:00:00Z','2025-04-01T00:10:00Z','{}','attempt'),
          ('turn2','completed','2025-04-01T00:00:00Z','2025-04-01T00:10:00Z','{}','attempt2');
        INSERT INTO orchestration_v2_projection_runtime_requests VALUES
          ('cmd','thread','n','turn','command','resolved','2025-04-01T00:01:00.000Z','2025-04-01T00:01:30.000Z','{"decision":"accept","feedback":"secret"}'),
          ('ask','thread','n','turn','user_input','resolved','2025-04-01T00:02:00.000Z','2025-04-01T00:05:00.000Z','{"answers":{"q":"secret"}}'),
          ('open','thread','n','turn','command','pending','2025-04-01T00:09:00.000Z',NULL,'{}'),
          ('elsewhere','thread2','n','turn2','command','resolved','2025-04-01T00:01:00.000Z','2025-04-01T00:01:01.000Z','{"decision":"decline"}');
        INSERT INTO orchestration_v2_projection_subagents VALUES
          ('node:delegated-task:command%3Amcp%3Aa1','app_owned','completed','{"model":"claude-opus-5-5","executedModel":"claude-sonnet-5-5","prompt":"secret"}'),
          ('sa2','provider_native','failed','{"model":"","modelSelection":{"model":"claude-haiku-5-5"},"result":"secret"}');
        INSERT INTO orchestration_v2_projection_turn_items VALUES
          ('sub1','turn',NULL,'subagent','completed','2025-04-01','{"subagentId":"node:delegated-task:command%3Amcp%3Aa1","prompt":"secret"}','run',1),
          ('sub2','turn',NULL,'subagent','failed','2025-04-01','{"subagentId":"sa2"}','run',2),
          ('sub3','turn',NULL,'subagent','completed','2025-04-01','{"subagentId":"missing"}','run',3);
        "#)?;
        let mut dest = Connection::open_in_memory()?;
        dest.execute_batch(&schema_sql())?;
        Poll::default().sync(&path, &mut dest, 1, true)?;
        let rows = |sql: &str| -> Result<Vec<String>> {
            let mut stmt = dest.prepare(sql)?;
            let out = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(out)
        };
        // Wait is the span duration. A pending request runs to the end of its run.
        assert_eq!(
            rows("SELECT json_extract(r.attrs,'$.kind')||'/'||coalesce(json_extract(r.attrs,'$.decision'),'-')||'/'||(r.end_ms-r.start_ms)||'/'||t.name
                  FROM spans r JOIN spans t ON t.span_id=r.parent_span_id
                  WHERE r.name='runtime_request' AND r.session_id='thread' ORDER BY r.start_ms")?,
            ["command/accept/30000/provider_turn", "user_input/-/180000/provider_turn", "command/-/60000/provider_turn"]
        );
        assert_eq!(
            rows("SELECT json_extract(attrs,'$.decision') FROM spans WHERE name='runtime_request' AND session_id='thread2'")?,
            ["decline"]
        );
        assert_eq!(
            rows("SELECT coalesce(json_extract(attrs,'$.subagentModel'),'-')||'/'||coalesce(json_extract(attrs,'$.subagentOrigin'),'-')||'/'||coalesce(json_extract(attrs,'$.subagentStatus'),'-')
                  FROM spans WHERE name='subagent' ORDER BY json_extract(attrs,'$.ordinal')")?,
            ["claude-sonnet-5-5/app_owned/completed", "claude-haiku-5-5/provider_native/failed", "-/-/-"]
        );
        assert!(rows("SELECT attrs FROM spans WHERE attrs LIKE '%secret%'")?.is_empty());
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

    #[test]
    fn iso_parser_matches_sqlite_unixepoch() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        for ts in [
            "2025-04-01",
            "2025-04-01T00:00:00Z",
            "2025-04-01T12:34:56.789Z",
            "2024-02-29T23:59:59.9994Z",
            "2024-02-29T23:59:59.9996Z",
            "2026-12-15 15:30:45.12+02:30",
            "2026-01-01T00:00:00-05:00",
        ] {
            let expected: i64 = conn.query_row(
                "SELECT CAST(round(unixepoch(?,'subsec')*1000) AS INTEGER)",
                [ts],
                |r| r.get(0),
            )?;
            assert_eq!(parse_iso_ms(ts), Some(expected), "{ts}");
        }
        assert_eq!(parse_iso_ms("not-a-timestamp"), None);
        Ok(())
    }
}

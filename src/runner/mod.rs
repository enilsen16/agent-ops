mod process;
mod prompts;
mod provider;
mod repo;
mod trials;

use agent_ops::eval::Suite;
use anyhow::{anyhow, ensure, Result};
use clap::{Args, Parser};
use provider::{add_usage, Mode};
use rayon::prelude::*;
use regex::RegexBuilder;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

#[derive(Parser)]
#[command(name = "agent-ops eval")]
enum Runner {
    /// Compare synthetic decisions across instruction variants.
    Experiment(Options),
    /// Grade isolated Go edits against hidden tests.
    Repo {
        #[command(flatten)]
        common: Options,
        #[command(flatten)]
        repo: RepoOptions,
    },
    /// Repeat a decision suite using trusted adapter executables.
    Trials(trials::Options),
}

#[derive(Args)]
struct Options {
    /// codex, claude or grok, optionally followed by :MODEL
    #[arg(long)]
    provider: Vec<String>,
    /// LABEL=PATH or LABEL=- for no guidance. Repeat a label to append files.
    #[arg(long)]
    variant: Vec<String>,
    #[arg(long)]
    suite: Option<PathBuf>,
    #[arg(long)]
    case: Vec<String>,
    #[arg(long,default_value_t=1,value_parser=clap::value_parser!(u64).range(1..=8))]
    jobs: u64,
    #[arg(long,default_value_t=1,value_parser=clap::value_parser!(u32).range(1..))]
    trials: u32,
    #[arg(long,default_value_t=90,value_parser=clap::value_parser!(u64).range(1..))]
    timeout: u64,
    /// Send selected prompts and guidance to providers. Default is preview only.
    #[arg(long)]
    run: bool,
}

#[derive(Args)]
struct RepoOptions {
    /// Explore a committed suite and iterate on a public reproduction.
    #[arg(long)]
    discover: bool,
    #[arg(long)]
    repo: Option<PathBuf>,
    #[arg(long)]
    rev: Option<String>,
    #[arg(long, default_value = "golang:1.27.3")]
    image: String,
    #[arg(long,default_value_t=60,value_parser=clap::value_parser!(u64).range(1..))]
    test_timeout: u64,
    /// Verify baselines without contacting providers.
    #[arg(long, conflicts_with = "run")]
    check: bool,
}

pub fn run(mode: &str, args: Vec<String>) -> Result<(Value, i32)> {
    match Runner::parse_from(
        ["agent-ops eval".into(), mode.into()]
            .into_iter()
            .chain(args),
    ) {
        Runner::Trials(opts) => trials::run(opts),
        Runner::Experiment(opts) => experiment(opts, None),
        Runner::Repo { common, repo } => experiment(common, Some(repo)),
    }
}

fn suite(path: Option<&Path>) -> Result<Suite> {
    Suite::load(path).map_err(|e| anyhow!("{e}"))
}

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

// Keep existing report fingerprints: sorted keys, spaced separators and ASCII escapes.
fn digest_json(value: &Value) -> String {
    use std::fmt::Write;
    let mut text = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for c in value.to_string().chars() {
        if c == '"' && !escaped {
            quoted = !quoted
        }
        escaped = c == '\\' && !escaped;
        if c >= '\u{7f}' {
            for unit in c.encode_utf16(&mut [0; 2]) {
                write!(text, "\\u{unit:04x}").unwrap()
            }
        } else {
            text.push(c);
            if !quoted && matches!(c, ',' | ':') {
                text.push(' ')
            }
        }
    }
    digest(&text)
}

fn variants(entries: &[String]) -> Result<Vec<(String, String)>> {
    let valid = RegexBuilder::new(r"^[A-Za-z0-9_.-]+$").unicode(false).build()?;
    let mut variants: Vec<(String, String)> = vec![];
    for entry in entries {
        let (label, path) = entry
            .split_once('=')
            .ok_or_else(|| anyhow!("expected LABEL=PATH"))?;
        ensure!(
            valid.is_match(label) && !path.is_empty(),
            "expected LABEL=PATH"
        );
        let mut text = String::new();
        if path != "-" {
            let meta = fs::metadata(path)?;
            ensure!(
                meta.is_file() && meta.len() <= 131072,
                "guidance must be a regular file up to 128 KiB"
            );
            text = fs::read_to_string(path)?
                .replace("\r\n", "\n")
                .replace('\r', "\n");
            ensure!(
                !text.trim().is_empty() && !text.contains('\0'),
                "invalid guidance text"
            );
        }
        if let Some((_, existing)) = variants.iter_mut().find(|(l, _)| l == label) {
            ensure!(
                !existing.is_empty() && !text.is_empty(),
                "empty variant must stand alone"
            );
            existing.push_str("\n\n");
            existing.push_str(&text);
        } else {
            variants.push((label.into(), text))
        }
    }
    if variants.is_empty() {
        variants.push(("empty".into(), String::new()))
    }
    Ok(variants)
}

struct Experiment {
    suite: Option<Suite>,
    cases: Vec<repo::Case>,
    prompts: BTreeMap<String, Value>,
    grader: Option<repo::Grader>,
    mode: Mode,
    timeout: u64,
}

impl Experiment {
    fn execute(
        &self,
        id: &str,
        provider: &str,
        (label, guide): &(String, String),
        trial: u32,
    ) -> Result<Value> {
        let start = Instant::now();
        let fixture = self
            .cases
            .iter()
            .find(|c| c.id == id)
            .zip(self.grader.as_ref());
        let reply = if self.mode == Mode::Discover {
            let (case, grader) = fixture.unwrap();
            case.discover(grader, provider, guide, self.timeout)?
        } else {
            provider::call(provider, guide, &self.prompts[id], self.timeout, self.mode)?
        };
        let mut row = json!({"provider":provider,"variant":label,"case":id,"trial":trial,"elapsed_ms":start.elapsed().as_millis(),"usage":reply.usage,"error":reply.error,"passed":null});
        if self.mode == Mode::Discover {
            row["steps"] = json!(reply.steps)
        }
        if let Some((case, grader)) = fixture {
            row["response_format"] = json!(reply.format);
            if reply.error.is_none() {
                let start = Instant::now();
                row["grade"] = case.score(&reply.action, grader)?;
                row["grading_ms"] = json!(start.elapsed().as_millis());
                row["passed"] = json!(row["grade"]["outcome"] == "pass");
            }
        } else if reply.error.is_none() {
            let mismatch = self
                .suite
                .as_ref()
                .unwrap()
                .mismatch(id, reply.action)
                .map_err(|e| anyhow!("{e}"))?;
            row["passed"] = json!(mismatch.is_none());
            if let Some(reason) = mismatch {
                row["mismatch"] = json!(reason)
            }
        }
        Ok(row)
    }
}

fn experiment(opts: Options, repo: Option<RepoOptions>) -> Result<(Value, i32)> {
    ensure!(
        repo.is_some() || !opts.variant.is_empty(),
        "expected --variant"
    );
    ensure!(
        !opts.provider.is_empty() || repo.is_some() && !opts.run,
        "expected --provider"
    );
    let provider = RegexBuilder::new(r"^(codex|claude|grok)(:[A-Za-z0-9._/-]+)?$").unicode(false).build()?;
    let mut seen = BTreeSet::new();
    ensure!(
        opts.provider
            .iter()
            .all(|p| provider.is_match(p) && seen.insert(p)),
        "expected distinct codex, claude or grok providers with optional :MODEL"
    );
    let variants = variants(&opts.variant)?;
    let mut plan = Experiment {
        suite: None,
        cases: vec![],
        prompts: BTreeMap::new(),
        grader: None,
        mode: Mode::Decision,
        timeout: opts.timeout,
    };
    let mut ids = vec![];
    let mut report = json!({"mode":if opts.run{"run"}else{"preview"},"providers":opts.provider,"baseline":variants[0].0,"trials":opts.trials});
    if let Some(r) = &repo {
        let (cases, commit) = repo::snapshot(r, opts.suite.as_deref())?;
        report["commit"] = json!(commit);
        plan.mode = if r.discover {
            Mode::Discover
        } else {
            Mode::Repo
        };
        for c in &cases {
            ids.push(c.id.clone());
            plan.prompts.insert(c.id.clone(), c.scenario(r.discover));
        }
        plan.cases = cases;
    } else {
        let suite = suite(opts.suite.as_deref())?;
        for c in suite.prompts()["cases"].as_array().unwrap() {
            let id = c["id"].as_str().unwrap().to_owned();
            ids.push(id.clone());
            plan.prompts.insert(id, c["prompt"].clone());
        }
        plan.suite = Some(suite);
    }
    if !opts.case.is_empty() {
        ids.clear();
        for id in opts.case {
            ensure!(plan.prompts.contains_key(&id), "unknown case ID");
            if !ids.contains(&id) {
                ids.push(id)
            }
        }
        plan.prompts.retain(|k, _| ids.contains(k));
        plan.cases.retain(|c| ids.contains(&c.id));
    }
    let mut arms = vec![];
    for (label, text) in &variants {
        report["variants"][label] = json!({"chars":text.chars().count(),"sha256":digest(text)});
    }
    for p in &opts.provider {
        for v in &variants {
            arms.push((p, v));
        }
    }
    let total = opts.trials as usize * arms.len() * ids.len();
    report["planned_calls"] = json!(total);
    report["cases"] = json!(ids);
    report["prompts_sha256"] = json!(digest_json(&json!(plan.prompts)));
    if let Some(r) = &repo {
        plan.grader = repo::prepare(r, &mut plan.cases, &mut report, opts.run)?;
    }
    if !opts.run {
        return Ok((report, 0));
    }
    // Validate every CLI before spending quota on the first trial.
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH").unwrap_or_default();
    for name in &opts.provider {
        let cli = name.split(':').next().unwrap();
        ensure!(
            std::env::split_paths(&path).any(|dir| dir
                .join(cli)
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)),
            "missing CLI for {name}"
        );
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(opts.jobs as usize)
        .build()?;
    let mut records = vec![];
    let completed = std::sync::atomic::AtomicUsize::new(0);
    for repeat in 0..opts.trials {
        let mut tasks = vec![];
        for (i, id) in ids.iter().enumerate() {
            let offset = (i + repeat as usize) % arms.len();
            for &(p, v) in arms[offset..].iter().chain(&arms[..offset]) {
                tasks.push((id, p, v))
            }
        }
        let rows: Result<Vec<_>> = pool.install(|| {
            tasks
                .par_iter()
                .map(|&(id, p, v)| {
                    let row = plan.execute(id, p, v, repeat + 1)?;
                    if opts.jobs > 1 {
                        let count =
                            completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                        eprintln!("Completed {count}/{total}");
                    }
                    Ok(row)
                })
                .collect()
        });
        records.extend(rows?);
    }
    if plan.mode == Mode::Discover {
        report["actual_calls"] = json!(records
            .iter()
            .map(|r| r["steps"].as_array().unwrap().len())
            .sum::<usize>());
    }
    let base = &variants[0].0;
    report["summary"] = json!(arms
        .iter()
        .map(|(p, v)| summary(&records, p, &v.0, base, repo.is_some()))
        .collect::<Vec<_>>());
    let code = if records.iter().any(|r| !r["error"].is_null()) {
        2
    } else if records
        .iter()
        .any(|r| r["passed"] == false && (variants.len() == 1 || r["variant"] != *base))
    {
        1
    } else {
        0
    };
    report["results"] = Value::Array(records);
    Ok((report, code))
}

fn summary(rows: &[Value], provider: &str, label: &str, baseline: &str, repo: bool) -> Value {
    let key = |r: &Value| {
        (
            r["trial"].as_u64().unwrap(),
            r["case"].as_str().unwrap().to_owned(),
        )
    };
    let base: BTreeMap<_, _> = rows
        .iter()
        .filter(|r| r["provider"] == provider && r["variant"] == baseline)
        .map(|r| (key(r), r["passed"].as_bool()))
        .collect();
    let mut result = json!({"provider":provider,"variant":label,"passed":0,"failed":0,"errors":0,"improvements":0,"regressions":0,"paired":0,"elapsed_ms":0,"reported_usage":{}});
    if repo {
        result["format_counts"] = json!({"strict":0,"fenced":0,"invalid":0});
        for metric in ["graded", "strict_passed", "code_passed"] {
            result[metric] = json!(0)
        }
    }
    fn increment(n: &mut Value) {
        *n = json!(n.as_u64().unwrap() + 1)
    }
    for row in rows
        .iter()
        .filter(|r| r["provider"] == provider && r["variant"] == label)
    {
        let passed = row["passed"].as_bool();
        increment(
            &mut result[match passed {
                Some(true) => "passed",
                Some(false) => "failed",
                None => "errors",
            }],
        );
        if let (Some(before), Some(after)) = (base[&key(row)], passed) {
            increment(&mut result["paired"]);
            if before != after {
                increment(&mut result[if after { "improvements" } else { "regressions" }])
            }
        }
        result["elapsed_ms"] =
            json!(result["elapsed_ms"].as_u64().unwrap() + row["elapsed_ms"].as_u64().unwrap());
        add_usage(&mut result["reported_usage"], &row["usage"]);
        if repo {
            if let Some(fmt) = row["response_format"].as_str() {
                increment(&mut result["format_counts"][fmt])
            }
            if !matches!(
                row["grade"]["outcome"].as_str(),
                None | Some("out_of_scope" | "no_change")
            ) {
                increment(&mut result["graded"]);
                if passed == Some(true) {
                    increment(&mut result["code_passed"]);
                    if row["response_format"] == "strict" {
                        increment(&mut result["strict_passed"])
                    }
                }
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn format_and_grade_counts_are_independent() {
        let rows=[("strict","test_failure"),("fenced","pass"),("strict","out_of_scope"),("invalid","")].into_iter().enumerate().map(|(i,(fmt,outcome))|{
            let mut row=json!({"provider":"codex","variant":"empty","case":"sum","trial":i,"elapsed_ms":0,"usage":{},"response_format":fmt});
            if !outcome.is_empty(){
                row["grade"]=json!({"outcome":outcome});
                row["passed"]=json!(outcome=="pass");
            }
            row
        }).collect::<Vec<_>>();
        let result = summary(&rows, "codex", "empty", "empty", true);
        assert_eq!(
            result["format_counts"],
            json!({"strict":2,"fenced":1,"invalid":1})
        );
        assert_eq!(result["graded"], 2);
        assert_eq!(result["code_passed"], 1);
        assert_eq!(result["strict_passed"], 0);
    }
}

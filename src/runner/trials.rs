use super::{process::invoke, suite};
use anyhow::{anyhow, Result};
use clap::Args;
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::PathBuf, process::Command};
use tempfile::tempdir;

#[derive(Args)]
pub struct Options {
    adapter: PathBuf,
    #[arg(long)]
    baseline: Option<PathBuf>,
    #[arg(long)]
    suite: Option<PathBuf>,
    #[arg(long,default_value_t=3,value_parser=clap::value_parser!(u32).range(1..))]
    trials: u32,
    #[arg(long,default_value_t=60,value_parser=clap::value_parser!(u64).range(1..))]
    timeout: u64,
}

pub fn run(opts: Options) -> Result<(Value, i32)> {
    let suite = suite(opts.suite.as_deref())?;
    let prompts = suite.prompts();
    let cases = prompts["cases"].as_array().unwrap();
    let mut adapters = vec![("candidate", opts.adapter.canonicalize()?)];
    if let Some(path) = opts.baseline {
        adapters.push(("baseline", path.canonicalize()?))
    }
    let mut scores = BTreeMap::new();
    let mut errors = BTreeMap::new();
    for (label, _) in &adapters {
        scores.insert(*label, BTreeMap::<&str, i64>::new());
        errors.insert(*label, 0_u64);
    }
    for _ in 0..opts.trials {
        for (label, path) in &adapters {
            for case in cases {
                let id = case["id"].as_str().unwrap();
                let count = scores.get_mut(label).unwrap().entry(id).or_default();
                let cwd = tempdir()?;
                let action = invoke(
                    Command::new(path).current_dir(cwd.path()),
                    &serde_json::to_vec(case)?,
                    opts.timeout,
                )?
                .filter(|o| o.status.success())
                .and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok())
                .filter(Value::is_object);
                if let Some(action) = action {
                    if suite
                        .mismatch(id, action)
                        .map_err(|e| anyhow!("{e}"))?
                        .is_none()
                    {
                        *count += 1
                    }
                } else {
                    *errors.get_mut(label).unwrap() += 1
                }
            }
        }
    }
    let mut result = json!({"trials_per_case":opts.trials,"passes":scores,"adapter_errors":errors});
    if let Some(base) = scores.get("baseline") {
        for (id, count) in &scores["candidate"] {
            result["change_in_passes"][*id] = json!(count - base[id]);
        }
    }
    let code = if errors.values().any(|n| *n > 0) {
        2
    } else {
        i32::from(
            scores["candidate"]
                .values()
                .any(|n| *n < i64::from(opts.trials)),
        )
    };
    Ok((result, code))
}

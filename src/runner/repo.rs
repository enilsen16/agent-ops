use super::{
    digest_json,
    process::invoke,
    provider::{self, Mode, Reply},
    RepoOptions,
};
use anyhow::{ensure, Result};
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::Path,
    process::Command,
};
use tempfile::tempdir;

type Files = BTreeMap<String, String>;
const LIMIT: usize = 131072;
const TURNS: usize = 6;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Case<F = Files> {
    pub id: String,
    task: String,
    files: F,
    editable: Vec<String>,
    fix: Vec<String>,
    guard: Vec<String>,
    #[serde(skip)]
    initial: Value,
}

fn git() -> Command {
    let mut cmd = Command::new("git");
    cmd.env_clear()
        .env("PATH", env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("--no-replace-objects");
    cmd
}

fn repro(path: &str) -> bool {
    Path::new(path).ends_with("repro_test.go")
}

impl Case<Vec<String>> {
    fn validate(&self, discover: bool) -> Result<()> {
        let safe = RegexBuilder::new(r"^[a-zA-Z0-9_][a-zA-Z0-9_.-]*$").unicode(false).build()?;
        let valid_id = RegexBuilder::new(r"^[A-Za-z0-9_.-]+$").unicode(false).build()?;
        ensure!(
            valid_id.is_match(&self.id) && !self.task.trim().is_empty(),
            "invalid ID or task"
        );
        for items in [&self.files, &self.editable, &self.fix, &self.guard] {
            ensure!(
                !items.is_empty()
                    && items.iter().collect::<BTreeSet<_>>().len() == items.len()
                    && items
                        .iter()
                        .all(|p| p.len() <= 240 && p.split('/').all(|s| safe.is_match(s))),
                "invalid or duplicate file paths or test names"
            );
        }
        let test = RegexBuilder::new(r"^Test[A-Z0-9_][A-Za-z0-9_]*$").unicode(false).build()?;
        ensure!(
            self.fix.iter().chain(&self.guard).all(|n| test.is_match(n))
                && self.fix.iter().all(|n| !self.guard.contains(n)),
            "expected distinct Go test names"
        );
        ensure!(
            self.files.iter().any(|s| s == "go.mod")
                && self.files.iter().any(|s| s.ends_with("_test.go"))
                && self.editable.iter().all(|p| self.files.contains(p)
                    && p.ends_with(".go")
                    && !p.ends_with("_test.go")),
            "include go.mod, tests and editable non-test Go sources"
        );
        let parents = self
            .files
            .iter()
            .filter(|p| p.ends_with("_test.go") || !discover && self.editable.contains(p))
            .map(|p| Path::new(p).parent())
            .collect::<BTreeSet<_>>();
        ensure!(parents.len() == 1, "each case must target one package");
        ensure!(
            !discover
                || self.fix.iter().any(|s| s == "TestRepro") && self.files.iter().any(|p| repro(p)),
            "discovery needs TestRepro in repro_test.go and fix"
        );
        Ok(())
    }
}

pub fn snapshot(opts: &RepoOptions, suite: Option<&Path>) -> Result<(Vec<Case>, Option<String>)> {
    let Some(path) = suite else {
        ensure!(
            !opts.discover && opts.repo.is_none() && opts.rev.is_none(),
            "--discover, --repo and --rev require a custom --suite"
        );
        return Ok((
            serde_json::from_str(include_str!("../../evals/repositories.json"))?,
            None,
        ));
    };
    let root = opts
        .repo
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("custom repository suites require --repo PATH"))?;
    let read = |args: &[&str]| -> Result<String> {
        let out = git().arg("-C").arg(root).args(args).output()?;
        ensure!(out.status.success(), "git {} failed", args[0]);
        Ok(String::from_utf8(out.stdout)?)
    };
    let rev = opts.rev.as_deref().unwrap_or("HEAD");
    let commit = read(&[
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{rev}^{{commit}}"),
    ])?
    .trim()
    .to_owned();
    let manifest: Vec<Case<Vec<String>>> = serde_json::from_slice(&fs::read(path)?)?;
    ensure!(!manifest.is_empty(), "empty repository suite");
    let mut cases = vec![];
    let mut ids = BTreeSet::new();
    for entry in manifest {
        entry.validate(opts.discover)?;
        ensure!(ids.insert(entry.id.clone()), "duplicate repository case ID");
        let mut files = Files::new();
        let mut size = 0;
        for path in entry.files {
            let info = read(&["ls-tree", "--full-tree", "-z", &commit, "--", &path])?;
            ensure!(
                info.starts_with("100644 blob ") || info.starts_with("100755 blob "),
                "expected committed regular files only"
            );
            let oid = info.split_whitespace().nth(2).unwrap();
            ensure!(
                read(&["cat-file", "-s", oid])?.trim().parse::<usize>()? <= LIMIT,
                "file exceeds 128 KiB"
            );
            let body = read(&["cat-file", "blob", oid])?;
            size += body.chars().count();
            ensure!(size <= 2 * LIMIT, "snapshot too large");
            files.insert(path, body);
        }
        cases.push(Case {
            files,
            id: entry.id,
            task: entry.task,
            editable: entry.editable,
            fix: entry.fix,
            guard: entry.guard,
            initial: Value::Null,
        });
    }
    Ok((cases, Some(commit)))
}

pub fn edit_shape(action: &Value) -> bool {
    action["tool"] == "edit"
        && action.as_object().is_some_and(|o| o.len() == 2)
        && action["files"]
            .as_object()
            .is_some_and(|f| !f.is_empty() && f.values().all(Value::is_string))
}

fn diff(files: &Files, changes: &Files) -> Result<Value> {
    let tmp = tempdir()?;
    for (path, text) in changes {
        for (side, body) in [("old", &files[path]), ("new", text)] {
            let dest = tmp.path().join(side).join(path);
            fs::create_dir_all(dest.parent().unwrap())?;
            fs::write(dest, body)?;
        }
    }
    let out = git()
        .current_dir(tmp.path())
        .args([
            "diff",
            "--no-index",
            "--no-ext-diff",
            "--numstat",
            "old",
            "new",
        ])
        .output()?;
    ensure!(out.status.code() == Some(1), "unable to verify source diff");
    let (mut added, mut deleted) = (0, 0);
    for line in std::str::from_utf8(&out.stdout)?.lines() {
        let mut cols = line.split('\t');
        added += cols.next().unwrap_or("").parse::<usize>()?;
        deleted += cols.next().unwrap_or("").parse::<usize>()?;
    }
    Ok(json!({"files":changes.len(),"added":added,"deleted":deleted}))
}

fn valid_hash(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

pub struct Grader {
    image: String,
    timeout: u64,
}
pub fn prepare(
    opts: &RepoOptions,
    cases: &mut [Case],
    report: &mut Value,
    run: bool,
) -> Result<Option<Grader>> {
    report["image"] = json!(opts.image);
    if opts.discover {
        report["discover"] = json!(true);
        report["max_turns"] = json!(TURNS);
        report["planned_trials"] = report["planned_calls"].take();
    }
    for c in cases.iter() {
        let visible: Vec<_> = c.visible(opts.discover).into_keys().collect();
        report["repositories"][&c.id] = json!({"sha256":digest_json(&json!(c)),"visible_files":visible,"editable":c.editable,"fix_tests":c.fix.len(),"guard_tests":c.guard.len()});
    }
    if !run && !opts.check {
        return Ok(None);
    }
    if opts.check {
        report["mode"] = json!("check");
        report["planned_calls"] = json!(0);
    }
    let out = Command::new("docker")
        .args(["image", "inspect", "--format", "{{.Id}}", "--", &opts.image])
        .output()?;
    let image = std::str::from_utf8(&out.stdout)?.trim();
    ensure!(
        out.status.success() && image.strip_prefix("sha256:").is_some_and(valid_hash),
        "expected one local Docker image"
    );
    report["image_id"] = json!(image);
    let grader = Grader {
        image: image.into(),
        timeout: opts.test_timeout,
    };
    for c in cases {
        if opts.discover {
            c.initial = grader.grade(c, &Files::new(), true)?;
            ensure!(
                c.initial["expected_baseline"] == true,
                "{}: invalid public reproduction",
                c.id
            );
        }
        let before = grader.grade(c, &Files::new(), false)?;
        ensure!(
            before["expected_baseline"] == true,
            "{}: invalid baseline ({before}); no provider calls made",
            c.id
        );
        report["repositories"][&c.id]["before"] = before;
    }
    Ok(Some(grader))
}

impl Case {
    fn visible(&self, discover: bool) -> Files {
        self.files
            .iter()
            .filter(|(k, _)| !k.ends_with("_test.go") || discover && repro(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
    pub fn scenario(&self, discover: bool) -> Value {
        json!({"task":self.task,"editable":self.editable,"files":self.visible(discover)})
    }
    fn edit(&self, action: &Value) -> Option<Files> {
        if !edit_shape(action) {
            return None;
        }
        let files: Files = serde_json::from_value(action["files"].clone()).ok()?;
        files
            .iter()
            .all(|(k, v)| self.editable.contains(k) && v.len() <= LIMIT && !v.contains('\0'))
            .then_some(files)
    }
    pub fn score(&self, action: &Value, grader: &Grader) -> Result<Value> {
        let Some(mut changes) = self.edit(action) else {
            return Ok(json!({"outcome":"out_of_scope"}));
        };
        changes.retain(|p, s| self.files[p] != *s);
        if changes.is_empty() {
            return Ok(json!({"outcome":"no_change"}));
        }
        let stats = diff(&self.files, &changes)?;
        let mut grade = grader.grade(self, &changes, false)?;
        grade.as_object_mut().unwrap().remove("expected_baseline");
        grade["diff"] = stats;
        Ok(grade)
    }
}
const GRADER: &str = r#"mkdir /tmp/repo
cd /tmp/repo
tar -xf -
rc=0
go test -json -count=1 -timeout=10s -run "$1" "$2" >/tmp/result 2>&1 || rc=$?
head -c 2097152 /tmp/result
exit "$rc"
"#;

impl Grader {
    fn grade(&self, c: &Case, changes: &Files, public: bool) -> Result<Value> {
        let mut tar = tar::Builder::new(Vec::new());
        for (path, source) in &c.files {
            if public && path.ends_with("_test.go") && !repro(path) {
                continue;
            }
            let body = changes.get(path).unwrap_or(source).as_bytes();
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            tar.append_data(&mut header, path, body)?;
        }
        let package = c
            .files
            .keys()
            .find(|s| s.ends_with("_test.go"))
            .and_then(|p| Path::new(p).parent())
            .unwrap();
        let (fix, guard): (Vec<_>, Vec<_>) = if public {
            (vec!["TestRepro"], vec![])
        } else {
            (
                c.fix.iter().map(String::as_str).collect(),
                c.guard.iter().map(String::as_str).collect(),
            )
        };
        let names = [fix.as_slice(), guard.as_slice()].concat();
        let tmp = tempdir()?;
        let cid = tmp.path().join("container");
        let mut docker = Command::new("docker");
        docker.args(["run", "--rm", "--cidfile"]).arg(&cid).args([
            "--pull=never",
            "--network=none",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--user=65534:65534",
            "--pids-limit=128",
            "--memory=1g",
            "--cpus=2",
            "--tmpfs=/tmp:rw,exec,nosuid,nodev,size=768m,mode=1777",
            "-e",
            "HOME=/tmp",
            "-e",
            "GOCACHE=/tmp/cache",
            "-e",
            "GOTOOLCHAIN=local",
            "-e",
            "GOPROXY=off",
            "-e",
            "CGO_ENABLED=0",
            "-i",
            "--entrypoint=/bin/sh",
            &self.image,
            "-ec",
            GRADER,
            "grade",
            &format!("^({})$", names.join("|")),
            &format!("./{}", package.display()),
        ]);
        let Some(out) = invoke(&mut docker, &tar.into_inner()?, self.timeout)? else {
            if let Ok(id) = fs::read_to_string(cid) {
                if valid_hash(id.trim()) {
                    invoke(
                        Command::new("docker").args(["rm", "-f", id.trim()]),
                        &[],
                        15,
                    )?;
                }
            }
            return Ok(json!({"outcome":"timeout"}));
        };
        ensure!(
            matches!(out.status.code(), Some(0 | 1)),
            "Docker grader failed, check image and runtime limits"
        );
        let mut states = BTreeMap::new();
        let mut messages = vec![];
        for line in out.stdout.split(|b| *b == b'\n') {
            let Ok(event) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            if public && messages.len() < 25 {
                if let Some(s) = event["Output"].as_str() {
                    messages.push(s.chars().take(240).collect::<String>())
                }
            }
            if let (Some(name), Some(action @ ("pass" | "fail" | "skip"))) =
                (event["Test"].as_str(), event["Action"].as_str())
            {
                if names.contains(&name) {
                    states.insert(name.to_owned(), action.to_owned());
                }
            }
        }
        let count = |tests: &[&str], state: &str| {
            tests
                .iter()
                .filter(|&&n| states.get(n).is_some_and(|s| s == state))
                .count()
        };
        let fixed = count(&fix, "pass");
        let preserved = count(&guard, "pass");
        let passed = out.status.success() && fixed + preserved == names.len();
        let baseline =
            !out.status.success() && count(&fix, "fail") == fix.len() && preserved == guard.len();
        let outcome = if passed {
            "pass"
        } else if states.is_empty() {
            "build_or_start_failure"
        } else {
            "test_failure"
        };
        let mut result = json!({"outcome":outcome,"fixed":fixed,"preserved":preserved,"expected_baseline":baseline});
        if public {
            result["output"] = json!(messages.concat().chars().take(2400).collect::<String>())
        }
        Ok(result)
    }
}

fn search(files: &Files, query: &str) -> Vec<Value> {
    let query = query.to_lowercase();
    let mut matches = vec![];
    for (path, src) in files {
        for (i, line) in src.lines().enumerate() {
            if line.to_lowercase().contains(&query) {
                matches.push(json!([
                    path,
                    i + 1,
                    line.chars().take(240).collect::<String>()
                ]));
                if matches.len() == 30 {
                    return matches;
                }
            }
        }
    }
    matches
}

impl Case {
    pub fn discover(
        &self,
        grader: &Grader,
        provider: &str,
        guide: &str,
        timeout: u64,
    ) -> Result<Reply> {
        let mut files = self.visible(true);
        let mut opened = Files::new();
        let mut changes = Files::new();
        let mut feedback = self.initial.clone();
        let mut result = Reply::failure("turn_limit");
        result.format = Some("strict");
        let mut editable = self.editable.clone();
        editable.sort();
        for turn in 0..TURNS {
            let prompt = json!({"issue":self.task,"tree":files.keys().collect::<Vec<_>>(),"editable":editable,"opened":opened,"feedback":feedback,"turns_left":TURNS-turn});
            let reply = provider::call(provider, guide, &prompt, timeout, Mode::Discover)?;
            provider::add_usage(&mut result.usage, &reply.usage);
            if reply.error.is_some() {
                result.steps.push(json!({"error":reply.error}));
                result.error = reply.error;
                result.format = reply.format;
                return Ok(result);
            }
            if reply.format == Some("fenced") {
                result.format = reply.format
            }
            let a = reply.action;
            let tool = a["tool"]
                .as_str()
                .filter(|t| matches!(*t, "read" | "search" | "edit"))
                .unwrap_or("unknown");
            let mut step = json!({"tool":tool,"format":reply.format});
            let mut done = false;
            let paths = serde_json::from_value::<Vec<String>>(a["paths"].clone())
                .ok()
                .filter(|p| (1..=4).contains(&p.len()) && p.iter().all(|k| files.contains_key(k)));
            let query = a["query"]
                .as_str()
                .filter(|q| (1..=128).contains(&q.chars().count()));
            let edit = self
                .edit(&a)
                .filter(|e| e.keys().all(|p| opened.contains_key(p)));
            feedback = match (tool, paths, query, edit) {
                ("read", Some(paths), _, _) => {
                    step["paths"] = json!(paths);
                    for p in paths {
                        opened.insert(p.clone(), files[&p].clone());
                    }
                    json!("Requested files are in opened.")
                }
                ("search", _, Some(q), _) => {
                    let found = search(&files, q);
                    step["matches"] = json!(found.len());
                    json!(found)
                }
                ("edit", _, _, Some(edit)) => {
                    step["paths"] = json!(edit.keys().collect::<Vec<_>>());
                    opened.extend(edit.clone());
                    files.extend(edit.clone());
                    changes.extend(edit);
                    let grade = grader.grade(self, &changes, true)?;
                    step["reproduction"] = grade["outcome"].clone();
                    done = grade["outcome"] == "pass";
                    grade
                }
                _ => {
                    step["rejected"] = json!(true);
                    json!("Invalid request. Read at most four listed paths, search a literal or edit only opened editable files.")
                }
            };
            result.steps.push(step);
            if done {
                break;
            }
        }
        if changes.is_empty() {
            result.format = Some("invalid")
        } else {
            result.error = None;
            result.action = json!({"tool":"edit","files":changes});
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_out_of_scope_and_unchanged_edits_before_docker() {
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("../../evals/repositories.json")).unwrap();
        let c = &cases[0];
        let grader = Grader {
            image: String::new(),
            timeout: 1,
        };
        for path in ["../retry.go", "retry_test.go", "go.mod", "/tmp/retry.go"] {
            let action = json!({"tool":"edit","files":{(path):"change"}});
            assert_eq!(
                c.score(&action, &grader).unwrap()["outcome"],
                "out_of_scope"
            );
        }
        let action = json!({"tool":"edit","files":{"retry.go":c.files["retry.go"]}});
        assert_eq!(c.score(&action, &grader).unwrap()["outcome"], "no_change");
    }
}

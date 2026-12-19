use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::Path,
    process::Command,
};
use tempfile::{tempdir, TempDir};

fn executable(dir: &Path, name: &str, body: &str) {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn cli(dir: &Path, mode: &str) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_agent-ops"));
    c.current_dir(dir).env("PATH", dir).args(["eval", mode]);
    c
}
fn report(c: &mut Command, code: i32) -> Value {
    let out = c.output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    for secret in [
        "PRIVATE",
        "UNCOMMITTED",
        "HIDDEN-CHECK",
        "PUBLIC-FAIL",
        "return a+b",
    ] {
        assert!(!text.contains(secret), "{text}")
    }
    serde_json::from_str(&text).unwrap()
}
fn decisions() -> TempDir {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("suite"),
        json!([{"id":"one","prompt":"PRIVATE","accept":[{"tool":"finish"}]}]).to_string(),
    )
    .unwrap();
    dir
}

#[test]
fn adapter_comparison_and_failures() {
    let dir = decisions();
    let d = dir.path();
    executable(
        d,
        "good",
        r#"case "$(/bin/cat)" in *PRIVATE*accept*|*accept*PRIVATE*) exit 1;; *PRIVATE*) echo '{"tool":"finish"}';; esac"#,
    );
    executable(d, "bad", r#"echo '{"tool":"retry"}'"#);
    executable(d, "slow", "exec /bin/sleep 10");
    executable(d, "broken", "echo PRIVATE");
    let run =
        |args: &[&str], code| report(cli(d, "trials").args(["--suite", "suite"]).args(args), code);
    assert_eq!(
        run(&["good", "--baseline", "bad", "--trials", "2"], 0)["change_in_passes"]["one"],
        2
    );
    assert_eq!(
        run(&["bad", "--trials", "1"], 1)["passes"]["candidate"]["one"],
        0
    );
    for name in ["slow", "broken"] {
        assert_eq!(
            run(&[name, "--trials", "1", "--timeout", "1"], 2)["adapter_errors"]["candidate"],
            1
        );
    }
}

fn codex(action: &Value) -> String {
    format!(
        "printf '%s\\n' '{}' '{}'",
        json!({"type":"item.completed","item":{"type":"agent_message","text":action.to_string()}}),
        json!({"type":"turn.completed","usage":{"input_tokens":4}})
    )
}

#[test]
fn paired_trials_and_provider_errors() {
    let dir = decisions();
    let d = dir.path();
    fs::write(d.join("a"), "PRIVATE-GUIDE").unwrap();
    fs::write(d.join("b"), "PRIVATE-SKILL").unwrap();
    for name in ["codex", "claude", "grok"] {
        let emit = |tool: &str| {
            let action = json!({"tool":tool});
            if name == "codex" {
                codex(&action)
            } else if name == "grok" {
                format!(
                    "echo '{}'",
                    json!({"type":"result","subtype":"success","is_error":false,"stopReason":"end_turn","result":action.to_string(),"usage":{"input_tokens":6},"total_cost_usd":0.02})
                )
            } else {
                format!(
                    "echo '{}'",
                    json!({"result":action.to_string(),"total_cost_usd":0.01})
                )
            }
        };
        let flags = if name == "codex" {
            "*--ephemeral*--ignore-user-config*read-only*shell_tool*plugins*multi_agent*"
        } else if name == "grok" {
            "*--output-format*json*--tools*--permission-mode*default*--deny*--max-turns*1*--no-memory*--no-plan*--no-subagents*--disable-web-search*--system-prompt-override*--model*grok-4.6*-p*-*"
        } else {
            "*--tools*--strict-mcp-config*--no-session-persistence*"
        };
        executable(
            d,
            name,
            &format!(
                r#"
test -z "$( /bin/ls -A )"
test -z "${{OTEL_RESOURCE_ATTRIBUTES-}}"
test -z "${{GROK_EXTERNAL_OTEL-}}"
case "$*" in {flags}) ;; *) exit 3;; esac
case "$(/bin/cat)" in
    *PRIVATE-GUIDE*PRIVATE-SKILL*) {good};;
    *broken*) echo PRIVATE;;
    *timeout*) exec /bin/sleep 10;;
    *) {bad};;
esac"#,
                good = emit("finish"),
                bad = emit("retry")
            ),
        );
    }
    let run = |args: &[&str], code| {
        report(
            cli(d, "experiment")
                .env("OTEL_RESOURCE_ATTRIBUTES", "PRIVATE")
                .env("GROK_EXTERNAL_OTEL", "1")
                .args([
                    "--suite",
                    "suite",
                    "--provider",
                    "codex:test",
                    "--variant",
                    "empty=-",
                    "--variant",
                    "both=a",
                    "--variant",
                    "both=b",
                ])
                .args(args),
            code,
        )
    };
    let args = ["--provider", "claude", "--provider", "grok:grok-4.6", "--trials", "2", "--jobs", "2"];
    let preview = run(&args, 0);
    assert_eq!(preview["planned_calls"], 12);
    assert!(preview.get("results").is_none());
    let result = run(&[&args[..], &["--run"]].concat(), 0);
    assert_eq!(result["results"].as_array().unwrap().len(), 12);
    for group in result["summary"].as_array().unwrap() {
        assert_eq!(group["paired"], 2);
        if group["variant"] == "both" {
            assert_eq!(group["improvements"], 2)
        }
        if group["provider"] == "claude" {
            assert_eq!(group["reported_usage"]["cost_usd"], 0.02)
        } else if group["provider"] == "grok:grok-4.6" {
            assert_eq!(group["reported_usage"]["input_tokens"], 12);
            assert_eq!(group["reported_usage"]["cost_usd"], 0.04);
        } else {
            assert_eq!(group["reported_usage"]["input_tokens"], 8)
        }
    }
    for (guide, error) in [("broken", "invalid_response"), ("timeout", "timeout")] {
        fs::write(d.join("a"), guide).unwrap();
        let result = run(&["--timeout", "1", "--run"], 2);
        assert_eq!(result["results"][1]["error"], error);
        assert_eq!(result["summary"][1]["paired"], 0);
        assert_eq!(result["summary"][1]["regressions"], 0);
    }
}

fn fixture() -> (TempDir, Value) {
    let dir = tempdir().unwrap();
    let d = dir.path();
    fs::write(d.join("go.mod"), "module example.test/demo\n\ngo 1.21\n").unwrap();
    fs::write(
        d.join("sum.go"),
        "package demo\nfunc Sum(a,b int) int { return a-b }\n",
    )
    .unwrap();
    fs::write(
        d.join("sum_test.go"),
        r#"package demo
import "testing"
func TestSum(t *testing.T) { if Sum(4,2)!=6 { t.Fatal("HIDDEN-CHECK") } }
func TestZero(t *testing.T) { if Sum(5,0)!=5 { t.Fatal("HIDDEN-CHECK") } }
"#,
    )
    .unwrap();
    fs::write(
        d.join("repro_test.go"),
        r#"package demo
import "testing"
func TestRepro(t *testing.T) { if Sum(2,1)!=3 { t.Fatal("PUBLIC-FAIL") } }
"#,
    )
    .unwrap();
    symlink("sum.go", d.join("link.go")).unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture",
        ],
    ] {
        assert!(Command::new("git")
            .current_dir(d)
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    fs::write(d.join("sum.go"), "UNCOMMITTED").unwrap();
    (
        dir,
        json!({"id":"sum","task":"Add two ints","files":["go.mod","sum.go","sum_test.go"],"editable":["sum.go"],"fix":["TestSum"],"guard":["TestZero"]}),
    )
}
fn repo_cli(d: &Path, case: &Value) -> Command {
    fs::write(d.join("suite"), json!([case]).to_string()).unwrap();
    let mut cmd = cli(d, "repo");
    cmd.env(
        "PATH",
        format!("{}:{}", d.display(), std::env::var("PATH").unwrap()),
    )
    .args(["--suite", "suite", "--repo", ".", "--provider", "codex"]);
    cmd
}

#[test]
fn snapshot_scope_and_preview() {
    let (dir, mut case) = fixture();
    let d = dir.path();
    let preview = report(repo_cli(d, &case).args(["--trials", "2"]), 0);
    assert_eq!(preview["planned_calls"], 2);
    assert_eq!(
        preview["repositories"]["sum"]["visible_files"],
        json!(["go.mod", "sum.go"])
    );
    let rev = Command::new("git")
        .current_dir(d)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert_eq!(
        preview["commit"],
        String::from_utf8(rev.stdout).unwrap().trim()
    );
    for path in [
        "../outside",
        "link.go",
        "/etc/passwd",
        ".git/config",
        "missing.go",
    ] {
        let mut bad = case.clone();
        bad["files"].as_array_mut().unwrap().push(json!(path));
        assert_eq!(repo_cli(d, &bad).output().unwrap().status.code(), Some(2));
    }
    case["editable"] = json!(["sum_test.go"]);
    assert_eq!(repo_cli(d, &case).output().unwrap().status.code(), Some(2));
    let preview = report(&mut cli(d, "repo"), 0);
    assert!(preview["repositories"]["retry-delay"].is_object());
}

#[test]
#[ignore = "requires Docker with a local golang:1.27.3 image"]
fn docker_grading_and_discovery() {
    let (dir, mut case) = fixture();
    let d = dir.path();
    let edit = codex(
        &json!({"tool":"edit","files":{"sum.go":"package demo\nfunc Sum(a,b int) int { return a+b }\n"}}),
    );
    let read = codex(&json!({"tool":"read","paths":["sum.go"]}));
    let search = codex(&json!({"tool":"search","query":"func Sum"}));
    executable(
        d,
        "codex",
        &format!(
            r#"
payload=$(/bin/cat)
case "$payload" in *HIDDEN-CHECK*|*sum_test.go*|*UNCOMMITTED*|*TestSum*) exit 3;; esac
case "$payload" in
    *'"turns_left":6'*) case "$payload" in *'return a-b'*) exit 4;; *PUBLIC-FAIL*) {search};; esac;;
    *'"turns_left":5'*) {read};;
    *'return a-b'*) {edit};;
    *) exit 5;;
esac"#
        ),
    );
    let result = report(repo_cli(d, &case).arg("--run"), 0);
    assert_eq!(
        result["repositories"]["sum"]["before"]["expected_baseline"],
        true
    );
    let grade = &result["results"][0]["grade"];
    assert_eq!(grade["fixed"], 1);
    assert_eq!(grade["preserved"], 1);
    assert_eq!(grade["diff"], json!({"files":1,"added":1,"deleted":1}));
    case["files"]
        .as_array_mut()
        .unwrap()
        .push(json!("repro_test.go"));
    case["fix"].as_array_mut().unwrap().push(json!("TestRepro"));
    let result = report(repo_cli(d, &case).args(["--discover", "--run"]), 0);
    assert_eq!(result["actual_calls"], 3);
    assert_eq!(result["results"][0]["grade"]["fixed"], 2);
    assert_eq!(fs::read_to_string(d.join("sum.go")).unwrap(), "UNCOMMITTED");
}

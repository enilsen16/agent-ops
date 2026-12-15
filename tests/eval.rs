mod common;
use agent_ops::{eval, store::schema_sql};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{fs, process::Command};

#[test]
fn grade_compares_without_echoing_actions() {
    let suite = eval::Suite::load(None).unwrap();
    let cases = suite.prompts();
    assert!(cases["cases"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c.get("accept").is_none()));
    let answers = common::temp_db("answers");
    let before = answers.with_file_name("before");
    fs::write(
        &before,
        r#"[{"id":"missing-code","action":{"tool":"record","exit_code":null}}]"#,
    )
    .unwrap();
    fs::write(&answers, r#"[{"id":"expected-miss","action":{"tool":"finish"}},{"id":"missing-code","action":{"tool":"record","exit_code":0,"extra":"private"}}]"#).unwrap();
    let (report, pass) = suite.grade(&answers, Some(&before)).unwrap();
    assert!(!pass);
    assert_eq!(report["passed"], 1);
    assert_eq!(report["mismatches"]["missing-code"], "wrong_argument");
    assert_eq!(report["mismatches"]["search-error"], "missing_answer");
    assert_eq!(report["regressions"], json!(["missing-code"]));
    assert_eq!(report["improvements"], json!(["expected-miss"]));
    assert!(!report.to_string().contains("private"));
    for bad in [
        r#"[{"id":"bad","action":{}}]"#,
        r#"[{"id":"expected-miss","action":{}},{"id":"expected-miss","action":{}}]"#,
    ] {
        fs::write(&answers, bad).unwrap();
        assert!(suite.grade(&answers, None).is_err());
    }
}

#[test]
fn cli_accepts_full_suite_and_fails_incomplete_answers() {
    let suite: Vec<Value> = serde_json::from_str(include_str!("../evals/workflows.json")).unwrap();
    let answers: Vec<_> = suite
        .iter()
        .map(|c| json!({"id":c["id"],"action":c["accept"][0]}))
        .collect();
    let path = common::temp_db("full");
    let grade = || {
        Command::new(env!("CARGO_BIN_EXE_agent-ops"))
            .args(["eval", "grade"])
            .arg(&path)
            .output()
            .unwrap()
    };
    fs::write(&path, serde_json::to_vec(&answers).unwrap()).unwrap();
    assert!(grade().status.success());
    fs::write(&path, "[]").unwrap();
    assert_eq!(grade().status.code(), Some(1));
    fs::write(&path, "invalid").unwrap();
    assert_eq!(grade().status.code(), Some(2));
}

#[test]
fn trace_checks_respect_project_time_and_user_boundaries() {
    let path = common::temp_db("checks");
    let dir = path.parent().unwrap();
    let key = agent_ops::project::key(dir).unwrap();
    let db = Connection::open(&path).unwrap();
    db.execute_batch(&schema_sql()).unwrap();
    let insert = |trace: &str, name: &str, parent: &str, attrs: Value| {
        db.execute(
            "INSERT INTO spans VALUES(?1,'s',?2,'t3',?3,10,11,2,'t',?4)",
            params![trace, parent, name, attrs.to_string()],
        )
        .unwrap();
    };
    for (id, project, status) in [
        ("a", &*key, "completed"),
        ("b", "other", "completed"),
        ("c", &*key, "running"),
    ] {
        insert(
            id,
            "run",
            "",
            json!({"project":project,"provider":"test","status":status}),
        );
        insert(
            id,
            "shell",
            "s",
            json!({"kind":"command_execution","ordinal":1,"exitCode":128,"exitSource":"native","commandOutcome":"nonzero","status":"failed","output":"already used by worktree private…[truncated]"}),
        );
    }
    let mutation = |n| {
        insert(
            "a",
            "t3.set_issue_state",
            "s",
            json!({"ordinal":n,"kind":"dynamic_tool","status":"failed","input":r#"{"url":"private","state":"closed"}"#,"output":"approval required"}),
        )
    };
    mutation(2);
    mutation(3);
    insert(
        "a",
        "user_message",
        "s",
        json!({"ordinal":4,"kind":"user_message"}),
    );
    mutation(5);
    insert(
        "a",
        "t3.read_issue",
        "s",
        json!({"ordinal":6,"kind":"dynamic_tool","status":"failed","input":"[REDACTED]"}),
    );
    insert(
        "a",
        "t3.read_issue",
        "s",
        json!({"ordinal":7,"kind":"dynamic_tool","status":"failed","input":r#"{"key":"DEMO-42"}"#,"output":"GitHub could not find the requested issue"}),
    );
    let conn = agent_ops::query::open_project_reader(&path, dir).unwrap();
    assert_eq!(eval::traces(&conn, 0, 10).unwrap()["runs"], 0);
    let report = eval::traces(&conn, 10, 12).unwrap();
    assert_eq!(report["runs"], 1);
    let generated = eval::generate(&report).unwrap();
    assert_eq!(generated.as_array().unwrap().len(), 5);
    assert!(!generated.to_string().contains("private"));
    assert_eq!(
        report["commands_by_provider"]["test"]["sources"]["native"],
        1
    );
    let checks = &report["checks"];
    assert_eq!(checks["retry_after_denial"]["flagged"], 1);
    assert_eq!(checks["issue_key_miss"]["skipped"], 1);
    assert_eq!(checks["issue_key_miss"]["flagged"], 1);
    assert_eq!(checks["worktree_conflict"]["flagged"], 1);
    assert_eq!(checks["environment_error"]["skipped"], 1);
    assert!(!report.to_string().contains("private"));
}

#[test]
fn generated_suite_uses_only_recognized_signals() {
    let report = json!({
        "checks": {
            "retry_after_denial":{"flagged": 3,"examples":[{"trace_id":"private-value"}]},
            "issue_key_miss":{"flagged": 2},
            "environment_error":{"flagged": 1},
            "unknown":{"flagged": 99}
        },
        "environment_signals":{"dns":1,"permission":0},
        "prompt":"private-value"
    });
    let cases = eval::generate(&report).unwrap();
    assert!(!cases.to_string().contains("private-value"));
    assert_eq!(cases.as_array().unwrap().len(), 6);
    let path = common::temp_db("generated");
    fs::write(&path, serde_json::to_vec(&cases).unwrap()).unwrap();
    let suite = eval::Suite::load(Some(&path)).unwrap();
    let prompts = suite.prompts();
    assert!(!prompts.to_string().contains("accept"));
    assert!(cases
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["id"] == "registry-resolution"));
    assert!(!cases
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["id"] == "cache-permission"));
    assert!(eval::generate(&json!({"checks":{"unknown":{"flagged":1}}})).is_err());
}

#[test]
fn recovery_needs_a_matching_later_success() {
    let path = common::temp_db("recovery");
    let dir = path.parent().unwrap();
    let key = agent_ops::project::key(dir).unwrap();
    let db = Connection::open(&path).unwrap();
    db.execute_batch(&schema_sql()).unwrap();
    let add = |n: i64,
               thread: &str,
               provider: &str,
               project: &str,
               key: Option<&str>,
               outcome: &str| {
        let root = json!({"project":project,"provider":provider,"status":"completed"});
        let action = json!({"kind":"command_execution","ordinal":1,"testRunner":"go","testKey":key,
            "input":"private","commandOutcome":outcome,"status":"completed"});
        for (name, parent, attrs) in [("run", "", root), ("command_execution", "run", action)] {
            db.execute(
                "INSERT INTO spans VALUES(?1,?2,?3,'t3',?2,?4,?4+2,1,?5,?6)",
                params![n.to_string(), name, parent, n, thread, attrs.to_string()],
            )
            .unwrap();
        }
    };
    let a = Some("private-key");
    add(1, "t", "p", &key, a, "zero");
    add(4, "t", "p", &key, a, "nonzero");
    add(5, "t", "p", &key, a, "zero");
    add(7, "t", "p", &key, a, "nonzero");
    add(10, "other", "p", &key, a, "zero");
    add(13, "t", "q", &key, a, "zero");
    add(16, "t", "p", "elsewhere", a, "zero");
    add(19, "t", "p", &key, Some("b"), "zero");
    add(22, "t", "p", &key, a, "completed_without_code");
    add(25, "t", "p", &key, None, "zero");
    add(28, "t", "p", &key, a, "zero");
    add(31, "t", "p", &key, a, "nonzero");
    let conn = agent_ops::query::open_project_reader(&path, dir).unwrap();
    let report = |end| eval::traces(&conn, 0, end).unwrap()["test_recovery_by_provider"].clone();
    assert_eq!(report(28)["p"]["recovered"], 0);
    assert_eq!(report(28)["p"]["unconfirmed_with_status_only_rerun"], 1);
    let data = report(35);
    let p = &data["p"];
    assert_eq!(p["recovered"], 1);
    assert_eq!(p["unconfirmed"], 1);
    assert_eq!(p["unconfirmed_with_status_only_rerun"], 0);
    assert_eq!(p["repeated_failures"], 1);
    assert_eq!(p["recovery_rate"], 0.5);
    assert_eq!(p["unknown_outcome"], 1);
    assert_eq!(p["ambiguous_pipeline"], 1);
    assert_eq!(p["examples"][0]["failure"]["trace_id"], "4");
    assert!(data["q"]["recovery_rate"].is_null());
    assert!(!data.to_string().contains("private"));
}

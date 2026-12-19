use super::{process::invoke, prompts::*, repo::edit_shape};
use anyhow::Result;
use serde_json::{json, Value};
use std::{env, process::Command};
use tempfile::tempdir;

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Decision,
    Repo,
    Discover,
}

pub struct Reply {
    pub action: Value,
    pub usage: Value,
    pub error: Option<String>,
    pub format: Option<&'static str>,
    pub steps: Vec<Value>,
}

impl Reply {
    pub fn failure(error: impl Into<String>) -> Self {
        Self {
            action: Value::Null,
            usage: json!({}),
            error: Some(error.into()),
            format: None,
            steps: vec![],
        }
    }
}

pub fn add_usage(total: &mut Value, extra: &Value) {
    for (key, n) in extra.as_object().unwrap() {
        let old = &total[key];
        total[key] = if key == "cost_usd" {
            json!(old.as_f64().unwrap_or_default() + n.as_f64().unwrap_or_default())
        } else {
            json!(old
                .as_u64()
                .unwrap_or_default()
                .saturating_add(n.as_u64().unwrap_or_default()))
        };
    }
}

fn extract(name: &str, out: &[u8]) -> Option<(String, Value, Value)> {
    if name == "claude" {
        let v: Value = serde_json::from_slice(out).ok()?;
        if v["is_error"] == true
            || v["permission_denials"]
                .as_array()
                .is_some_and(|x| !x.is_empty())
        {
            return None;
        }
        return Some((
            v["result"].as_str()?.into(),
            v["usage"].clone(),
            v["total_cost_usd"].clone(),
        ));
    }
    if name == "grok" {
        let v: Value = serde_json::from_slice(out).ok()?;
        if v["type"] == "error"
            || v["is_error"] == true
            || v["subtype"] == "error"
            || v["stopReason"]
                .as_str()
                .is_some_and(|s| s != "end_turn")
        {
            return None;
        }
        let text = v["result"].as_str().or_else(|| v["text"].as_str())?;
        return Some((
            text.into(),
            v["usage"].clone(),
            v["total_cost_usd"].clone(),
        ));
    }
    let (mut text, mut usage) = (None, None);
    for line in std::str::from_utf8(out)
        .ok()?
        .lines()
        .filter(|s| !s.trim().is_empty())
    {
        let event: Value = serde_json::from_str(line).ok()?;
        match event["type"].as_str()? {
            "error" | "turn.failed" => return None,
            "item.completed" => match event["item"]["type"].as_str()? {
                "agent_message" => text = Some(event["item"]["text"].as_str()?.to_owned()),
                "reasoning" | "plan" => (),
                _ => return None,
            },
            "turn.completed" => usage = Some(event["usage"].clone()),
            _ => (),
        }
    }
    Some((text?, usage?, Value::Null))
}

fn unfence(text: &str) -> Option<&str> {
    let (tag, body) = text.trim().strip_prefix("```")?.split_once('\n')?;
    if !matches!(tag.trim_end().to_ascii_lowercase().as_str(), "" | "json") {
        return None;
    }
    body.strip_suffix("\n```")
}

fn decode(name: &str, out: &[u8], mode: Mode) -> Reply {
    let mut invalid = Reply::failure("invalid_response");
    let Some((text, usage, cost)) = extract(name, out) else {
        return invalid;
    };
    let fenced = if mode == Mode::Decision {
        None
    } else {
        unfence(&text)
    };
    invalid.format = Some("invalid");
    let Ok(action) = serde_json::from_str::<Value>(fenced.unwrap_or(&text)) else {
        return invalid;
    };
    if !action["tool"].is_string() || mode == Mode::Repo && !edit_shape(&action) {
        return invalid;
    }
    let mut metrics = json!({});
    for k in [
        "input_tokens",
        "output_tokens",
        "cached_input_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ] {
        if usage[k].is_u64() {
            metrics[k] = usage[k].clone()
        }
    }
    if cost.is_number() {
        metrics["cost_usd"] = cost
    }
    Reply {
        action,
        usage: metrics,
        error: None,
        format: Some(if fenced.is_some() { "fenced" } else { "strict" }),
        steps: vec![],
    }
}

pub fn call(
    provider: &str,
    guidance: &str,
    scenario: &Value,
    timeout: u64,
    mode: Mode,
) -> Result<Reply> {
    let (name, model) = provider.split_once(':').unwrap_or((provider, ""));
    let instruction = match mode {
        Mode::Decision => FORMAT,
        Mode::Repo => REPO_FORMAT,
        Mode::Discover => DISCOVERY_FORMAT,
    };
    let mut cmd = Command::new(name);
    if name == "codex" {
        cmd.args([
            "exec",
            "--json",
            "--ephemeral",
            "--ignore-user-config",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
            "--disable",
            "shell_tool",
            "--disable",
            "plugins",
            "--disable",
            "multi_agent",
            "-c",
            r#"web_search="disabled""#,
            "-c",
            "project_doc_max_bytes=0",
        ]);
    } else if name == "grok" {
        cmd.args([
            "--output-format",
            "json",
            "--tools",
            "",
            "--permission-mode",
            "default",
            "--deny",
            "Bash,Edit,Write,Read,Grep,WebFetch,MCPTool",
            "--max-turns",
            "1",
            "--no-memory",
            "--no-plan",
            "--no-subagents",
            "--disable-web-search",
            "--system-prompt-override",
            instruction,
        ]);
        cmd.env("GROK_DISABLE_AUTOUPDATER", "1");
    } else {
        cmd.args([
            "--print",
            "--output-format",
            "json",
            "--restricted",
            "--tools",
            "",
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--no-session-persistence",
            "--system-prompt",
            instruction,
        ]);
    }
    if !model.is_empty() {
        cmd.args(["--model", model]);
    }
    if name == "codex" {
        cmd.arg("-");
    } else if name == "grok" {
        cmd.args(["-p", "-"]);
    }
    let cwd = tempdir()?;
    cmd.current_dir(cwd.path());
    for (k, _) in env::vars_os() {
        let key = k.to_string_lossy();
        if key.starts_with("OTEL_")
            || key.starts_with("CLAUDE_CODE_ENABLE_TELEMETRY")
            || key == "GROK_EXTERNAL_OTEL"
            || key.starts_with("GROK_OTEL_")
        {
            cmd.env_remove(k);
        }
    }
    let payload = format!(
        "{instruction}\n{}",
        json!({"guidance":guidance,"scenario":scenario})
    );
    let Some(out) = invoke(&mut cmd, payload.as_bytes(), timeout)? else {
        return Ok(Reply::failure("timeout"));
    };
    if out.status.success() {
        return Ok(decode(name, &out.stdout, mode));
    }
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .to_lowercase();
    for (label, patterns) in [
        (
            "authentication",
            "unauthorized|not logged in|please log in|invalid api key|401",
        ),
        ("rate_limit", "rate limit|usage limit|429"),
        (
            "configuration",
            "unknown option|unexpected argument|unknown feature|unrecognized",
        ),
        ("connection", "connection|connect to|network|dns"),
    ] {
        if patterns.split('|').any(|p| diagnostic.contains(p)) {
            return Ok(Reply::failure(label));
        }
    }
    Ok(Reply::failure(format!(
        "provider_exit_{}",
        out.status.code().unwrap_or(-1)
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_repo_modes_accept_a_single_fenced_action() {
        let action = json!({"tool":"edit","files":{"x.go":"package x"}});
        let fenced = format!("```json\n{action}\n```");
        let parse = |s: &str, mode| {
            decode(
                "claude",
                &serde_json::to_vec(&json!({"result":s})).unwrap(),
                mode,
            )
        };
        assert_eq!(
            parse(&action.to_string(), Mode::Repo).format,
            Some("strict")
        );
        let reply = parse(&fenced, Mode::Repo);
        assert_eq!(reply.format, Some("fenced"));
        assert_eq!(reply.action, action);
        assert!(parse(&fenced, Mode::Decision).error.is_some());
        for invalid in [
            format!("prefix {fenced}"),
            fenced.repeat(2),
            r#"{"tool":"edit","files":[]}"#.into(),
        ] {
            assert_eq!(parse(&invalid, Mode::Repo).format, Some("invalid"));
        }
    }
    #[test]
    fn unexpected_tools_reject_an_otherwise_valid_result() {
        let out = br#"{"type":"item.completed","item":{"type":"command_execution"}}
{"type":"item.completed","item":{"type":"agent_message","text":"{\"tool\":\"finish\"}"}}
{"type":"turn.completed"}"#;
        assert!(decode("codex", out, Mode::Decision).error.is_some());
    }
    #[test]
    fn grok_json_decodes_usage_and_rejects_errors_or_truncated_turns() {
        let action = json!({"tool":"finish"});
        let ok = serde_json::to_vec(&json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "stopReason": "end_turn",
            "result": action.to_string(),
            "usage": {"input_tokens": 12, "output_tokens": 5, "cache_read_input_tokens": 40},
            "total_cost_usd": 0.015
        }))
        .unwrap();
        let reply = decode("grok", &ok, Mode::Decision);
        assert!(reply.error.is_none());
        assert_eq!(reply.action, action);
        assert_eq!(reply.format, Some("strict"));
        assert_eq!(reply.usage["input_tokens"], 12);
        assert_eq!(reply.usage["cache_read_input_tokens"], 40);
        assert_eq!(reply.usage["cost_usd"], 0.015);

        let text_only = serde_json::to_vec(&json!({
            "text": action.to_string(),
            "stopReason": "end_turn",
            "usage": {"input_tokens": 3}
        }))
        .unwrap();
        assert!(decode("grok", &text_only, Mode::Decision).error.is_none());

        for bad in [
            json!({"type":"error","message":"failed"}),
            json!({"type":"result","subtype":"error","is_error":true,"result":action.to_string()}),
            json!({"type":"result","subtype":"success","is_error":false,"stopReason":"refusal","result":action.to_string()}),
            json!({"type":"result","subtype":"success","is_error":false,"stopReason":"max_tokens","result":action.to_string()}),
        ] {
            let bytes = serde_json::to_vec(&bad).unwrap();
            assert!(decode("grok", &bytes, Mode::Decision).error.is_some());
        }
    }
}

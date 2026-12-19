mod common;
use common::*;

use agent_ops::convert::{logs_to_events, logs_to_events_with, metrics_to_points, Privacy, IDENTITY_KEYS};
use agent_ops::launchd::{plist, LABEL};
use opentelemetry_proto::tonic::metrics::v1::AggregationTemporality;

fn identity_attrs() -> Vec<opentelemetry_proto::tonic::common::v1::KeyValue> {
    vec![
        s("user.email", "someone@example.com"),
        s("user.account_uuid", "acct-1"),
        s("organization.id", "org-1"),
        s("team.id", "team-1"),
        s("deployment.id", "dep-1"),
        s("user.id", "dev-1"),
    ]
}

#[test]
fn identity_attributes_are_dropped_by_default() {
    let mut rec = cc_api_request(1, "s1", "opus", 1, 1, 1, 0.1, 10.0);
    rec.attributes.extend(identity_attrs());
    let mut req = logs("claude-code", vec![rec]);
    req.resource_logs[0].resource.as_mut().unwrap().attributes.push(s("user.email", "someone@example.com"));
    let e = &logs_to_events(&req, 0)[0];
    for k in IDENTITY_KEYS {
        assert!(!e.attrs.contains_key(*k), "{k} kept");
    }
    assert_eq!(e.session_id.as_deref(), Some("s1"), "session id is not identity");
}

#[test]
fn prompt_and_tool_content_become_lengths() {
    let rec = record(1, "claude_code.user_prompt", vec![
        s("event.name", "user_prompt"),
        s("prompt", "fix the flaky test in billing"),
        s("tool_parameters", "{\"command\":\"rm -rf build\"}"),
        s("full_command", "cargo test --all"),
    ]);
    let e = &logs_to_events(&logs("claude-code", vec![rec]), 0)[0];
    assert!(!e.attrs.contains_key("prompt"));
    assert!(!e.attrs.contains_key("tool_parameters"));
    assert!(!e.attrs.contains_key("full_command"));
    assert_eq!(e.attrs.get("prompt_chars").and_then(|v| v.as_i64()), Some(29));
    assert_eq!(e.attrs.get("tool_parameters_chars").and_then(|v| v.as_i64()), Some(26));
    assert_eq!(e.attrs.get("full_command_chars").and_then(|v| v.as_i64()), Some(16));
}

#[test]
fn keep_flags_retain_identity_and_content() {
    let mut rec = record(1, "claude_code.user_prompt", vec![s("prompt", "hello")]);
    rec.attributes.extend(identity_attrs());
    let p = Privacy { keep_identity: true, keep_content: true };
    let e = &logs_to_events_with(&logs("claude-code", vec![rec]), 0, &p)[0];
    assert_eq!(e.attrs.get("prompt").unwrap(), "hello");
    assert_eq!(e.attrs.get("user.email").unwrap(), "someone@example.com");
}

#[test]
fn metric_labels_are_scrubbed_too() {
    let mut attrs = vec![s("session.id", "s1"), s("type", "output")];
    attrs.extend(identity_attrs());
    let req = metrics("claude-code", vec![sum_metric("claude_code.token.usage", AggregationTemporality::Delta, vec![sum_point(1, 0, 5.0, attrs)])]);
    let p = &metrics_to_points(&req).0[0];
    for k in IDENTITY_KEYS {
        assert!(!p.attrs.contains_key(*k), "{k} kept on metric");
    }
}

#[test]
fn launchd_plist_runs_serve_in_background_and_escapes_xml() {
    let xml = plist(std::path::Path::new("/opt/bin/agent-ops"), &["--db".into(), "/tmp/a&b <x>.db".into()], std::path::Path::new("/tmp/agent-ops.log"));
    assert!(xml.contains(&format!("<string>{LABEL}</string>")));
    assert!(xml.contains("<string>/opt/bin/agent-ops</string>\n    <string>serve</string>"));
    assert!(xml.contains("<string>/tmp/a&amp;b &lt;x&gt;.db</string>"));
    assert!(xml.contains("<key>ProcessType</key>\n  <string>Background</string>"));
    assert!(xml.contains("<key>RunAtLoad</key>\n  <true/>"));
    // Restart after a non-zero exit; ThrottleInterval spaces out restarts if startup keeps failing.
    assert!(xml.contains("<key>SuccessfulExit</key>\n    <false/>"));
    let path = std::env::temp_dir().join(format!("agent-ops-plist-{}.plist", std::process::id()));
    std::fs::write(&path, &xml).unwrap();
    if std::path::Path::new("/usr/bin/plutil").exists() {
        let out = std::process::Command::new("/usr/bin/plutil").arg("-lint").arg(&path).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    }
}

#[test]
fn content_opt_in_does_not_disable_redaction() {
    let rec = record(1, "Bearer example123", vec![
        s("http.request.header.authorization", "example"),
        s("prompt", "curl -u alice:example https://example.invalid"),
        s("tool_input", "go test ./pkg"),
    ]);
    let privacy = Privacy { keep_identity: true, keep_content: true };
    let e = &logs_to_events_with(&logs("local", vec![rec]), 0, &privacy)[0];
    assert_eq!(e.event_name, "[REDACTED]");
    assert_eq!(e.attrs["http.request.header.authorization"], "[REDACTED]");
    assert_eq!(e.attrs["prompt"], "[REDACTED]");
    assert_eq!(e.attrs["tool_input"], "go test ./pkg");
}

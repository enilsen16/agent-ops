//! Drop the whole affected field. Matching only a value can leave part of
//! a multiline key, quoted password or escaped credential in a tool result.
use regex::bytes::{Regex, RegexBuilder};
use rusqlite::{params, Connection};
use serde_json::Value;
use std::sync::LazyLock;

pub const MASK: &str = "[REDACTED]";

const KEY: &str = r"(?:[a-z0-9_.-]+[_.-])?(?:api[_.-]?key|access[_.-]?key(?:[_.-]?id)?|secret(?:[_.-]?access[_.-]?key)?|client[_.-]?secret|private[_.-]?key|password|passwd|pwd|passphrase|token|access[_.-]?token|refresh[_.-]?token|id[_.-]?token|auth[_.-]?token|auth|authorization|cookie|set-cookie|credentials?|signature)";
static SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(&format!("^{KEY}$"))
        .unicode(false)
        .case_insensitive(true)
        .dfa_size_limit(16 * 1024)
        .build()
        .unwrap()
});
static CONTENT: LazyLock<Regex> = LazyLock::new(|| {
    let patterns = [
        r#"(?i)\b@KEY@[\\'"]*\s*(?:[:=]|%3d)"#,
        r#"(?i)--@KEY@(?:\s+|=)"#,
        r"(?i)\b(?:bearer|basic)\s+[a-z0-9_./+=-]{6,}",
        r"(?i)\b(?:password|passphrase|api[ _-]?key|secret|access[ _-]?token)\s+is\s+",
        r#"(?i)(?:^|\s)(?:-u|--user)\s+['"]?[^:\s]+:\S+"#,
        r"(?i)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
        r#"(?i)[a-z][a-z0-9+.-]*://[^\s/@'"]+@"#,
        r"(?i)\b(?:gh[pousr]_|github_pat_|glpat-|xox[baprs]-|sk-(?:proj-|ant-)?|[rs]k_(?:live|test)_|AIza|ya29\.)[a-z0-9_.-]{12,}",
        r"\bxai-[A-Za-z0-9]{32,}\b",
        r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b",
        r"\beyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+",
        r"(?i)https://hooks\.slack\.com/services/",
    ];
    RegexBuilder::new(&patterns.join("|").replace("@KEY@", KEY))
        .unicode(false)
        .dfa_size_limit(64 * 1024)
        .build()
        .unwrap()
});

pub fn sensitive(key: &str) -> bool {
    SENSITIVE.is_match(key.as_bytes())
}

pub fn clean(s: &str) -> &str {
    if CONTENT.is_match(s.as_bytes()) {
        MASK
    } else {
        s
    }
}

// Cover action rows left behind by an older daemon, even when the original
// thread was deleted or is no longer included in the import.
pub fn migrate(conn: &mut Connection) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key='action_redaction_v1')",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(());
    }
    {
        let mut rows = tx.prepare("SELECT rowid,attrs FROM spans WHERE service='t3' AND
            (json_type(attrs,'$.input') IS NOT NULL OR json_type(attrs,'$.output') IS NOT NULL OR json_type(attrs,'$.text') IS NOT NULL)")?;
        let mut update = tx.prepare("UPDATE spans SET attrs=? WHERE rowid=?")?;
        let mut cursor = rows.query([])?;
        while let Some(row) = cursor.next()? {
            let raw: String = row.get(1)?;
            let mut attrs: Value = serde_json::from_str(&raw).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    1,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?;
            let mut changed = false;
            for key in ["input", "output", "text", "diff", "fileName"] {
                if attrs[key].as_str().is_some_and(|s| clean(s) != s) {
                    attrs[key] = Value::String(MASK.into());
                    changed = true;
                }
            }
            if changed {
                update.execute(params![attrs.to_string(), row.get::<_, i64>(0)?])?;
            }
        }
    }
    tx.execute("INSERT INTO meta VALUES('action_redaction_v1','done')", [])?;
    tx.commit()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detects_common_formats_without_masking_usage() {
        for s in [
            "export MY_API_KEY='demo value'",
            "Authorization: Basic dGVzdDph",
            "curl --password demo",
            "https://user:demo@example.invalid",
            "postgres://user:demo@localhost/db",
            "ghp_0123456789abcdef",
            "-----BEGIN OPENSSH PRIVATE KEY-----\nexample",
            r#"{"nested":{"clientSecret":"demo"}}"#,
            r#"{"text":"{\"access_token\":\"demo\"}"}"#,
            "Set-Cookie: sid=example",
            "AWS_SECRET_ACCESS_KEY=demo",
            "sk-proj-0123456789abcdef",
            "xai-0123456789abcdef0123456789abcdef",
            "Bearer sample123",
        ] {
            assert_eq!(clean(s), MASK);
        }
        for s in [
            "go test ./pkg",
            "input_tokens=123",
            "token_count: 123",
            "xai-grok-telemetry",
            "go test ./internal/examples/ -short",
        ] {
            assert_eq!(clean(s), s);
        }
    }

    #[test]
    fn migrates_only_sensitive_fields_and_can_restart() {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch(&crate::store::schema_sql()).unwrap();
        c.execute(
            "INSERT INTO spans VALUES('t','s','','t3','cmd',1,2,1,NULL,?)",
            [r#"{"input":"printenv","output":"PASSWORD=demo","text":"--token demo"}"#],
        )
        .unwrap();
        migrate(&mut c).unwrap();
        migrate(&mut c).unwrap();
        let raw: String = c
            .query_row("SELECT attrs FROM spans", [], |r| r.get(0))
            .unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["input"], "printenv");
        assert_eq!(v["output"], MASK);
        assert_eq!(v["text"], MASK);
    }
}

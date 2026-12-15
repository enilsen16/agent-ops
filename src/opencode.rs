//! OpenCode v2 local import. Only project usage fields, never message or tool content.
use crate::model::Event;
use rusqlite::{Connection, OpenFlags, Result};
use std::path::Path;

pub(crate) fn collect(path: &Path, cutoff: i64) -> Result<Vec<(String, Event)>> {
    let src = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    src.execute_batch(
        "PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; PRAGMA mmap_size=0; PRAGMA temp_store=FILE; PRAGMA cache_size=-512;",
    )?;
    let mut records = Vec::new();
    let mut messages = src.prepare(
        "SELECT id,session_id,json_extract(data,'$.model.id'),json_extract(data,'$.time.completed'),
                json_extract(data,'$.tokens.input'),json_extract(data,'$.tokens.output'),
                json_extract(data,'$.tokens.cache.read'),json_extract(data,'$.tokens.cache.write'),
                json_extract(data,'$.cost'),time_created,json_extract(data,'$.error') IS NOT NULL
         FROM session_message WHERE time_created >= ? AND type='assistant'
           AND json_type(data,'$.time.completed')='integer'",
    )?;
    let mut rows = messages.query([cutoff])?;
    while let Some(r) = rows.next()? {
        let ts_ms: i64 = r.get(3)?;
        let failed: bool = r.get(10)?;
        records.push((
            format!("message:{}", r.get::<_, String>(0)?),
            Event {
                service: "opencode".into(),
                event_name: if failed { "api_error" } else { "api_request" }.into(),
                ts_ms,
                session_id: r.get(1)?,
                model: r.get(2)?,
                input_tokens: r.get(4)?,
                output_tokens: r.get(5)?,
                cache_read_tokens: r.get(6)?,
                cache_creation_tokens: r.get(7)?,
                cost_usd: r.get(8)?,
                duration_ms: Some(ts_ms.saturating_sub(r.get(9)?).max(0) as f64),
                ..Default::default()
            },
        ));
    }
    let mut parts = src.prepare(
        "SELECT p.message_id,p.ordinal,p.session_id,json_extract(p.data,'$.name'),
                json_extract(p.data,'$.state.status'),coalesce(json_extract(p.data,'$.time.completed'),p.time_updated)
         FROM session_message m JOIN session_part p ON p.message_id=m.id AND p.session_id=m.session_id
         WHERE m.time_created >= ? AND m.type='assistant' AND p.type='tool'
           AND json_extract(p.data,'$.state.status') IN ('completed','error')",
    )?;
    let mut rows = parts.query([cutoff])?;
    while let Some(r) = rows.next()? {
        records.push((
            format!("tool:{}:{}", r.get::<_, String>(0)?, r.get::<_, i64>(1)?),
            Event {
                service: "opencode".into(),
                event_name: "tool_result".into(),
                ts_ms: r.get(5)?,
                session_id: r.get(2)?,
                tool_name: r.get(3)?,
                success: Some(r.get::<_, String>(4)? == "completed"),
                ..Default::default()
            },
        ));
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::import_opencode_conn;

    #[test]
    fn completed_usage_replays_once_and_supersedes_only_matching_turns() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "opencode-{}-{}.db",
            std::process::id(),
            crate::now_ms()
        ));
        let src = Connection::open(&path)?;
        src.execute_batch(r#"
            CREATE TABLE session_message(id,session_id,type,time_created,data);
            CREATE TABLE session_part(message_id,session_id,ordinal,type,time_updated,data);
            INSERT INTO session_message VALUES
              ('m','ses_1','assistant',60000,'{"time":{"completed":61000},"model":{"id":"test"},"tokens":{"input":10,"output":7,"cache":{"read":2,"write":1}},"cost":0.3,"content":"private"}'),
              ('old','ses_1','assistant',59999,'{"time":{"completed":59999}}'),
              ('pending','ses_1','assistant',60005,'{"tokens":{"output":99}}');
            INSERT INTO session_part VALUES
              ('m','ses_1',0,'tool',60500,'{"name":"shell","state":{"status":"error","input":"private"}}'),
              ('m','ses_1',1,'tool',60501,'{"name":"shell","state":{"status":"running"}}');
        "#)?;
        let mut dest = Connection::open_in_memory()?;
        dest.execute_batch(&crate::store::schema_sql())?;
        dest.execute_batch(r#"
            INSERT INTO spans VALUES
              ('one','s','','t3','provider_turn',60000,61000,1,'thread','{"nativeSession":"ses_1","outputTokens":5,"toolCounts":{"shell":[1,0]}}'),
              ('two','s','','t3','provider_turn',61001,62000,1,'thread','{"nativeSession":"ses_1","outputTokens":3}'),
              ('three','s','','t3','provider_turn',60000,61000,1,'other','{"outputTokens":2}');
        "#)?;
        for _ in 0..2 {
            let records = collect(&path, 60000)?;
            import_opencode_conn(&mut dest, &records)?;
            let count = |sql| dest.query_row(sql, [], |r| r.get::<_, i64>(0));
            assert_eq!(count("SELECT count(*) FROM events")?, 2);
            assert_eq!(
                count("SELECT count(*) FROM events WHERE attrs LIKE '%private%'")?,
                0
            );
            assert_eq!(
                count("SELECT sum(output_tokens) FROM overview_api_minute")?,
                12
            );
            assert_eq!(count("SELECT sum(calls) FROM overview_tool_minute")?, 1);
            assert_eq!(count("SELECT sum(failures) FROM overview_tool_minute")?, 1);
            assert_eq!(count("SELECT sum(requests) FROM api_hour WHERE model='test' AND cache_read_tokens=2 AND cost_usd=0.3")?,1);
        }
        drop(src);
        std::fs::remove_file(path).unwrap();
        Ok(())
    }
}

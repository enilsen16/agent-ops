CREATE TABLE IF NOT EXISTS opencode_seen (
  source_key TEXT PRIMARY KEY, ts_ms INTEGER NOT NULL
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS t3_turns ON spans(end_ms)
  WHERE service='t3' AND name='provider_turn';
CREATE INDEX IF NOT EXISTS t3_requests ON spans(start_ms)
  WHERE service='t3' AND name='runtime_request';
CREATE INDEX IF NOT EXISTS t3_subagents ON spans(start_ms)
  WHERE service='t3' AND name='subagent';

DROP VIEW IF EXISTS overview_tool_minute;
DROP VIEW IF EXISTS overview_api_minute;
DROP VIEW IF EXISTS overview_turns;

-- Snapshots are replaced on refresh. Match direct events at millisecond precision
-- so a second turn in the same minute can still supply its own fallback.
CREATE VIEW overview_turns AS
SELECT (end_ms / 60000) * 60000 AS bucket_ms, start_ms, end_ms, attrs,
       coalesce(json_extract(attrs,'$.nativeSession'),session_id) AS session_id,
       CASE json_extract(attrs,'$.provider')
         WHEN 'claudeAgent' THEN 'claude-code'
         WHEN 'codex' THEN 'codex'
         WHEN 'cursor' THEN 'cursor'
         WHEN 'grok' THEN 'grok'
         WHEN 'grokBuild' THEN 'grok'
         WHEN 'grokCode' THEN 'grok'
         WHEN 'grokAgent' THEN 'grok'
         WHEN 'grok-cli' THEN 'grok'
         WHEN 'opencode' THEN 'opencode'
         ELSE coalesce(json_extract(attrs,'$.provider'), 't3')
       END AS agent
FROM spans WHERE service='t3' AND name='provider_turn';

CREATE VIEW overview_api_minute AS
SELECT bucket_ms,
       CASE service
         WHEN 'codex-app-server' THEN 'codex'
         WHEN 'codex_cli_rs' THEN 'codex'
         WHEN 'grok-cli' THEN 'grok'
         ELSE service
       END AS service,
       session_id, model, requests, errors,
       input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
       cost_usd, duration_ms_sum
FROM api_minute
UNION ALL
SELECT bucket_ms, agent, session_id, coalesce(json_extract(attrs,'$.model'),'(unknown)'),
       0, 0,
       max(0, coalesce(json_extract(attrs,'$.inputTokens'),0)
              - coalesce(json_extract(attrs,'$.cachedInputTokens'),0)
              - coalesce(json_extract(attrs,'$.cacheCreationTokens'),0)),
       coalesce(json_extract(attrs,'$.outputTokens'),0),
       coalesce(json_extract(attrs,'$.cachedInputTokens'),0),
       coalesce(json_extract(attrs,'$.cacheCreationTokens'),0),
       0.0, 0.0
FROM overview_turns t
WHERE (json_extract(attrs,'$.inputTokens') IS NOT NULL OR json_extract(attrs,'$.outputTokens') IS NOT NULL)
AND NOT EXISTS (
  SELECT 1 FROM events e WHERE e.session_id=t.session_id AND e.ts_ms BETWEEN t.start_ms AND t.end_ms
    AND (e.input_tokens IS NOT NULL OR e.output_tokens IS NOT NULL)
);

CREATE VIEW overview_tool_minute AS
SELECT bucket_ms,
       CASE service
         WHEN 'codex-app-server' THEN 'codex'
         WHEN 'codex_cli_rs' THEN 'codex'
         WHEN 'grok-cli' THEN 'grok'
         ELSE service
       END AS service,
       session_id, tool_name, calls, failures, duration_ms_sum
FROM tool_minute
UNION ALL
SELECT bucket_ms, agent, session_id, j.key, json_extract(j.value,'$[0]'), json_extract(j.value,'$[1]'), 0.0
FROM overview_turns t, json_each(t.attrs,'$.toolCounts') j
WHERE NOT EXISTS (
  SELECT 1 FROM events e WHERE e.session_id=t.session_id AND e.ts_ms BETWEEN t.start_ms AND t.end_ms
    AND e.event_name='tool_result'
);

# agent-ops

agent-ops is a local OpenTelemetry store for coding agents. It is one binary, and it keeps all data on this machine.

- It receives OTLP logs, metrics and traces over gRPC (`127.0.0.1:4317`) and HTTP/protobuf (`127.0.0.1:4318`).
- It writes the data to one SQLite file and keeps per-minute and per-hour summary tables up to date on each write.
- It serves dashboards at `http://127.0.0.1:4319`. A dashboard is a YAML file of SQL panels.
- Agents and people query the same data with read-only SQL: `agent-ops sql "..."`.

It binds only loopback addresses unless you give `--allow-remote`. It sends nothing out.

## Privacy

Agents read this data with SQL, and SQL results go into the model's context. So agent-ops removes some data when it arrives:

- It drops identity attributes: `user.email`, `user.account_uuid`, `user.id`, `organization.id` and similar.
- It replaces prompt and tool text (`prompt`, `tool_parameters`, `tool_input`, raw API bodies) with its length, as `<key>_chars`.

`serve --keep-identity` and `serve --keep-content` keep these values. Other string attributes are cut at 4096 characters.

## Start

```bash
cargo build --release            # with mise: mise x rust@stable -- cargo build --release
target/release/agent-ops serve
```

To run it at login and restart it after a crash, install it as a launchd agent. Copy the binary to a stable path first:

```bash
cp target/release/agent-ops ~/.local/bin/
~/.local/bin/agent-ops install            # serve flags after `install` go into the service
~/.local/bin/agent-ops uninstall
```

Logs go to `~/Library/Logs/agent-ops.log`. `install` again replaces the service and its flags.

Send Claude Code telemetry to it. `agent-ops env` prints these lines:

```bash
export CLAUDE_CODE_ENABLE_TELEMETRY=1
export OTEL_METRICS_EXPORTER=otlp
export OTEL_LOGS_EXPORTER=otlp
export OTEL_EXPORTER_OTLP_PROTOCOL=grpc
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4317
export OTEL_METRIC_EXPORT_INTERVAL=10000
export OTEL_LOGS_EXPORT_INTERVAL=5000
```

For Codex, set its `[otel]` exporter to OTLP gRPC at `http://127.0.0.1:4317` (see the Codex config reference). Codex fields map to the same columns as the Claude Code fields:

- `conversation.id` is `session_id`, and the `event.name` attribute is the event name.
- On `sse_event`, `input_token_count` includes cached tokens, so `input_tokens` stores it minus `cached_token_count`, as Claude Code does. `cache_write_token_count` is `cache_creation_tokens`.
- `turn_cost` (`usage.estimated_usd`) is `cost_usd`.
- `websocket_request` counts as a request. A request with `error.message` or an HTTP status of 400 or more also counts as an error.

## Data

| Table | Contents | Kept (default) |
|---|---|---|
| `events` | One row per log event. Typed columns: `ts_ms`, `service`, `event_name`, `session_id`, `model`, `tool_name`, `success`, `duration_ms`, token counts, `cost_usd`. Other attributes are in `attrs` (JSON). | 7 days |
| `metric_points` | Number data points. Cumulative sums are stored as deltas, so `sum(value)` is correct. The last value of each cumulative series is kept in `delta_state`, so a restart does not count a total twice. | 7 days |
| `spans` | Trace spans. | 7 days |
| `api_minute`, `api_hour` | Requests, errors, tokens, cost and latency sum per bucket, service, session and model. | 90 days / 400 days |
| `tool_minute`, `tool_hour` | Tool calls, failures and duration per bucket, session and tool. | 90 / 400 days |
| `latency_minute`, `latency_hour` | API latency histogram (`le_ms`, `count`) per bucket and model. Buckets add up across time. | 90 / 400 days |
| `metric_minute`, `metric_hour` | Sum of metric deltas per bucket, name, session, model and `type` label. | 90 / 400 days |
| `sessions` (view) | Totals per session from `api_hour`. | |

`bucket_ms` is the bucket start in epoch milliseconds. Event names have the `claude_code.` or `codex.` prefix removed (`api_request`, `tool_result`, `api_error`).

String attributes longer than 4096 characters are cut. Histogram and summary metrics are not stored yet; `/api/stats` counts them as `skipped_points`.

Change retention with `--raw-days`, `--minute-days` and `--hour-days`. The server prunes once per hour.

## Query

```bash
agent-ops schema
agent-ops sql --since 24h "SELECT model, sum(cost_usd) AS usd FROM api_minute WHERE bucket_ms BETWEEN :from AND :to GROUP BY model"
```

Output is JSON: `columns`, `rows`, `truncated`, `elapsed_ms`.

- `:from` and `:to` are epoch ms from `--since`. `:bucket` is a bucket width in ms (`--bucket-ms`, default 60000).
- The connection is read-only. An authorizer allows only `SELECT`, reads, functions and schema pragmas. One statement per call.
- Queries stop after `--timeout-s` (default 30 s on the CLI, 5 s from dashboards) and after `--max-rows` rows.

Prefer the summary tables. A scan of 7 days of raw `events` takes seconds; the same question on `api_minute` takes milliseconds.

## Dashboards

The built-in dashboard is `dashboards/overview.yaml`. Add YAML files to `~/.config/agent-ops/dashboards/` (or `--dashboards DIR`). A file with the same id as a built-in replaces it. Reload the page to see changes.

```yaml
title: My view
refresh_s: 15
range: 6h          # 15m, 1h, 6h, 24h, 7d or 30d
panels:
  - title: Spend by model
    type: donut      # stat, gauge, line, area, bar, donut, table, sparklines
    unit: usd        # optional: usd, percent, ms
    w: 4             # width in grid columns (1-12), default 3
    h: 2             # height in rows (1-4), default 1
    sql: |
      SELECT model AS label, sum(cost_usd) AS value
      FROM api_minute WHERE bucket_ms BETWEEN :from AND :to GROUP BY model
```

Column shapes per panel type:

| Type | Columns |
|---|---|
| `stat`, `gauge` | First column of the first row. `gauge` takes `max`. |
| `line`, `area` | `t, series, value`, or `t, col1, col2, ...` (one line per column). `stack: true` stacks them. |
| `bar` | `label, value1, value2, ...` |
| `donut` | `label, value` |
| `table` | Any columns. |
| `sparklines` | `series, t, value`. One small line per series. |

The page loads ECharts from the binary, so it works offline. It stops refreshing while the tab is hidden.

## Memory

Measured on an M-series Mac with `scripts/soak.sh`: 30 sessions, 3 API requests/s, dashboard polling every 15 s.

| | RSS | Physical footprint |
|---|---|---|
| Start | 4.9 MB | 2.0 MB |
| After 3 minutes of load and 11 dashboard polls | 8.4 MB | 4.7 MB |

Run a long soak to check a budget before you rely on it:

```bash
DURATION=24h INTERVAL=60 scripts/soak.sh    # writes soak-out/<time>/memory.csv
```

The soak uses ports 14317-14319, so it can run next to a normal instance.

## Layout

| Path | Role |
|---|---|
| `src/convert.rs` | OTLP protobuf to rows; attribute aliases for Claude Code and Codex |
| `src/delta.rs` | Cumulative sums to deltas |
| `src/rollup.rs` | Minute and hour summaries, latency buckets |
| `src/store.rs` | Schema, batched writes with summaries in one transaction, retention |
| `src/query.rs` | Read-only SQL guard |
| `src/launchd.rs` | `install` and `uninstall` for the launchd agent |
| `src/server.rs` | OTLP gRPC and HTTP receivers, writer thread, dashboard API |
| `src/bin/loadgen.rs` | Synthetic Claude Code load for soak tests |

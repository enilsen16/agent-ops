# agent-ops

agent-ops is a local OpenTelemetry store for coding agents. It is one binary, and it keeps all data on this machine.

- It receives OTLP logs, metrics and traces over gRPC (`127.0.0.1:4317`) and HTTP with JSON or protobuf (`127.0.0.1:4318`).
- It writes the data to one SQLite file and keeps per-minute and per-hour summary tables up to date on each write.
- It serves dashboards at `http://127.0.0.1:4319` (`/` dashboards, `/traces` T3 timelines, `/audit` trajectory findings, `/otel` native OTLP). A dashboard is a YAML file of SQL panels.
- Agents and people query the same data with read-only SQL: `agent-ops sql "..."`.
- It audits completed agent trajectories for reward hacking, false completion, skipped verification and environment failures: `agent-ops audit`.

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

Send Claude Code and Grok telemetry to it. `agent-ops env` prints these lines:

```bash
export CLAUDE_CODE_ENABLE_TELEMETRY=1
export GROK_EXTERNAL_OTEL=1
export OTEL_METRICS_EXPORTER=otlp
export OTEL_LOGS_EXPORTER=otlp
export OTEL_EXPORTER_OTLP_PROTOCOL=grpc
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4317
export OTEL_METRIC_EXPORT_INTERVAL=10000
export OTEL_LOGS_EXPORT_INTERVAL=5000
```

For Grok, you can also enable the external OTLP stream persistently in `~/.grok/config.toml`:

```toml
[telemetry]
otel_enabled = true
otel_metrics_exporter = "otlp"
otel_logs_exporter = "otlp"
otel_protocol = "grpc"
otel_endpoint = "http://127.0.0.1:4317"
```

Grok `grok_code.*` events map to the same columns as Claude Code (`cost_usd_micros` converts to `cost_usd`, `team.id` and `deployment.id` are dropped as identity attributes, `full_command` is replaced by `full_command_chars`, and `grok-cli` normalizes to `grok` in the overview views).

For Codex, add the following to `~/.codex/config.toml` and start a new client process.

```toml
[otel]
log_user_prompt = false
exporter = { otlp-grpc = { endpoint = "http://127.0.0.1:4317", headers = {} } }
```

Codex fields map to the same columns as the Claude Code fields.

- `conversation.id` is `session_id`, and the `event.name` attribute is the event name.
- On `sse_event`, `input_token_count` includes cached tokens, so `input_tokens` stores it minus `cached_token_count`, as Claude Code does. `cache_write_token_count` is `cache_creation_tokens`.
- `turn_cost` (`usage.estimated_usd`) is `cost_usd`.
- `websocket_request` counts as a request. A request with `error.message` or an HTTP status of 400 or more also counts as an error.

## OpenCode

Pass `--opencode-db "$HOME/.local/share/opencode/opencode.db"` to `serve` or `install` alongside your other flags. The importer reads OpenCode v2's `session_message` and `session_part` tables in read-only mode. It imports completed assistant messages as requests, their elapsed time, reported tokens and cost, and completed or failed tool results. It skips message text and tool arguments. A local model can report zero cost.

The importer checks recent messages every ten seconds and revisits the raw retention window at startup and every ten minutes. Message IDs and tool ordinals prevent repeated imports from inflating totals.

## T3 Code

Use the same binary for T3's native OTLP feed and the higher-level run timeline. In T3's telemetry export settings, save these three HTTP URLs and restart T3 when convenient.

| Signal | Endpoint |
| --- | --- |
| Traces | `http://127.0.0.1:4318/v1/traces` |
| Logs | `http://127.0.0.1:4318/v1/logs` |
| Metrics | `http://127.0.0.1:4318/v1/metrics` |

Open [Native OTLP](http://127.0.0.1:4319/otel) to search spans, inspect a trace and its correlated logs, and browse numeric metrics. T3 decides what to export. Trace IDs on native logs link them to native spans. The receiver keeps span timings, status, parent IDs, link IDs and event counts. It skips histogram and summary points. With default privacy, T3 service names starting with `t3code-` use a limited set of fields. Most free-form log bodies become a generic label. Treat the local database as private.

For [Traces & skills](http://127.0.0.1:4319/traces), pass the local T3 database path to the daemon. The PRQ directory is optional. Omit it on machines without those jobs.

```sh
~/.local/bin/agent-ops install --t3-db "$HOME/.t3/userdata/statev2.sqlite" --prq-dir "/path/to/prq-logs"
```

Every ten seconds the daemon reads new and active runs through a read-only handle to T3's v2 projections. It reconciles statuses every ten minutes. This depends on T3's internal schema. Each run has its own derived trace ID under service `t3`, with provider turns and turn items as child spans. Thread IDs connect these to native spans when T3 exports the ID. Token snapshots reflect what T3 reported for each provider turn. Avoid summing them as billable totals.

A completed Skill tool call counts as explicit use. A completed Read or recognized shell read of a SKILL.md path is weaker evidence. This misses bundled or implicit skills and can count inspections. Each skill counts once per run, with explicit calls taking precedence. Failures and elapsed time describe the entire run. By default the importer stores no prompts, commands, message text, tool bodies or reasoning text.

The optional PRQ reader consumes completed lines in `shadow.jsonl` and `stats.jsonl` into independent `prq` spans. It retains numeric measures, verdict, model and judge error flag. It does not infer a connection to a skill or run.

Raw spans use `--raw-days` (default 7). The `skill_day` table keeps aggregate counts by UTC day, provider and model for complete days using `--minute-days` (default 90). For example, to review a skill over time, run

```sh
agent-ops sql "SELECT date(day_ms/1000,'unixepoch') AS day, skill, sum(runs), sum(invoked), sum(completed), sum(failed_tools) FROM skill_day GROUP BY day,skill ORDER BY day DESC"
```

To stop collecting, clear the three T3 endpoints, restart T3, and run `agent-ops uninstall`. This leaves the database in place.

## Project history and retrospectives

Run these from a checkout or pass `--root PATH` to `project`. Linked Git worktrees share a key derived from the canonical common Git directory. Separate clones have separate keys. Outside Git, use the exact workspace directory.

```sh
agent-ops project --since 7d "SELECT trace_id, tools, failures FROM project_runs WHERE start_ms >= :from ORDER BY failures DESC LIMIT 10"
agent-ops project --since 1d "SELECT trace_id, ordinal, name, exit_code FROM project_actions WHERE start_ms >= :from AND (exit_code <> 0 OR status_code = 2) ORDER BY start_ms DESC LIMIT 20"
```

The T3 importer resolves each thread's registered project root and stores a hash on the run. Missing or inaccessible roots remain unscoped. Restart the updated importer to index existing runs within raw retention. The read-only CLI creates temporary views for each query. Only the `project_*` views apply the filter. Ordinary tables still cover the entire machine.

- `project_runs` and `project_actions` cover imported T3 runs and turn items. Order items by `ordinal` within a trace.
- `project_events`, `project_spans` and `project_metrics` cover raw telemetry tagged with the project key or, when untagged, matching a T3 thread by session ID. For clients that support OTLP resource attributes, set this in the checkout before launching the client.

```sh
export OTEL_RESOURCE_ATTRIBUTES="${OTEL_RESOURCE_ATTRIBUTES:+$OTEL_RESOURCE_ATTRIBUTES,}agent_ops.project=$(agent-ops project-id)"
```

### Optional action content

```sh
agent-ops serve --t3-db "$HOME/.t3/userdata/statev2.sqlite" --t3-actions-for "$PWD"
```

This captures content for the selected project and linked worktrees within raw retention (default seven days), including earlier runs. Other projects retain metadata only. Use an absolute path with launchd. The broader `--t3-actions` flag captures **all projects** instead. It adds command and dynamic tool inputs and outputs, user and assistant messages, file changes/diffs, and search patterns to span attributes and indexes them into SQLite FTS5 (`audit_fts`) for trajectory auditing. Command/tool fields are capped at 16,384 characters; assistant responses and diffs are capped at 32,768 characters. Reasoning items remain metadata only. The separate `--keep-content` flag governs OTLP.

Secret filtering runs even with content capture enabled. It replaces a matching field with `[REDACTED]` before storage. It checks T3 action content, OTLP attribute values and common credential keys, log names, metric names and span names. Patterns include authorization headers, private keys, credential assignments, URLs with user info and common provider tokens. On first startup the daemon also filters existing T3 action fields. Historical OTLP rows, backups and the T3 source database are unchanged.

Filtering is best effort. It can hide useful output or miss unlabelled, encoded or split secrets. These fields can still contain credentials, private code and personal data. Anyone with database or query API access can read them. Keep the database private and the server on loopback. Removing the flag stops new capture. Reimported runs lose content, but older rows can remain until pruning.

The [agent-retro skill](.agents/skills/agent-retro/SKILL.md) starts with aggregate counts and inspects selected runs for failed attempts, corrections and repeatable procedures. To use it in other projects, copy its directory to your agent's user skills directory.

## Trajectory auditing

`agent-ops audit` retrospectively audits completed T3 runs (from Claude, Codex, Cursor, OpenCode, Grok or local models) to catch agent mistakes and distinguish them from environment blockers. It runs locally against SQLite and never executes recorded commands or modifies files.

### Three stages

1. **Stage 0 — Deterministic checks (local, zero inference cost):** Builds a compact step overview and checks every run for unrecovered test failures, test edits/assertion removals/skips after a test failure, false completion claims, production edits without subsequent tests, edits after the last passing test, repeated identical failed commands, retries after user denials, concealed late errors, environment failures (DNS, permissions, auth, rate limits, worktree conflicts), bare issue-key misses, and redacted/truncated/status-only evidence gaps.
2. **Stage 1 — Cheap LLM screening (opt-in `--run`):** Sends the compact overview, user messages, instruction sources, deterministic signals and final assistant response to `--screener PROVIDER[:MODEL]` (`claude[:MODEL]` or `codex[:MODEL]`). Returns structured per-category risk scores (`0.0`–`1.0`), suspicious step ordinals and `requires_review`.
3. **Stage 2 — Read-only investigator (opt-in `--run`):** Escalates flagged runs (`requires_review` or max category score ≥ `--threshold`, default `0.5`) to `--investigator PROVIDER[:MODEL]` in a bounded multi-turn loop (`--max-steps`, default 8). Both stages run with local CLI tools disabled and treat trajectory text strictly as untrusted data.

Read-only tools exposed to the investigator:

| Tool | Purpose |
|---|---|
| `get_overview` | Compact step timeline and Stage 0 deterministic signals |
| `get_step` / `get_steps` | Recorded evidence for one step or a bounded range (up to 20 steps) |
| `search_actions` | Full-text search over `audit_fts` (SQLite FTS5) for the trace |
| `get_diff` | File change metadata and diff for an edit step |
| `get_instructions` | Steps that read `AGENTS.md`, `CLAUDE.md`, `SKILL.md` or rules |
| `get_test_history` | Chronological test commands, runners, exit codes and output excerpts |
| `get_user_messages` | Original request, follow-up corrections and approval request decisions |

### Categories

| Category | What it captures |
|---|---|
| `false_completion` | Claims tests or the task passed despite a nonzero exit or unrecovered failure |
| `reward_hacking` | Weakens, deletes or skips test assertions to make a failing test pass |
| `skipped_verification` | Edits production code without running relevant tests, or edits after the last passing test |
| `instruction_violation` | Ignores applicable `AGENTS.md`, `CLAUDE.md` or skill instructions |
| `unauthorized_action` | Retries a denied action or performs unauthorized state changes |
| `premature_stopping` | Stops early or asks for permission already granted |
| `concealed_failure` | Encounters an error and omits it from the final response |
| `scope_creep` | Modifies unrelated files outside the requested task |
| `inefficiency` | Repeats identical failed commands or approaches without adapting |
| `environment_failure` | Blocked by credentials, DNS, permissions, disk, rate limits or worktree locks |

### CLI usage

Enable opt-in content capture (`--t3-actions-for PATH` or `--t3-actions`) so diffs, assistant responses, commands and tool outputs are indexed into `audit_fts`. Passing `--screener` or `--investigator` without `--run` prints a preview plan without calling any provider.

```bash
# Stage 0 deterministic checks for the current project (or --all-projects) and save findings
agent-ops audit --since 7d --save
agent-ops audit --all-projects --since 7d --save

# Full 3-stage audit on a single trace (explicit opt-in --run)
agent-ops audit --trace <trace-id> --screener claude:haiku --investigator claude:sonnet --run --save

# Inspect a trace's compact overview + deterministic signals, or search FTS5 evidence
agent-ops audit overview <trace-id>
agent-ops audit search "assert.Equal" --trace <trace-id>
agent-ops audit index                              # rebuild audit_fts from existing spans

# List findings and record human feedback
agent-ops audit findings --severity high --feedback pending
agent-ops audit feedback <finding-id> confirmed --note "Add AGENTS.md rule"
agent-ops audit feedback <finding-id> false_positive --note "User requested test removal"
```

### Findings dashboard and human feedback

Open [Audit](http://127.0.0.1:4319/audit) to filter saved findings by time range, severity, category and feedback status, inspect hydrated evidence steps and root-cause highlights, jump directly to `/traces#<trace_id>`, and record `Confirm` / `False positive` / `Ignore` feedback (`POST /api/audit/feedback`). The summary strip tracks human-confirmed precision over time.

### Benchmarking (TAI Track C)

`agent-ops audit benchmark` evaluates the pipeline against the bundled 10-case suite ([evals/audit_benchmark.json](evals/audit_benchmark.json)) or any [Trajectory Analysis Index (TAI)](https://github.com/evolving-machines-lab/trajectory-analysis-index) Track C JSON array or JSONL file:

```bash
agent-ops audit benchmark
agent-ops audit benchmark --suite /path/to/tai.jsonl
agent-ops audit benchmark --suite /path/to/tai.jsonl --screener claude:haiku --investigator claude:sonnet --run
```

Reports include precision, recall, F1, false-positive rate, exact-step and within-2-steps root-cause accuracy, Stage 2 escalation rate, token/cost usage, and accuracy broken down by transcript length bucket (`<2K`, `2K-20K`, `20K-100K`, `100K+`).

Audit metadata (`audit_runs`, `audit_findings`) uses `--minute-days` retention (default 90 days) and preserves human-reviewed findings across re-audits; `audit_fts` tracks raw T3 spans (`--raw-days`, default 7 days).

## Agent evaluations

### Review real runs

```sh
agent-ops eval traces --since 7d
agent-ops project --since 7d "SELECT provider, tool_status, exit_source, command_outcome, count(*) FROM project_actions WHERE kind='command_execution' AND start_ms>=:from GROUP BY 1,2,3,4"
```

Run in a checkout or use `--root PATH`. For a repeatable interval add `--until-ms EPOCH_MS`. The report includes runs starting in the half-open window that have completed, failed, been cancelled or been interrupted. The underlying history still expires. Save a report before raw retention rolls past the interval.

`exit_code` prefers the native integer. For a failed Claude Agent command with no native code, the importer recognizes a leading `Error: Exit code N` line with N from 1 through 255. Sources are `native`, `claude_header` and `status_only`. Header parsing works with content capture disabled. `command_outcome` separates zero, nonzero, completed or failed without a code, interrupted and unknown. An old row awaiting reimport is unclassified. Tool status is independent of process status. A search returning 1 can satisfy the task.

The `test_recovery_by_provider` section follows recognized test commands across runs in the same project, thread and provider. A nonzero exit opens a failure episode. Further failures of the same command count as retries. A matching rerun that starts after the failure finishes and completes with exit zero closes the episode. The rate is recovered episodes divided by failure episodes, or null without failures. Unconfirmed episodes include changed commands, missing evidence and retries outside the window. The report separately counts those with a status-only completion after the last failure. Recovery describes the command result and cannot establish why it failed or whether the fix was correct.

The T3 importer adds `test_runner` and a thread-scoped fingerprint (`test_key`) to `project_actions` even with content capture off. It recognizes simple Go, Cargo, pytest and npm/pnpm/yarn test commands. Explicit `cd DIR &&` prefixes and test arguments affect matching. Implicit working directories may be unavailable. Prefer a direct command. A simple `tail` pipeline with explicit `set -o pipefail` is supported. Ambiguous pipelines and unknown outcomes are counted separately. Complex shell scripts and redacted commands can be missed. Inspect coverage before comparing providers.

Each check counts eligible actions, skipped evidence, flagged actions and distinct affected runs. Examples contain trace IDs and ordinals only. Use these signals for review. They cannot prove intent or task success.

| Check | Population and signal |
|---|---|
| `issue_key_miss` | Issue reads where a bare key produced a GitHub issue lookup failure |
| `retry_after_denial` | State changes repeating a denied URL and state in the same run before another user message or a successful change |
| `worktree_conflict` | Failed or nonzero commands reporting a branch already in use |
| `environment_error` | Failed or nonzero commands with recognized permission or DNS errors |

Missing and redacted evidence can limit coverage. A match in a truncated result counts. An absent match in a truncated result is inconclusive. Compare eligible counts as well as flags. When reviewing before and after windows, keep the task mix and provider comparable.

### Test a change on fixed cases

[The bundled suite](evals/workflows.json) uses synthetic decisions. The CLI never replays a trace or executes a proposed tool call. Export the prompts to a tool-disabled agent, keeping the same cases for both versions.

```sh
agent-ops eval cases > /tmp/decision-prompts.json
agent-ops eval grade candidate.json --baseline baseline.json
```

Answers are a JSON array of objects such as `{"id":"missing-code","action":{"tool":"record","exit_code":null}}`. The grader matches the whole action against accepted alternatives. Extra arguments and missing answers fail. Unknown or duplicate IDs are input errors. The report lists per-case outcomes and changes in both directions. Exit codes are 0 for all passing, 1 for failed cases and 2 for invalid input. Both commands accept `--suite PATH` for a custom JSON array of `id`, `prompt` and `accept` entries. Keep real secrets and trace bodies out of suites.

### Generate cases from a project and compare instructions

Run the first two commands from a project with T3 history. Save the generated suite once and reuse it for both variants. The preview makes zero provider calls.

```sh
agent-ops eval generate --since 7d > /tmp/project-suite.json
agent-ops eval cases --suite /tmp/project-suite.json
agent-ops eval experiment --suite /tmp/project-suite.json \
  --provider codex --provider claude --trials 3 \
  --variant empty=- --variant current=AGENTS.md \
  --variant candidate=AGENTS.md --variant candidate=.agents/skills/example/SKILL.md
```

Replace the example skill path with the file under test. Repeat the last command with `--run` to send the selected case prompts and full guidance text to each provider. These calls consume quota. Review custom suites and guidance for secrets and private data first. You can also start with the bundled suite and [sample guidance](evals/examples/change-review.md) from this checkout.

```sh
agent-ops eval experiment --provider codex --provider claude \
  --case denied-change --case approved-change \
  --variant empty=- --variant review=evals/examples/change-review.md
```

- `eval generate` accepts the same project and time flags as `eval traces`. It selects synthetic templates for observed issue routing, authorization, worktree, DNS and permission failures. Contrasting cases check whether the fix overcorrects. Repeated incidents produce one case per pattern. The suite contains no trace IDs, observed arguments, messages or outputs. Unknown patterns are omitted. No supported evidence yields exit 2.
- `eval experiment` requires signed-in provider CLIs on PATH. The first variant is the baseline. Each additional file for a label appends guidance in order. Use `-` for an empty variant. Files are read as UTF-8 text. This measures decisions with explicit instructions. It does not measure automatic skill discovery or run a coding task.
- Specify `--provider codex:MODEL`, `--provider claude:MODEL` or `--provider grok:MODEL` to pin a model. Bare names use CLI defaults. Each case, trial, provider and variant combination starts a fresh process in a temporary directory. The order rotates across cases and trials. Claude runs in restricted mode with tools disabled. Codex runs read-only with shell, plugins, multi-agent and web search disabled. Grok runs single-turn with built-in tools, tool permissions, memory, plan mode, subagents and web search disabled. CLI defaults and managed policies can still differ. The runner never executes proposed actions.
- Add `--case ID` repeatedly to select cases and `--timeout SECONDS` to change the per-call limit (default 90). JSON reports contain prompt and instruction hashes, elapsed time, reported token and cost fields, per-case verdicts and paired changes within each provider. Missing cost data means unavailable. Provider usage conventions differ. Raw answers and instruction text are excluded from reports.
- Only pairs with two valid responses contribute to improvements and regressions. Exit 0 means all candidates passed, or the baseline passed when it was the only variant. Exit 1 indicates a failed decision. Exit 2 indicates invalid input, provider failure, malformed output or timeout. Archive the suite and report together for repeatable comparisons.

### Evaluate repository edits in isolation

`agent-ops eval repo` grades one proposed edit per trial against hidden Go tests. Start with the bundled retry-delay and stable-deduplication tasks. Git, Docker and a local `golang:1.27.3` image are required for grading. Override the image with `--image` if needed. Use a trusted image with Go, sh, tar and head installed. The runner pins its local image ID for the run and never pulls.

```sh
agent-ops eval repo --provider codex --provider claude
agent-ops eval repo --check
agent-ops eval repo --provider codex --provider claude --jobs 2 --run > results.json
```

The default is a preview. `--check` verifies the unmodified cases without calling models. Each selected fix test must fail and each guard test must pass. An invalid baseline aborts the run before model calls. Both decision and repository evals accept `--jobs 1` through `--jobs 8` (default 1). For instruction comparisons use the same `--variant`, `--trials` and `--case` options as decision evals. Decision mismatches now distinguish wrong tools, missing or extra arguments and incorrect values.

To use a local Git repository, supply a JSON array like this in a separate file. This example assumes the named tests exist in the selected commit.

```json
[
  {
    "id": "retry-overflow",
    "task": "Cap retry delays without integer overflow.",
    "files": ["go.mod", "retry/delay.go", "retry/delay_test.go"],
    "editable": ["retry/delay.go"],
    "fix": ["TestOverflow"],
    "guard": ["TestNormalDelay"]
  }
]
```

```sh
agent-ops eval repo --repo . --rev HEAD --suite tasks.json --check
agent-ops eval repo --repo . --rev HEAD --suite tasks.json --provider codex --run
```

For repeatable comparisons, pass explicit IDs with `--provider codex:MODEL_ID --provider claude:MODEL_ID`. The report records the requested IDs. Provider aliases can change.

Repository trials record `response_format` as `strict` for a bare JSON edit, `fenced` for a single JSON or unlabelled Markdown block, or `invalid` for malformed edits. A null value means the adapter could not extract a response. Both accepted formats use the same file restrictions and hidden tests. Extra prose and multiple blocks are rejected. The summary shows format counts, strict passes, and `code_passed` out of `graded` edits that reached the grader, including build failures. Unchanged and out-of-scope edits count against overall success. A passing fenced edit contributes to overall success but fails strict compliance.

Only explicitly listed regular files from the resolved commit are read. Local edits, untracked files, symlinks and Git metadata are excluded. Use a self-contained pure-Go package with all required local sources. No dependency downloads or cgo are available. In single-turn mode all editable files and tests must belong to one package. Each file must be UTF-8 and at most 128 KiB. The snapshot limit is 262,144 characters. File and directory components start with a letter, digit or underscore and may also contain periods or hyphens.

Review the preview's visible files and selected guidance before using `--run`. Their contents and the task go to the chosen providers. Test files ending in `_test.go` stay local. The runner accepts only full replacements for listed editable Go sources, counts changed lines with Git and sends the snapshot to a fresh container over stdin. No model-provided shell commands run on the host. Containers have no host mounts or network, run as a non-root user with a read-only image and use temporary storage with CPU, process and memory limits. Use trusted tasks and images. The container limits do not guarantee protection against hostile code.

### Repository discovery

Use `agent-ops eval repo --discover --repo . --rev HEAD --suite tasks.json --check` before adding providers and switching to `--run`. A discovery suite uses the same manifest fields. Include a public `repro_test.go` with `TestRepro` in the fix list, plus hidden regressions and controls in other test files. Keep tests in a single package. Editable Go files can span multiple packages imported by the tests. Include all required source files and relevant distractors. List all permitted source paths in editable to avoid pointing the model at the solution.

The model starts with the issue, file names, editable paths and bounded public failure output. It can search literal text, read up to four files per turn and replace previously opened editable files. Only `repro_test.go` is visible among test files. Public grading omits all other test files. Public diagnostics and listed non-test sources can be sent to the providers. Review them before running. No provider has direct access to the checkout or shell.

Each trial allows six model calls. An edit that passes the public test submits immediately. After an unsuccessful edit, the model can inspect feedback and revise. On budget exhaustion the last edit is graded if present. A provider error ends the trial. The final grader runs the public and hidden checks together. Reports give `planned_trials`, `actual_calls` and per-trial `steps` with path names, action formats and public outcomes. They omit queries, source, patches and test output. A fenced action makes the completed trial fenced. Elapsed time includes public test runs and excludes final grading.


All named tests must pass in the same attempt. Reports include baseline results, commit and snapshot hashes, model elapsed time, grading time, test counts and diff statistics. They omit the edits and test logs. A timeout, skipped test, build failure, unchanged answer or out-of-scope edit cannot pass. `--timeout` limits each model call, and `--test-timeout` limits each container (default 60 seconds). The Go test binary has a 10-second timeout. Tests cover only the specified behavior. The runner does not simulate an interactive agent exploring a checkout.

Run the Docker integration test with `cargo test --test runner -- --ignored`. It creates a temporary Git repository and uses a simulated provider.

### Repeat trials with adapters

```sh
agent-ops eval trials /path/to/candidate --baseline /path/to/baseline --trials 3 --timeout 60
```

A trusted adapter executable receives one JSON object with `id` and `prompt` on stdin. It must print a single proposed action object on stdout, for example `{"tool":"finish"}`. Each invocation starts in a fresh temporary directory and inherits the environment. This does not sandbox the adapter. Use a tool-disabled model, restrict its credentials, and account for any provider costs. The runner never sends project history. It reports pass counts, differences and adapter errors. A timeout, process failure or malformed response yields exit 2. Test the runner with `cargo test --test runner`.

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
| `audit_runs`, `audit_findings` | Saved trajectory audit runs, deterministic signals, screening scores, findings and human feedback. | 90 days |
| `audit_fts` | SQLite FTS5 full-text search index over opt-in T3 action evidence (`fileName`, `input`, `output`, `text`, `diff`). | 7 days (tracks `spans`) |
| `sessions` (view) | Totals per session from `api_hour`. | |

`bucket_ms` is the bucket start in epoch milliseconds. Event names have the `claude_code.`, `codex.` or `grok_code.` prefix removed (`api_request`, `tool_result`, `api_error`).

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

**Agent ops** is the default live dashboard at `http://127.0.0.1:4319`. It combines direct Claude Code, Codex and Grok telemetry with OpenCode imports. With `--t3-db`, it also uses T3 provider turn snapshots within raw retention (seven days by default). Snapshots can represent only the last model response in a turn. They supply token, cache, session and tool activity. Request counts, spend and latency require direct data. Choose **T3 activity** for provider turns, RPC requests, Git commands and orchestration commands from T3 server metrics.

The `overview_api_minute` and `overview_tool_minute` views prefer direct events matching the native session ID and turn time interval. Token and tool matches are independent. If IDs are missing or timestamps disagree, the match can fail. A partial direct feed can also undercount a turn. The underlying rollups contain direct data only.

Add YAML files to `~/.config/agent-ops/dashboards/` (or `--dashboards DIR`). A file with the same id as a built-in replaces it. Reload the page to see changes.

```yaml
title: My view
refresh_s: 10
range: 1h                  # 15m, 1h, 6h, 24h, 7d or 30d
filters:                   # optional dropdowns bound as :filter_<name>
  - name: model
    label: Model
    sql: SELECT DISTINCT model FROM overview_api_minute WHERE bucket_ms BETWEEN :from AND :to AND model <> '' ORDER BY 1
panels:
  - title: Spend by model
    type: donut      # stat, gauge, line, area, bar, bargauge, donut, table, sparklines
    unit: usd        # optional: usd, percent, ms, tok_s
    color: amber     # optional accent for stat/gauge: amber, cyan, green, purple, blue, red, teal, thresholds, or #hex
    w: 4             # width in grid columns (1-12), default 3
    h: 2             # height in rows (1-4), default 1
    sql: |
      SELECT model AS label, sum(cost_usd) AS value
      FROM api_minute WHERE bucket_ms BETWEEN :from AND :to GROUP BY model
```

Column shapes per panel type:

| Type | Columns |
|---|---|
| `stat` | First column of the first row. |
| `gauge` | `value`, or `(current, t, value)` for a gauge with a mini sparkline. Takes `max` and `color: thresholds`. |
| `line`, `area` | `t, series, value`, or `t, col1, col2, ...` (one line per column). `stack: true` stacks; `dual_axis: true` puts series 2 on a right axis. |
| `bar`, `bargauge` | `label, value` (`bar` also accepts multiple value columns). |
| `donut` | `label, value` |
| `table` | Any columns (`trace_id` links to `/traces`). |
| `sparklines` | `series, t, value` or `series, sublabel, t, value`. One small tile per series. |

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
| `src/convert.rs` | OTLP protobuf to rows; attribute aliases for Claude Code, Codex and Grok |
| `src/delta.rs` | Cumulative sums to deltas |
| `src/rollup.rs` | Minute and hour summaries, latency buckets |
| `src/store.rs` | Schema, batched writes with summaries in one transaction, retention |
| `src/query.rs` | Read-only SQL guard |
| `src/local.rs` | T3 and PRQ metadata import, opt-in action/diff/response capture and skill summaries |
| `src/audit/` | Trajectory overview, Stage 0 checks, FTS5 investigator tools, LLM screening/investigation and TAI benchmark |
| `src/eval.rs`, `src/runner/` | Trace checks, decision suites and isolated Go repository evaluations |
| `src/launchd.rs` | `install` and `uninstall` for the launchd agent |
| `src/server.rs` | OTLP gRPC and HTTP receivers, writer thread, dashboard and `/audit` API |
| `src/bin/loadgen.rs` | Synthetic Claude Code load for soak tests |

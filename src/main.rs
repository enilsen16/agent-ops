mod runner;
use agent_ops::convert::Privacy;
use agent_ops::launchd;
use agent_ops::query::{open_reader, parse_duration_ms, run, QueryOpts};
use agent_ops::server::{serve, Config};
use agent_ops::store::{Retention, Store};
use std::path::PathBuf;
use std::time::Duration;

const USAGE: &str = "agent-ops: local OpenTelemetry store and dashboards for coding agents

USAGE:
  agent-ops serve  [--db PATH] [--grpc ADDR] [--http ADDR] [--ui ADDR] [--allow-remote]
                   [--raw-days N] [--minute-days N] [--hour-days N] [--dashboards DIR]
                   [--keep-identity] [--keep-content] [--opencode-db PATH] [--t3-db PATH] [--t3-actions | --t3-actions-for PATH] [--prq-dir DIR]
  agent-ops install [serve flags]   run serve at login as a launchd agent (logs: ~/Library/Logs/agent-ops.log)
  agent-ops uninstall
  agent-ops eval traces|generate [--root PATH] [--db PATH] [--since 7d] [--until-ms N]
  agent-ops eval cases [--suite PATH]
  agent-ops eval repo [--suite PATH --repo PATH --rev REF] [--check | --run] [--help]
  agent-ops eval experiment --provider NAME[:MODEL] --variant NAME=PATH [--run] [--help]
  agent-ops eval trials ADAPTER [--baseline PATH] [--suite PATH] [--trials N] [--timeout S]
  agent-ops eval grade ANSWERS.json [--baseline PATH] [--suite PATH]
  agent-ops project-id               print local project key for OTLP
  agent-ops project [--root PATH] [sql flags] \"SELECT * FROM project_runs\"
  agent-ops sql    [--db PATH] [--since 6h] [--max-rows N] [--timeout-s N] \"SELECT ...\"
  agent-ops schema [--db PATH]
  agent-ops prune  [--db PATH] [--raw-days N] [--minute-days N] [--hour-days N]
  agent-ops env    [--grpc ADDR]     print the OTEL_* exports for Claude Code and Grok

Defaults: --db $AGENT_OPS_DB or ~/.local/share/agent-ops/agent-ops.db,
          --grpc 127.0.0.1:4317, --http 127.0.0.1:4318, --ui 127.0.0.1:4319,
          --dashboards ~/.config/agent-ops/dashboards
By default user.email, account and organization ids are dropped, and prompt and tool text
is stored only as a length (<key>_chars). --keep-identity and --keep-content turn that off.
SQL params: :from and :to (epoch ms, from --since) and :bucket (ms, default 60000).";

struct Args {
    rest: Vec<String>,
}

impl Args {
    fn flag(&mut self, name: &str) -> bool {
        if let Some(i) = self.rest.iter().position(|a| a == name) {
            self.rest.remove(i);
            true
        } else {
            false
        }
    }
    fn opt(&mut self, name: &str) -> Option<String> {
        let i = self.rest.iter().position(|a| a == name)?;
        if i + 1 >= self.rest.len() {
            die(&format!("{name} needs a value"));
        }
        self.rest.remove(i);
        Some(self.rest.remove(i))
    }
    fn num(&mut self, name: &str, default: i64) -> i64 {
        self.opt(name).map(|v| v.parse().unwrap_or_else(|_| die(&format!("{name}: not a number")))).unwrap_or(default)
    }
}

fn die(msg: &str) -> ! {
    eprintln!("agent-ops: {msg}");
    std::process::exit(2)
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

fn db_path(a: &mut Args) -> PathBuf {
    a.opt("--db")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("AGENT_OPS_DB").map(PathBuf::from))
        .unwrap_or_else(|| home().join(".local/share/agent-ops/agent-ops.db"))
}

fn retention(a: &mut Args) -> Retention {
    let d = Retention::default();
    Retention { raw_days: a.num("--raw-days", d.raw_days), minute_days: a.num("--minute-days", d.minute_days), hour_days: a.num("--hour-days", d.hour_days) }
}

fn addr(a: &mut Args, name: &str, default: &str) -> std::net::SocketAddr {
    let v = a.opt(name).unwrap_or_else(|| default.to_string());
    v.parse().unwrap_or_else(|_| die(&format!("{name}: bad address {v}")))
}

fn main() {
    let mut argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.is_empty() || argv[0] == "-h" || argv[0] == "--help" {
        println!("{USAGE}");
        return;
    }
    let cmd = argv.remove(0);
    let mut a = Args { rest: argv };
    match cmd.as_str() {
        "serve" => {
            let cfg = Config {
                db_path: db_path(&mut a),
                grpc_addr: addr(&mut a, "--grpc", "127.0.0.1:4317"),
                http_addr: addr(&mut a, "--http", "127.0.0.1:4318"),
                ui_addr: addr(&mut a, "--ui", "127.0.0.1:4319"),
                local: agent_ops::local::Sources {
                    actions: a.flag("--t3-actions"),
                    action_project: a.opt("--t3-actions-for").map(|path| {
                        agent_ops::project::key(std::path::Path::new(&path))
                            .unwrap_or_else(|e| die(&format!("--t3-actions-for: {e}")))
                    }),
                    opencode_db: a.opt("--opencode-db").map(PathBuf::from),
                    t3_db: a.opt("--t3-db").map(PathBuf::from),
                    prq_dir: a.opt("--prq-dir").map(PathBuf::from),
                },
                allow_remote: a.flag("--allow-remote"),
                retention: retention(&mut a),
                flush_interval: Duration::from_millis(a.num("--flush-ms", 2_000) as u64),
                dashboards_dir: Some(a.opt("--dashboards").map(PathBuf::from).unwrap_or_else(|| home().join(".config/agent-ops/dashboards"))),
                privacy: Privacy { keep_identity: a.flag("--keep-identity"), keep_content: a.flag("--keep-content") },
            };
            if cfg.local.actions && cfg.local.action_project.is_some() {
                die("choose either --t3-actions or --t3-actions-for PATH");
            }
            if (cfg.local.actions || cfg.local.action_project.is_some()) && cfg.local.t3_db.is_none() {
                die("action capture requires --t3-db");
            }
            if let Some(x) = a.rest.first() {
                die(&format!("unknown argument {x}"));
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .max_blocking_threads(4)
                .enable_all()
                .build()
                .expect("tokio runtime");
            if let Err(e) = rt.block_on(serve(cfg)) {
                die(&e.to_string());
            }
        }
        "eval" => {
            let mode = if a.rest.is_empty() { die("eval: expected traces, generate, cases, grade, experiment, trials or repo"); } else { a.rest.remove(0) };
            let (result, passed) = match mode.as_str() {
                "experiment" | "repo" | "trials" => {
                    let (report, code) = runner::run(&mode, a.rest).unwrap_or_else(|e| die(&e.to_string()));
                    println!("{report:#}");
                    std::process::exit(code);
                }
                "traces" | "generate" => {
                    let root = PathBuf::from(a.opt("--root").unwrap_or_else(|| ".".into()));
                    let path = db_path(&mut a);
                    let to = a.num("--until-ms", agent_ops::now_ms());
                    let window = parse_duration_ms(&a.opt("--since").unwrap_or_else(|| "7d".into()))
                        .filter(|n| *n > 0 && *n <= to).unwrap_or_else(|| die("invalid eval time window"));
                    if !a.rest.is_empty() { die("eval traces: unexpected arguments"); }
                    let conn = agent_ops::query::open_project_reader(&path, &root).unwrap_or_else(|e| die(&e.to_string()));
                    let report = agent_ops::eval::traces(&conn, to-window, to).unwrap_or_else(|e| die(&e.to_string()));
                    if mode == "generate" {
                        (agent_ops::eval::generate(&report).unwrap_or_else(|e| die(&e.to_string())), true)
                    } else { (report, true) }
                }
                "cases" | "grade" => {
                    let suite = a.opt("--suite").map(PathBuf::from);
                    let cases = agent_ops::eval::Suite::load(suite.as_deref()).unwrap_or_else(|e| die(&e.to_string()));
                    if mode == "cases" {
                        if !a.rest.is_empty() { die("eval cases: unexpected arguments"); }
                        (cases.prompts(), true)
                    } else {
                        let baseline = a.opt("--baseline").map(PathBuf::from);
                        let [answers] = a.rest.as_slice() else { die("eval grade: expected one answers file"); };
                        cases.grade(std::path::Path::new(answers), baseline.as_deref()).unwrap_or_else(|e| die(&e.to_string()))
                    }
                }
                _ => die("eval: expected traces, generate, cases, grade, experiment, trials or repo"),
            };
            println!("{}", serde_json::to_string_pretty(&result).expect("serialize"));
            if !passed { std::process::exit(1); }
        }
        "project-id" => {
            if !a.rest.is_empty() { die("project-id takes no arguments"); }
            println!("{}", agent_ops::project::key(std::path::Path::new(".")).unwrap_or_else(|e| die(&e.to_string())));
        }
        "sql" | "project" => {
            let root = (cmd == "project").then(|| PathBuf::from(a.opt("--root").unwrap_or_else(|| ".".into())));
            let path = db_path(&mut a);
            let since = a.opt("--since").map(|s| parse_duration_ms(&s).unwrap_or_else(|| die("--since: use e.g. 90m, 6h, 7d")));
            let max_rows = a.num("--max-rows", 1_000) as usize;
            let timeout = Duration::from_secs(a.num("--timeout-s", 30) as u64);
            let bucket = a.num("--bucket-ms", 60_000);
            let sql = match a.rest.as_slice() {
                [s] => s.clone(),
                [] => die("sql: missing query"),
                _ => die("sql: pass the query as one quoted argument"),
            };
            let now = agent_ops::now_ms();
            let opts = QueryOpts {
                max_rows,
                timeout,
                from_ms: since.map(|s| now - s),
                to_ms: Some(now),
                bucket_ms: Some(bucket),
                ..Default::default()
            };
            let conn = match root {
                Some(dir) => agent_ops::query::open_project_reader(&path, &dir),
                None => open_reader(&path),
            }.unwrap_or_else(|e| die(&format!("{}: {e}", path.display())));
            match run(&conn, &sql, &opts) {
                Ok(r) => println!("{}", serde_json::to_string(&r).expect("serialize")),
                Err(e) => die(&e.to_string()),
            }
        }
        "schema" => {
            let path = db_path(&mut a);
            let conn = open_reader(&path).unwrap_or_else(|e| die(&format!("{}: {e}", path.display())));
            let sql = "SELECT m.name AS object, m.type, p.name AS column, p.type AS column_type
                       FROM sqlite_schema m JOIN pragma_table_info(m.name) p
                       WHERE m.type IN ('table','view') AND m.name NOT LIKE 'sqlite_%' ORDER BY m.name, p.cid";
            match run(&conn, sql, &QueryOpts::default()) {
                Ok(r) => println!("{}", serde_json::to_string(&r).expect("serialize")),
                Err(e) => die(&e.to_string()),
            }
        }
        "prune" => {
            let path = db_path(&mut a);
            let r = retention(&mut a);
            let mut st = Store::open(&path).unwrap_or_else(|e| die(&e.to_string()));
            match st.prune(agent_ops::now_ms(), &r) {
                Ok(s) => println!("{s:?}"),
                Err(e) => die(&e.to_string()),
            }
        }
        "install" => {
            let exe = std::env::current_exe().and_then(|p| p.canonicalize()).unwrap_or_else(|e| die(&e.to_string()));
            if exe.components().any(|c| c.as_os_str() == "target") {
                eprintln!("agent-ops: note: installing a binary from a cargo target dir; a rebuild or `cargo clean` changes it");
            }
            match launchd::install(&exe, &a.rest) {
                Ok(p) => println!("installed {} (logs: {})", p.display(), launchd::log_path().display()),
                Err(e) => die(&e),
            }
        }
        "uninstall" => match launchd::uninstall() {
            Ok(()) => println!("uninstalled {}", launchd::LABEL),
            Err(e) => die(&e),
        },
        "env" => {
            let g = addr(&mut a, "--grpc", "127.0.0.1:4317");
            println!(
                "export CLAUDE_CODE_ENABLE_TELEMETRY=1\nexport GROK_EXTERNAL_OTEL=1\n\
                 export OTEL_METRICS_EXPORTER=otlp\nexport OTEL_LOGS_EXPORTER=otlp\n\
                 export OTEL_EXPORTER_OTLP_PROTOCOL=grpc\nexport OTEL_EXPORTER_OTLP_ENDPOINT=http://{g}\n\
                 export OTEL_METRIC_EXPORT_INTERVAL=10000\nexport OTEL_LOGS_EXPORT_INTERVAL=5000"
            );
        }
        other => die(&format!("unknown command {other}\n\n{USAGE}")),
    }
}

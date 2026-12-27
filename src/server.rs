//! OTLP receivers (gRPC and HTTP protobuf/JSON), the single writer thread, and the dashboard/SQL API.

use crate::convert::{logs_to_events_with, metrics_to_points_with, traces_to_spans_with, Privacy};
use crate::dashboard::{load_all, Dashboard};
use crate::net::{ensure_loopback, host_allowed};
use crate::query::{open_reader, run_with_params, QueryOpts};
use crate::store::{Batch, Retention, Store, WriteOp};
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as AxPath, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_server::{LogsService, LogsServiceServer};
use opentelemetry_proto::tonic::collector::logs::v1::{ExportLogsServiceRequest, ExportLogsServiceResponse};
use opentelemetry_proto::tonic::collector::metrics::v1::metrics_service_server::{MetricsService, MetricsServiceServer};
use opentelemetry_proto::tonic::collector::metrics::v1::{ExportMetricsServiceRequest, ExportMetricsServiceResponse};
use opentelemetry_proto::tonic::collector::trace::v1::trace_service_server::{TraceService, TraceServiceServer};
use opentelemetry_proto::tonic::collector::trace::v1::{ExportTraceServiceRequest, ExportTraceServiceResponse};
use prost::Message;
use serde::Deserialize;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

const MAX_BODY: usize = 8 * 1024 * 1024;
const CHANNEL_OPS: usize = 128;
const MAX_QUEUED_ROWS: usize = 50_000;
const FLUSH_ROWS: usize = 5_000;
const PRUNE_EVERY: Duration = Duration::from_secs(3_600);
const READERS: usize = 2;

#[derive(Debug, Clone)]
pub struct Config {
    pub local: crate::local::Sources,
    pub db_path: PathBuf,
    pub grpc_addr: SocketAddr,
    pub http_addr: SocketAddr,
    pub ui_addr: SocketAddr,
    pub allow_remote: bool,
    pub retention: Retention,
    pub flush_interval: Duration,
    pub dashboards_dir: Option<PathBuf>,
    pub privacy: Privacy,
}

#[derive(Default)]
pub struct Counters {
    pub events: AtomicU64,
    pub points: AtomicU64,
    pub spans: AtomicU64,
    pub skipped_points: AtomicU64,
    pub rejected_batches: AtomicU64,
    pub written_rows: AtomicU64,
    pub write_errors: AtomicU64,
    pub queries: AtomicU64,
}

#[derive(Clone)]
struct App {
    tx: SyncSender<WriteOp>,
    queued_rows: Arc<AtomicUsize>,
    cfg: Arc<Config>,
    counters: Arc<Counters>,
    readers: Arc<Semaphore>,
    started: Instant,
}

impl App {
    /// Never blocks the receiver: when the writer falls behind, the exporter is told to retry.
    fn submit(&self, b: Batch) -> bool {
        let rows = b.rows();
        if rows == 0 {
            return true;
        }
        let prev = self.queued_rows.fetch_add(rows, Ordering::Relaxed);
        if prev.saturating_add(rows) > MAX_QUEUED_ROWS {
            self.queued_rows.fetch_sub(rows, Ordering::Relaxed);
            self.counters.rejected_batches.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let (e, p, s) = (b.events.len() as u64, b.points.len() as u64, b.spans.len() as u64);
        match self.tx.try_send(WriteOp::Batch(b)) {
            Ok(()) => {
                self.counters.events.fetch_add(e, Ordering::Relaxed);
                self.counters.points.fetch_add(p, Ordering::Relaxed);
                self.counters.spans.fetch_add(s, Ordering::Relaxed);
                true
            }
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.queued_rows.fetch_sub(rows, Ordering::Relaxed);
                self.counters.rejected_batches.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    fn logs(&self, r: &ExportLogsServiceRequest) -> bool {
        self.submit(Batch { events: logs_to_events_with(r, crate::now_ms(), &self.cfg.privacy), ..Default::default() })
    }
    fn metrics(&self, r: &ExportMetricsServiceRequest) -> bool {
        let (points, skipped) = metrics_to_points_with(r, &self.cfg.privacy);
        self.counters.skipped_points.fetch_add(skipped as u64, Ordering::Relaxed);
        self.submit(Batch { points, ..Default::default() })
    }
    fn traces(&self, r: &ExportTraceServiceRequest) -> bool {
        self.submit(Batch { spans: traces_to_spans_with(r, &self.cfg.privacy), ..Default::default() })
    }
}

fn writer_loop(
    mut store: Store,
    rx: Receiver<WriteOp>,
    queued_rows: Arc<AtomicUsize>,
    cfg: Arc<Config>,
    counters: Arc<Counters>,
) {
    let mut pending = Batch::default();
    let mut last_flush = Instant::now();
    let mut last_prune = Instant::now() - PRUNE_EVERY;
    let mut dirty_cache = false;
    let flush = |pending: &mut Batch, store: &mut Store, dirty_cache: &mut bool| {
        if pending.rows() == 0 {
            return;
        }
        match store.write(std::mem::take(pending)) {
            Ok(n) => {
                counters.written_rows.fetch_add(n as u64, Ordering::Relaxed);
                *dirty_cache = true;
            }
            Err(e) => {
                counters.write_errors.fetch_add(1, Ordering::Relaxed);
                eprintln!("agent-ops: write failed: {e}");
            }
        }
    };
    loop {
        let wait = cfg.flush_interval.saturating_sub(last_flush.elapsed());
        match rx.recv_timeout(wait) {
            Ok(WriteOp::Batch(b)) => {
                queued_rows.fetch_sub(b.rows(), Ordering::Relaxed);
                pending.append(b);
            }
            Ok(WriteOp::ReplaceT3Run { trace_id, spans }) => {
                match store.replace_t3_run(&trace_id, &spans) {
                    Ok(n) => {
                        counters.written_rows.fetch_add(n as u64, Ordering::Relaxed);
                        dirty_cache = true;
                    }
                    Err(e) => {
                        counters.write_errors.fetch_add(1, Ordering::Relaxed);
                        eprintln!("agent-ops: T3 write failed: {e}");
                    }
                }
            }
            Ok(WriteOp::RebuildSkillDay { first_ms, today_ms }) => {
                if let Err(e) = store.rebuild_skill_day(first_ms, today_ms) {
                    counters.write_errors.fetch_add(1, Ordering::Relaxed);
                    eprintln!("agent-ops: skill_day rebuild failed: {e}");
                } else {
                    dirty_cache = true;
                }
            }
            Ok(WriteOp::InsertPrqSpans(spans)) => match store.insert_prq_spans(&spans) {
                Ok(n) => {
                    counters.written_rows.fetch_add(n as u64, Ordering::Relaxed);
                    if n > 0 {
                        dirty_cache = true;
                    }
                }
                Err(e) => {
                    counters.write_errors.fetch_add(1, Ordering::Relaxed);
                    eprintln!("agent-ops: PRQ write failed: {e}");
                }
            },
            Ok(WriteOp::ImportOpencode(records)) => match store.import_opencode(&records) {
                Ok(n) => {
                    counters.written_rows.fetch_add(n as u64, Ordering::Relaxed);
                    if n > 0 {
                        dirty_cache = true;
                    }
                }
                Err(e) => {
                    counters.write_errors.fetch_add(1, Ordering::Relaxed);
                    eprintln!("agent-ops: OpenCode write failed: {e}");
                }
            },
            Ok(WriteOp::SetAuditFeedback { id, feedback, note }) => {
                match store.set_audit_feedback(id, feedback.as_deref(), note.as_deref()) {
                    Ok(_) => dirty_cache = true,
                    Err(e) => {
                        counters.write_errors.fetch_add(1, Ordering::Relaxed);
                        eprintln!("agent-ops: audit feedback write failed: {e}");
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if pending.rows() == 0 && dirty_cache {
                    store.shrink_memory();
                    dirty_cache = false;
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                flush(&mut pending, &mut store, &mut dirty_cache);
                return;
            }
        }
        if pending.rows() >= FLUSH_ROWS || last_flush.elapsed() >= cfg.flush_interval {
            flush(&mut pending, &mut store, &mut dirty_cache);
            last_flush = Instant::now();
        }
        if last_prune.elapsed() >= PRUNE_EVERY {
            match store.prune(crate::now_ms(), &cfg.retention) {
                Ok(s) if s.events + s.metric_points + s.spans + s.minute_rows + s.hour_rows > 0 => {
                    eprintln!("agent-ops: pruned {s:?}")
                }
                Ok(_) => {}
                Err(e) => eprintln!("agent-ops: prune failed: {e}"),
            }
            dirty_cache = false;
            last_prune = Instant::now();
        }
    }
}

struct Grpc(App);

#[tonic::async_trait]
impl LogsService for Grpc {
    async fn export(&self, r: tonic::Request<ExportLogsServiceRequest>) -> Result<tonic::Response<ExportLogsServiceResponse>, tonic::Status> {
        if self.0.logs(r.get_ref()) {
            Ok(tonic::Response::new(ExportLogsServiceResponse { partial_success: None }))
        } else {
            Err(tonic::Status::unavailable("writer busy, retry"))
        }
    }
}

#[tonic::async_trait]
impl MetricsService for Grpc {
    async fn export(&self, r: tonic::Request<ExportMetricsServiceRequest>) -> Result<tonic::Response<ExportMetricsServiceResponse>, tonic::Status> {
        if self.0.metrics(r.get_ref()) {
            Ok(tonic::Response::new(ExportMetricsServiceResponse { partial_success: None }))
        } else {
            Err(tonic::Status::unavailable("writer busy, retry"))
        }
    }
}

#[tonic::async_trait]
impl TraceService for Grpc {
    async fn export(&self, r: tonic::Request<ExportTraceServiceRequest>) -> Result<tonic::Response<ExportTraceServiceResponse>, tonic::Status> {
        if self.0.traces(r.get_ref()) {
            Ok(tonic::Response::new(ExportTraceServiceResponse { partial_success: None }))
        } else {
            Err(tonic::Status::unavailable("writer busy, retry"))
        }
    }
}

async fn http_ingest<M: Message + Default + serde::de::DeserializeOwned>(
    a: &App, h: &HeaderMap, body: Bytes, f: impl Fn(&App, &M) -> bool,
) -> Response {
    let mime = h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next()).unwrap_or("").trim();
    let (req, response) = match mime {
        "application/json" => (serde_json::from_slice::<M>(&body).ok(), "{}"),
        "application/x-protobuf" => (M::decode(body).ok(), ""),
        _ => return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response(),
    };
    match req {
        None => (StatusCode::BAD_REQUEST, "invalid OTLP body").into_response(),
        Some(req) if f(a, &req) => (StatusCode::OK, [(header::CONTENT_TYPE, mime.to_owned())], response).into_response(),
        _ => (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "2")], "writer busy").into_response(),
    }
}

async fn v1_logs(State(a): State<App>, h: HeaderMap, body: Bytes) -> Response {
    http_ingest::<ExportLogsServiceRequest>(&a, &h, body, App::logs).await
}
async fn v1_metrics(State(a): State<App>, h: HeaderMap, body: Bytes) -> Response {
    http_ingest::<ExportMetricsServiceRequest>(&a, &h, body, App::metrics).await
}
async fn v1_traces(State(a): State<App>, h: HeaderMap, body: Bytes) -> Response {
    http_ingest::<ExportTraceServiceRequest>(&a, &h, body, App::traces).await
}

async fn guard_host(req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri().authority().map(|a| a.to_string()))
        .unwrap_or_default();
    if host_allowed(&host) {
        next.run(req).await
    } else {
        (StatusCode::FORBIDDEN, "host not allowed").into_response()
    }
}

#[derive(Deserialize)]
struct QueryBody {
    sql: String,
    #[serde(default)]
    params: std::collections::HashMap<String, String>,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
    bucket_ms: Option<i64>,
    max_rows: Option<usize>,
}

async fn api_query(State(a): State<App>, Json(q): Json<QueryBody>) -> Response {
    let Ok(_permit) = a.readers.clone().acquire_owned().await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    a.counters.queries.fetch_add(1, Ordering::Relaxed);
    let path = a.cfg.db_path.clone();
    let opts = QueryOpts {
        max_rows: q.max_rows.unwrap_or(5_000).min(50_000),
        timeout: Duration::from_secs(5),
        from_ms: q.from_ms,
        to_ms: q.to_ms,
        bucket_ms: q.bucket_ms,
        ..Default::default()
    };
    let res = tokio::task::spawn_blocking(move || {
        let conn = open_reader(&path).map_err(|e| e.to_string())?;
        run_with_params(&conn, &q.sql, &opts, &q.params).map_err(|e| e.to_string())
    })
    .await;
    match res {
        Ok(Ok(r)) => Json(r).into_response(),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "error": e }))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

fn dashboards(a: &App) -> Vec<Dashboard> {
    let (d, errs) = load_all(a.cfg.dashboards_dir.as_deref());
    for e in errs {
        eprintln!("agent-ops: dashboard skipped: {e}");
    }
    d
}

async fn api_dashboards(State(a): State<App>) -> Response {
    let list: Vec<_> = dashboards(&a).into_iter().map(|d| serde_json::json!({ "id": d.id, "title": d.title })).collect();
    Json(list).into_response()
}

async fn api_dashboard(State(a): State<App>, AxPath(id): AxPath<String>) -> Response {
    match dashboards(&a).into_iter().find(|d| d.id == id) {
        Some(d) => Json(d).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[derive(Deserialize)]
struct FeedbackBody {
    id: i64,
    feedback: Option<String>,
    note: Option<String>,
}

async fn api_audit_feedback(State(a): State<App>, Json(body): Json<FeedbackBody>) -> Response {
    let feedback = match crate::audit::validate_feedback(body.feedback.as_deref()) {
        Ok(f) => f,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": e.to_string() })),
            )
                .into_response()
        }
    };
    let note = body
        .note
        .map(|s| s.trim().chars().take(1000).collect::<String>())
        .filter(|s| !s.is_empty());
    match a.tx.try_send(WriteOp::SetAuditFeedback {
        id: body.id,
        feedback,
        note,
    }) {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "writer busy" })),
        )
            .into_response(),
    }
}

async fn api_stats(State(a): State<App>) -> Response {
    let c = &a.counters;
    let size = |p: &std::path::Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let mut wal = a.cfg.db_path.as_os_str().to_os_string();
    wal.push("-wal");
    let wal = PathBuf::from(wal);
    Json(serde_json::json!({
        "pid": std::process::id(),
        "uptime_s": a.started.elapsed().as_secs(),
        "db_path": a.cfg.db_path,
        "db_bytes": size(&a.cfg.db_path),
        "wal_bytes": size(&wal),
        "received": { "events": c.events.load(Ordering::Relaxed), "points": c.points.load(Ordering::Relaxed), "spans": c.spans.load(Ordering::Relaxed) },
        "skipped_points": c.skipped_points.load(Ordering::Relaxed),
        "rejected_batches": c.rejected_batches.load(Ordering::Relaxed),
        "written_rows": c.written_rows.load(Ordering::Relaxed),
        "write_errors": c.write_errors.load(Ordering::Relaxed),
        "queries": c.queries.load(Ordering::Relaxed),
    }))
    .into_response()
}

const INDEX_HTML: &str = include_str!("../assets/index.html");
const UI_CSS: &str = include_str!("../assets/ui.css");
const ECHARTS_JS_GZ: &[u8] = include_bytes!("../assets/echarts.min.js.gz");

async fn index() -> Response {
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")], INDEX_HTML).into_response()
}
async fn ui_css() -> Response {
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")], UI_CSS).into_response()
}
async fn echarts() -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/javascript"),
            (header::CONTENT_ENCODING, "gzip"),
            (header::VARY, "Accept-Encoding"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        ECHARTS_JS_GZ,
    )
        .into_response()
}

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! { _ = ctrl_c => {}, _ = term.recv() => {} }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
}

pub async fn serve(cfg: Config) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    for a in [cfg.grpc_addr, cfg.http_addr, cfg.ui_addr] {
        ensure_loopback(a, cfg.allow_remote)?;
    }
    let store = Store::open(&cfg.db_path)?;
    let cfg = Arc::new(cfg);
    let counters = Arc::new(Counters::default());
    let queued_rows = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = sync_channel::<WriteOp>(CHANNEL_OPS);
    let writer = {
        let (cfg, counters, queued_rows) = (cfg.clone(), counters.clone(), queued_rows.clone());
        std::thread::Builder::new()
            .name("agent-ops-writer".into())
            .spawn(move || writer_loop(store, rx, queued_rows, cfg, counters))?
    };
    let local_tx = tx.clone();
    let app = App {
        tx,
        queued_rows,
        cfg: cfg.clone(),
        counters,
        readers: Arc::new(Semaphore::new(READERS)),
        started: Instant::now(),
    };

    let otlp_http = Router::new()
        .route("/v1/logs", post(v1_logs))
        .route("/v1/metrics", post(v1_metrics))
        .route("/v1/traces", post(v1_traces))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(middleware::from_fn(guard_host))
        .with_state(app.clone());
    let ui = Router::new()
        .route("/", get(index))
        .route("/otel", get(|| async { axum::response::Html(include_str!("../assets/otel.html")) }))
        .route("/traces", get(|| async { axum::response::Html(include_str!("../assets/traces.html")) }))
        .route("/audit", get(|| async { axum::response::Html(include_str!("../assets/audit.html")) }))
        .route("/assets/ui.css", get(ui_css))
        .route("/assets/echarts.min.js", get(echarts))
        .route("/api/query", post(api_query))
        .route("/api/audit/feedback", post(api_audit_feedback))
        .route("/api/dashboards", get(api_dashboards))
        .route("/api/dashboards/{id}", get(api_dashboard))
        .route("/api/stats", get(api_stats))
        .layer(DefaultBodyLimit::max(256 * 1024))
        .layer(middleware::from_fn(guard_host))
        .with_state(app.clone());

    let http_l = tokio::net::TcpListener::bind(cfg.http_addr).await?;
    let ui_l = tokio::net::TcpListener::bind(cfg.ui_addr).await?;
    println!(
        "agent-ops {}\n  OTLP gRPC : {}\n  OTLP HTTP : http://{}\n  dashboard : http://{}\n  database  : {}",
        env!("CARGO_PKG_VERSION"),
        cfg.grpc_addr,
        cfg.http_addr,
        cfg.ui_addr,
        cfg.db_path.display()
    );

    let local = cfg.local.start(local_tx, cfg.retention.raw_days)?;
    let grpc_app = app.clone();
    let grpc = tonic::transport::Server::builder()
        .add_service(LogsServiceServer::new(Grpc(grpc_app.clone())).max_decoding_message_size(MAX_BODY))
        .add_service(MetricsServiceServer::new(Grpc(grpc_app.clone())).max_decoding_message_size(MAX_BODY))
        .add_service(TraceServiceServer::new(Grpc(grpc_app)).max_decoding_message_size(MAX_BODY))
        .serve_with_shutdown(cfg.grpc_addr, shutdown_signal());
    let http = axum::serve(http_l, otlp_http).with_graceful_shutdown(shutdown_signal());
    let ui = axum::serve(ui_l, ui).with_graceful_shutdown(shutdown_signal());

    let (g, h, u) = tokio::join!(grpc, http, ui);
    drop(app);
    if let Some((stop, handle)) = local {
        drop(stop);
        let _ = handle.join();
    }
    g?;
    h?;
    u?;
    // Every sender is gone once the servers and local importer stop, so the writer flushes and exits.
    let _ = writer.join();
    Ok(())
}

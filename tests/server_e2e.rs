mod common;
use common::*;

use agent_ops::server::{serve, Config};
use agent_ops::store::Retention;
use opentelemetry_proto::tonic::collector::logs::v1::logs_service_client::LogsServiceClient;
use prost::Message;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

fn http(addr: &str, host: &str, method: &str, path: &str, ctype: &str, body: &[u8]) -> (u16, String) {
    let mut c = std::net::TcpStream::connect(addr).unwrap();
    write!(c, "{method} {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
    c.write_all(body).unwrap();
    let mut buf = String::new();
    c.read_to_string(&mut buf).unwrap();
    let status = buf.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let body = buf.split_once("\r\n\r\n").map(|x| x.1.to_string()).unwrap_or_default();
    (status, body)
}

fn query_count(ui: &str, sql: &str) -> i64 {
    let q = serde_json::json!({ "sql": sql }).to_string();
    let (code, body) = http(ui, "127.0.0.1", "POST", "/api/query", "application/json", q.as_bytes());
    assert_eq!(code, 200, "{body}");
    // Bodies may be chunked; the JSON object is the part between the outer braces.
    let json = &body[body.find('{').unwrap()..=body.rfind('}').unwrap()];
    let v: serde_json::Value = serde_json::from_str(json).unwrap();
    v["rows"][0][0].as_i64().unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grpc_and_http_ingest_reach_rollups_and_the_query_api() {
    let base = 20_000 + (std::process::id() % 20_000) as u16;
    let (grpc, otlp, ui) = (format!("127.0.0.1:{base}"), format!("127.0.0.1:{}", base + 1), format!("127.0.0.1:{}", base + 2));
    let cfg = Config {
        db_path: temp_db("e2e"),
        grpc_addr: grpc.parse().unwrap(),
        http_addr: otlp.parse().unwrap(),
        ui_addr: ui.parse().unwrap(),
        allow_remote: false,
        retention: Retention::default(),
        flush_interval: Duration::from_millis(100),
        dashboards_dir: None,
        privacy: Default::default(),
    };
    tokio::spawn(serve(cfg));
    tokio::time::sleep(Duration::from_millis(300)).await;

    let now = agent_ops::now_ms();
    let mut client = LogsServiceClient::connect(format!("http://{grpc}")).await.unwrap();
    client.export(logs("claude-code", vec![cc_api_request(now, "g1", "opus", 1, 2, 3, 0.5, 100.0)])).await.unwrap();

    let body = logs("claude-code", vec![cc_api_request(now, "h1", "opus", 1, 2, 3, 0.5, 100.0)]).encode_to_vec();
    let otlp2 = otlp.clone();
    let code = tokio::task::spawn_blocking(move || http(&otlp2, "127.0.0.1", "POST", "/v1/logs", "application/x-protobuf", &body).0).await.unwrap();
    assert_eq!(code, 200);

    let ui2 = ui.clone();
    let n = tokio::task::spawn_blocking(move || {
        let t = Instant::now();
        loop {
            let n = query_count(&ui2, "SELECT sum(requests) FROM api_minute");
            if n >= 2 || t.elapsed() > Duration::from_secs(5) {
                return n;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    })
    .await
    .unwrap();
    assert_eq!(n, 2, "one request over gRPC and one over HTTP");

    let (otlp3, ui3) = (otlp.clone(), ui.clone());
    tokio::task::spawn_blocking(move || {
        assert_eq!(http(&otlp3, "127.0.0.1", "POST", "/v1/logs", "application/json", b"{}").0, 415, "JSON OTLP is not supported");
        assert_eq!(http(&ui3, "evil.example:80", "GET", "/api/stats", "text/plain", b"").0, 403, "foreign Host header");
        let q = serde_json::json!({ "sql": "DELETE FROM events" }).to_string();
        assert_eq!(http(&ui3, "localhost", "POST", "/api/query", "application/json", q.as_bytes()).0, 400);
        assert_eq!(http(&ui3, "localhost", "POST", "/api/query", "text/plain", q.as_bytes()).0, 415, "non-JSON body cannot come from a simple cross-site form");
        assert_eq!(http(&ui3, "localhost", "GET", "/", "text/plain", b"").0, 200);
    })
    .await
    .unwrap();
}

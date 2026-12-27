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

#[tokio::test]
async fn grpc_and_http_ingest_reach_rollups_and_the_query_api() {
    let base = 20_000 + (std::process::id() % 20_000) as u16;
    let (grpc, otlp, ui) = (format!("127.0.0.1:{base}"), format!("127.0.0.1:{}", base + 1), format!("127.0.0.1:{}", base + 2));
    let cfg = Config {
        local: Default::default(),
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
        assert_eq!(http(&otlp3, "127.0.0.1", "POST", "/v1/logs", "application/json", b"{").0, 400);
        assert_eq!(http(&otlp3, "127.0.0.1", "POST", "/v1/logs", "text/plain", b"{}").0, 415);
        assert_eq!(http(&ui3, "localhost", "GET", "/traces", "text/plain", b"").0, 200);
        assert_eq!(http(&ui3, "localhost", "GET", "/audit", "text/plain", b"").0, 200);
        assert_eq!(http(&ui3, "localhost", "GET", "/otel", "text/plain", b"").0, 200);
        let bad_fb = serde_json::json!({"id": 1, "feedback": "bogus"}).to_string();
        assert_eq!(http(&ui3, "localhost", "POST", "/api/audit/feedback", "application/json", bad_fb.as_bytes()).0, 400);
        let ok_fb = serde_json::json!({"id": 1, "feedback": "confirmed", "note": "checked"}).to_string();
        assert_eq!(http(&ui3, "localhost", "POST", "/api/audit/feedback", "application/json", ok_fb.as_bytes()).0, 200);
        let trace = "1234567890abcdef1234567890abcdef";
        let resource = serde_json::json!({"attributes":[{"key":"service.name","value":{"stringValue":"t3code-server"}}]});
        let span = serde_json::json!({"traceId":trace,"spanId":"1234567890abcdef","name":"test.call","startTimeUnixNano":"1700000000000000000",
            "endTimeUnixNano":"1700000000001000000","attributes":[{"key":"url.full","value":{"stringValue":"private"}},
            {"key":"orchestration_v2.thread_id","value":{"stringValue":"test-thread"}}]});
        let log = serde_json::json!({"traceId":trace,"spanId":"1234567890abcdef","severityText":"Info","body":{"stringValue":"test record"}});
        let metric = serde_json::json!({"name":"test.count","gauge":{"dataPoints":[{"timeUnixNano":"1700000000000000000","asDouble":2.0}]}});
        for (path, data) in [
            ("/v1/traces",serde_json::json!({"resourceSpans":[{"resource":resource,"scopeSpans":[{"spans":[span]}]}]})),
            ("/v1/logs",serde_json::json!({"resourceLogs":[{"resource":resource,"scopeLogs":[{"logRecords":[log]}]}]})),
            ("/v1/metrics",serde_json::json!({"resourceMetrics":[{"resource":resource,"scopeMetrics":[{"metrics":[metric]}]}]})),
        ] {
            let (code,body)=http(&otlp3,"127.0.0.1","POST",path,"application/json; charset=utf-8",data.to_string().as_bytes());
            assert_eq!(code,200,"{path}: {body}");
            assert!(body.ends_with("{}"));
        }
        let start = Instant::now();
        let sql = "SELECT count(*) FROM spans s JOIN events e ON json_extract(e.attrs,'$.trace_id')=s.trace_id
                   JOIN metric_points m ON m.service=s.service WHERE s.session_id='test-thread' AND s.attrs NOT LIKE '%private%'
                   AND m.name='test.count' AND json_extract(e.attrs,'$.severity')='Info'";
        while query_count(&ui3,sql)!=1 {
            assert!(start.elapsed()<Duration::from_secs(5),"missing JSON signals");
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(http(&ui3, "evil.example:80", "GET", "/api/stats", "text/plain", b"").0, 403, "foreign Host header");
        for (term, expected) in [("test-thread", 1), ("doesn't exist", 0), ("test-thread' OR 1=1 --", 0)] {
            let request = serde_json::json!({
                "sql": "SELECT count(*) FROM spans WHERE session_id=:filter_thread",
                "params": {"thread": term}
            });
            let (code, body) = http(&ui3, "localhost", "POST", "/api/query", "application/json", request.to_string().as_bytes());
            assert_eq!(code, 200, "{body}");
            assert!(body.contains(&format!("\"rows\":[[{expected}]]")), "{body}");
        }
        let q = serde_json::json!({ "sql": "DELETE FROM events" }).to_string();
        assert_eq!(http(&ui3, "localhost", "POST", "/api/query", "application/json", q.as_bytes()).0, 400);
        assert_eq!(http(&ui3, "localhost", "POST", "/api/query", "text/plain", q.as_bytes()).0, 415, "non-JSON body cannot come from a simple cross-site form");
        assert_eq!(http(&ui3, "localhost", "GET", "/", "text/plain", b"").0, 200);
        // Verify pre-compressed ECharts bundle serves valid gzip bytes.
        let mut c = std::net::TcpStream::connect(&ui3).unwrap();
        write!(c, "GET /assets/echarts.min.js HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
        let mut raw = Vec::new();
        c.read_to_end(&mut raw).unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let hdr = std::str::from_utf8(&raw[..split]).unwrap().to_ascii_lowercase();
        assert!(hdr.starts_with("http/1.1 200"), "{hdr}");
        assert!(hdr.contains("content-encoding: gzip"), "{hdr}");
        assert_eq!(&raw[split + 4..split + 6], &[0x1f, 0x8b]);
    })
    .await
    .unwrap();
}

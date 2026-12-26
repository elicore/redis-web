mod support;

use redis_web_runtime::handler::parse_info_output;
use reqwest::Client;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use support::router_harness::{functional_config, FunctionalServer};
use support::stub_executor::ScriptedStubExecutor;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[test]
fn test_parse_info_output() {
    let input = "
# Server
redis_version:7.2.3
uptime_in_seconds:3600

# Clients
connected_clients:1
";
    let expected = json!({
        "redis_version": "7.2.3",
        "uptime_in_seconds": "3600",
        "connected_clients": "1"
    });
    assert_eq!(parse_info_output(input), expected);
}

#[test]
fn test_parse_info_output_empty() {
    assert_eq!(parse_info_output(""), json!({}));
}

#[test]
fn test_parse_info_output_no_colon() {
    let input = "invalid line\nkey:value";
    let expected = json!({"key": "value"});
    assert_eq!(parse_info_output(input), expected);
}

#[tokio::test]
async fn test_etag_if_none_match_across_json_text_and_raw_formats() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let server = FunctionalServer::spawn(functional_config(), executor).await;
    let client = Client::new();

    let _ = client
        .get(format!("http://{}/SET/etag_key/foo", server.addr))
        .send()
        .await
        .unwrap();

    for (path, expected_body) in [
        ("GET/etag_key", None),
        ("GET/etag_key.txt", Some("foo")),
        ("GET/etag_key.raw", Some("$3\r\nfoo\r\n")),
    ] {
        let first = client
            .get(format!("http://{}/{}", server.addr, path))
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), reqwest::StatusCode::OK, "{path}");
        let etag = first
            .headers()
            .get("ETag")
            .unwrap_or_else(|| panic!("missing ETag for {path}"))
            .clone();
        if let Some(expected_body) = expected_body {
            assert_eq!(first.text().await.unwrap(), expected_body, "{path}");
        }

        let not_modified = client
            .get(format!("http://{}/{}", server.addr, path))
            .header("If-None-Match", etag)
            .send()
            .await
            .unwrap();
        assert_eq!(
            not_modified.status(),
            reqwest::StatusCode::NOT_MODIFIED,
            "{path}"
        );
    }
}

#[tokio::test]
async fn test_invalid_etag_header_does_not_panic_or_match_etag() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let server = FunctionalServer::spawn(functional_config(), executor).await;

    let mut stream = TcpStream::connect(server.addr).await.unwrap();
    stream
        .write_all(b"GET /GET/key HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: \xff\r\n\r\n")
        .await
        .unwrap();
    let mut buf = vec![0u8; 1024];
    let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf))
        .await
        .expect("server did not respond")
        .unwrap_or(0);
    let response = String::from_utf8_lossy(&buf[..n]);
    assert!(
        response.starts_with("HTTP/1.1 200") || response.starts_with("HTTP/1.1 400"),
        "expected a normal error/success response for invalid header, got: {response:?}"
    );
    assert!(
        !response.starts_with("HTTP/1.1 304"),
        "invalid If-None-Match must not match an ETag: {response:?}"
    );
}

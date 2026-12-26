mod support;

use redis_web_core::config::CorsConfig;
use reqwest::Client;
use std::sync::Arc;
use support::process_harness::parse_jsonp_body;
use support::router_harness::{functional_config, FunctionalServer};
use support::stub_executor::ScriptedStubExecutor;

#[tokio::test]
async fn test_options_headers_contract() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let server = FunctionalServer::spawn(functional_config(), executor).await;
    let client = Client::new();

    let resp = client
        .request(reqwest::Method::OPTIONS, format!("http://{}/", server.addr))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert!(resp.headers().get("Access-Control-Allow-Methods").is_some());
}

#[tokio::test]
async fn test_request_body_size_limit() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let mut cfg = functional_config();
    cfg.http_max_request_size = Some(1024);
    let server = FunctionalServer::spawn(cfg, executor).await;
    let client = Client::new();

    let payload = vec![b'A'; 4096];
    let resp = client
        .put(format!("http://{}/SET/too_big", server.addr))
        .body(payload)
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn test_content_type_override_and_jsonp_raw_exclusion() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let server = FunctionalServer::spawn(functional_config(), executor).await;
    let client = Client::new();

    let _ = client
        .get(format!("http://{}/SET/hello/world", server.addr))
        .send()
        .await
        .unwrap();

    let resp = client
        .get(format!(
            "http://{}/GET/hello?type=application/pdf",
            server.addr
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.headers()[reqwest::header::CONTENT_TYPE],
        "application/pdf"
    );

    let resp = client
        .get(format!("http://{}/GET/hello?jsonp=myFn", server.addr))
        .send()
        .await
        .unwrap();
    let body = resp.text().await.unwrap();
    let (cb, json) = parse_jsonp_body(&body);
    assert_eq!(cb, "myFn");
    assert_eq!(json["GET"], "world");

    let resp = client
        .get(format!("http://{}/GET/hello.raw?jsonp=myFn", server.addr))
        .send()
        .await
        .unwrap();
    let body = resp.text().await.unwrap();
    assert_eq!(body, "$5\r\nworld\r\n");
}

#[tokio::test]
async fn test_etag_positive_and_negative_paths() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let server = FunctionalServer::spawn(functional_config(), executor).await;
    let client = Client::new();

    let _ = client
        .get(format!("http://{}/SET/etag_key/foo", server.addr))
        .send()
        .await
        .unwrap();

    let first = client
        .get(format!("http://{}/GET/etag_key", server.addr))
        .send()
        .await
        .unwrap();
    let etag = first.headers().get("ETag").unwrap().clone();

    let not_modified = client
        .get(format!("http://{}/GET/etag_key", server.addr))
        .header("If-None-Match", etag.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(not_modified.status(), reqwest::StatusCode::NOT_MODIFIED);

    let _ = client
        .get(format!("http://{}/SET/etag_key/bar", server.addr))
        .send()
        .await
        .unwrap();

    let changed = client
        .get(format!("http://{}/GET/etag_key", server.addr))
        .header("If-None-Match", etag)
        .send()
        .await
        .unwrap();
    assert_eq!(changed.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn test_type_parameter_rejects_header_injection_and_html() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let server = FunctionalServer::spawn(functional_config(), executor).await;
    let client = Client::new();

    let resp = client
        .get(format!("http://{}/SET/k/x.txt?type=%0d%0afoo", server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    let resp = client
        .get(format!("http://{}/GET/k", server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    let resp = client
        .get(format!("http://{}/GET/k?type=text/html", server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_ne!(
        resp.headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/html")
    );
}

#[tokio::test]
async fn test_jsonp_rejects_invalid_callbacks_but_accepts_identifiers() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let server = FunctionalServer::spawn(functional_config(), executor).await;
    let client = Client::new();

    let _ = client
        .get(format!("http://{}/SET/k/v", server.addr))
        .send()
        .await
        .unwrap();

    for query in ["jsonp=alert(1)", "callback=alert(1)"] {
        let resp = client
            .get(format!("http://{}/GET/k?{}", server.addr, query))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST, "{query}");
        let body = resp.text().await.unwrap();
        assert!(
            !body.contains("alert(1)"),
            "leaked callback in body: {body}"
        );
    }

    let resp = client
        .get(format!("http://{}/GET/k?jsonp=my.cb_$1", server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body = resp.text().await.unwrap();
    let (cb, json) = parse_jsonp_body(&body);
    assert_eq!(cb, "my.cb_$1");
    assert_eq!(json["GET"], "v");
}

#[tokio::test]
async fn test_nosniff_and_no_wildcard_cors_by_default() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let server = FunctionalServer::spawn(functional_config(), executor).await;
    let client = Client::new();

    let resp = client
        .get(format!("http://{}/GET/k", server.addr))
        .header("Origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("X-Content-Type-Options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert!(resp
        .headers()
        .get(reqwest::header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .is_none());

    let resp = client
        .request(reqwest::Method::OPTIONS, format!("http://{}/", server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("X-Content-Type-Options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert!(resp
        .headers()
        .get(reqwest::header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .is_none());
}

#[tokio::test]
async fn test_cross_origin_state_changing_command_requires_custom_header() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let server = FunctionalServer::spawn(functional_config(), executor.clone()).await;
    let client = Client::new();

    let resp = client
        .get(format!("http://{}/FLUSHALL", server.addr))
        .header("Origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    assert!(resp
        .headers()
        .get(reqwest::header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .is_none());
    assert!(executor.seen_requests().await.is_empty());

    let resp = client
        .get(format!("http://{}/FLUSHALL", server.addr))
        .header("Origin", "https://evil.example")
        .header("X-Requested-With", "redis-web")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(executor.seen_requests().await.len(), 1);

    let resp = client
        .get(format!("http://{}/GET/k", server.addr))
        .header("Origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn test_configured_cors_allows_selected_origin() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let mut cfg = functional_config();
    cfg.cors = Some(CorsConfig {
        allowed_origins: vec!["https://app.example".to_string()],
    });
    let server = FunctionalServer::spawn(cfg, executor).await;
    let client = Client::new();

    let resp = client
        .get(format!("http://{}/GET/k", server.addr))
        .header("Origin", "https://app.example")
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.headers()
            .get(reqwest::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("https://app.example")
    );

    let resp = client
        .get(format!("http://{}/GET/k", server.addr))
        .header("Origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert!(resp
        .headers()
        .get(reqwest::header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .is_none());
}

mod support;

#[cfg(feature = "compat")]
use redis_web_core::config::CompatHiRedisConfig;
use redis_web_core::config::{AclConfig, CorsConfig};
use reqwest::Client;
use std::sync::Arc;
use std::time::Duration;
use support::process_harness::parse_jsonp_body;
use support::router_harness::{functional_config, FunctionalServer};
use support::stub_executor::ScriptedStubExecutor;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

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
async fn test_trickled_request_body_times_out() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let mut cfg = functional_config();
    cfg.http_request_timeout_sec = Some(1);
    let server = FunctionalServer::spawn(cfg, executor).await;

    let mut stream = TcpStream::connect(server.addr).await.unwrap();
    stream
        .write_all(b"POST /SET/slow HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1000\r\n\r\nx")
        .await
        .unwrap();

    let mut buf = vec![0u8; 1024];
    let n = tokio::time::timeout(Duration::from_secs(4), stream.read(&mut buf))
        .await
        .expect("server did not respond to trickled request")
        .unwrap_or(0);
    let response = String::from_utf8_lossy(&buf[..n]);
    assert!(
        response.starts_with("HTTP/1.1 408"),
        "expected 408 Request Timeout, got: {response:?}"
    );
}

#[tokio::test]
async fn test_header_read_timeout_closes_slow_client() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let mut cfg = functional_config();
    cfg.http_header_read_timeout_sec = Some(1);
    let server = FunctionalServer::spawn(cfg, executor).await;

    let mut stream = TcpStream::connect(server.addr).await.unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n")
        .await
        .unwrap();

    let mut buf = vec![0u8; 1024];
    let result = tokio::time::timeout(Duration::from_secs(4), stream.read(&mut buf))
        .await
        .expect("server did not close connection after header read timeout");
    assert!(
        matches!(result, Ok(0) | Err(_)),
        "expected closed connection, got: {result:?}"
    );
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

#[tokio::test]
async fn test_sec_fetch_site_blocks_cross_origin_and_same_site_state_changes() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let server = FunctionalServer::spawn(functional_config(), executor.clone()).await;
    let client = Client::new();

    for site in ["cross-site", "same-site", "cross-origin"] {
        let resp = client
            .get(format!("http://{}/FLUSHALL", server.addr))
            .header("Sec-Fetch-Site", site)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN, "{site}");
    }
    assert!(executor.seen_requests().await.is_empty());

    let resp = client
        .get(format!("http://{}/FLUSHALL", server.addr))
        .header("Sec-Fetch-Site", "same-origin")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn test_post_state_changing_path_blocked_cross_origin() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let server = FunctionalServer::spawn(functional_config(), executor.clone()).await;
    let client = Client::new();

    let resp = client
        .post(format!("http://{}/SET/k", server.addr))
        .header("Origin", "https://evil.example")
        .body("v")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    assert!(executor.seen_requests().await.is_empty());

    let resp = client
        .post(format!("http://{}/SET/k", server.addr))
        .header("Sec-Fetch-Site", "same-site")
        .body("v")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    assert!(executor.seen_requests().await.is_empty());

    let resp = client
        .post(format!("http://{}/SET/k", server.addr))
        .header("Origin", "https://evil.example")
        .header("X-Requested-With", "redis-web")
        .body("v")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(executor.seen_requests().await.len(), 1);
}

#[tokio::test]
async fn test_wildcard_cors_blocks_cross_origin_state_changes_even_with_header() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let mut cfg = functional_config();
    cfg.cors = Some(CorsConfig {
        allowed_origins: vec!["*".to_string()],
    });
    let server = FunctionalServer::spawn(cfg, executor.clone()).await;
    let client = Client::new();

    let resp = client
        .get(format!("http://{}/FLUSHALL", server.addr))
        .header("Origin", "https://evil.example")
        .header("X-Requested-With", "redis-web")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    assert!(executor.seen_requests().await.is_empty());

    let resp = client
        .get(format!("http://{}/GET/k", server.addr))
        .header("Origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(reqwest::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );
}

#[cfg(feature = "compat")]
#[tokio::test]
async fn test_compat_state_changing_routes_reject_cross_origin() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let mut cfg = functional_config();
    cfg.compat_hiredis = Some(CompatHiRedisConfig {
        enabled: true,
        path_prefix: "/__compat".to_string(),
        session_ttl_sec: 300,
        max_sessions: 1024,
        max_pipeline_commands: 256,
        max_session_creates_per_minute: 60,
    });
    let server = FunctionalServer::spawn(cfg, executor).await;
    let client = Client::new();

    let create = client
        .post(format!("http://{}/__compat/session", server.addr))
        .header("Origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::FORBIDDEN);

    let delete = client
        .delete(format!("http://{}/__compat/session/missing", server.addr))
        .header("Sec-Fetch-Site", "same-site")
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), reqwest::StatusCode::FORBIDDEN);

    let cmd = client
        .post(format!("http://{}/__compat/cmd/missing.raw", server.addr))
        .header("Origin", "https://evil.example")
        .body("*1\r\n$4\r\nPING\r\n")
        .send()
        .await
        .unwrap();
    assert_eq!(cmd.status(), reqwest::StatusCode::FORBIDDEN);

    let create_with_header = client
        .post(format!("http://{}/__compat/session", server.addr))
        .header("Origin", "https://evil.example")
        .header("X-Requested-With", "redis-web")
        .send()
        .await
        .unwrap();
    assert!(matches!(
        create_with_header.status(),
        reqwest::StatusCode::CREATED | reqwest::StatusCode::SERVICE_UNAVAILABLE
    ));
}

#[tokio::test]
async fn test_cors_middleware_sets_vary_origin_when_active() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let mut cfg = functional_config();
    cfg.cors = Some(CorsConfig {
        allowed_origins: vec!["https://app.example".to_string()],
    });
    let server = FunctionalServer::spawn(cfg, executor).await;
    let client = Client::new();

    for origin in [
        Some("https://app.example"),
        Some("https://evil.example"),
        None,
    ] {
        let mut req = client.get(format!("http://{}/GET/k", server.addr));
        if let Some(origin) = origin {
            req = req.header("Origin", origin);
        }
        let resp = req.send().await.unwrap();
        let vary = resp
            .headers()
            .get(reqwest::header::VARY)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            vary.split(',')
                .any(|v| v.trim().eq_ignore_ascii_case("origin")),
            "expected Vary: Origin for origin={origin:?}, got {vary:?}"
        );
    }
}

#[tokio::test]
async fn test_expanded_read_only_allowlist_stays_accessible_cross_origin() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let server = FunctionalServer::spawn(functional_config(), executor.clone()).await;
    let client = Client::new();

    for command in [
        "SINTER",
        "SUNION",
        "SDIFF",
        "SINTERCARD",
        "ZDIFF",
        "ZINTER",
        "ZUNION",
        "OBJECT",
        "PUBSUB",
        "XINFO",
        "TOUCH",
        "ROLE",
    ] {
        let resp = client
            .get(format!("http://{}/{}", server.addr, command))
            .header("Origin", "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK, "{command}");
    }
}

#[tokio::test]
async fn test_commands_with_state_changing_subcommands_require_csrf_header_cross_origin() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let server = FunctionalServer::spawn(functional_config(), executor).await;
    let client = Client::new();

    for command in ["CLIENT", "LATENCY", "MEMORY", "SLOWLOG"] {
        let denied = client
            .get(format!("http://{}/{}", server.addr, command))
            .header("Origin", "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(
            denied.status(),
            reqwest::StatusCode::FORBIDDEN,
            "{command} must require CSRF protection cross-origin"
        );

        let allowed = client
            .get(format!("http://{}/{}", server.addr, command))
            .header("Origin", "https://evil.example")
            .header("X-Requested-With", "redis-web")
            .send()
            .await
            .unwrap();
        assert_eq!(allowed.status(), reqwest::StatusCode::OK, "{command}");
    }
}

#[tokio::test]
async fn test_png_extension_content_type_on_success_and_json_error_unchanged() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let server = FunctionalServer::spawn(functional_config(), executor).await;
    let client = Client::new();

    let png_bytes = b"\x89PNG\r\n\x1a\nstub-png-bytes".to_vec();
    let set = client
        .put(format!("http://{}/SET/logo", server.addr))
        .body(png_bytes.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(set.status(), reqwest::StatusCode::OK);

    let resp = client
        .get(format!("http://{}/GET/logo.png", server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(resp.headers()[reqwest::header::CONTENT_TYPE], "image/png");
    let etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .expect("png response should include an ETag")
        .clone();
    assert_eq!(resp.bytes().await.unwrap().as_ref(), png_bytes.as_slice());

    let not_modified = client
        .get(format!("http://{}/GET/logo.png", server.addr))
        .header(reqwest::header::IF_NONE_MATCH, etag)
        .send()
        .await
        .unwrap();
    assert_eq!(not_modified.status(), reqwest::StatusCode::NOT_MODIFIED);
    assert!(
        not_modified
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .is_none(),
        "304 responses must not receive an extension-derived image/png content type"
    );

    let non_string = client
        .get(format!("http://{}/LRANGE/logo.png", server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(
        non_string.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        non_string.headers()[reqwest::header::CONTENT_TYPE],
        "application/json"
    );

    let override_resp = client
        .get(format!(
            "http://{}/GET/logo.png?type=application/pdf",
            server.addr
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(
        override_resp.headers()[reqwest::header::CONTENT_TYPE],
        "application/pdf"
    );

    let mut denied_cfg = functional_config();
    denied_cfg.acl = Some(vec![AclConfig {
        http_basic_auth: None,
        ip: None,
        enabled: None,
        disabled: Some(vec!["GET".to_string()]),
    }]);
    let denied = FunctionalServer::spawn(denied_cfg, Arc::new(ScriptedStubExecutor::new())).await;
    let error = client
        .get(format!("http://{}/GET/logo.png", denied.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(error.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(
        error.headers()[reqwest::header::CONTENT_TYPE],
        "application/json"
    );
}

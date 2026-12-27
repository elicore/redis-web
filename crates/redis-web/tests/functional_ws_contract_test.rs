mod support;

use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use std::time::Duration;
use support::router_harness::{functional_config, FunctionalServer};
use support::stub_executor::ScriptedStubExecutor;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::Message;

#[tokio::test]
async fn test_raw_ws_invalid_resp_returns_err_without_redis() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let mut cfg = functional_config();
    cfg.websockets = true;
    let server = FunctionalServer::spawn(cfg, executor).await;

    let url = format!("ws://{}/.raw", server.addr);
    let (mut ws_stream, _) = connect_async(url).await.unwrap();

    ws_stream
        .send(Message::Text("NOT_RESP\r\n".into()))
        .await
        .unwrap();

    let msg = ws_stream.next().await.unwrap().unwrap();
    let data = msg.into_data();
    assert!(
        data.starts_with(b"-ERR"),
        "expected RESP error, got: {:?}",
        data
    );
}

#[tokio::test]
async fn test_raw_ws_rejects_oversized_buffer_and_closes() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let mut cfg = functional_config();
    cfg.websockets = true;
    cfg.http_max_request_size = Some(64);
    let server = FunctionalServer::spawn(cfg, executor).await;

    let url = format!("ws://{}/.raw", server.addr);
    let (mut ws_stream, _) = connect_async(url).await.unwrap();

    // First frame is an incomplete RESP command. The second pushes the unsent
    // accumulation past the configured cap before any complete command exists.
    ws_stream
        .send(Message::Binary(
            b"*2\r\n$4\r\nECHO\r\n$100\r\n".to_vec().into(),
        ))
        .await
        .unwrap();
    ws_stream
        .send(Message::Binary(vec![b'a'; 50].into()))
        .await
        .unwrap();

    let first = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
        .await
        .expect("server did not close oversized websocket buffer");
    match first {
        Some(Ok(Message::Close(Some(frame)))) => {
            assert_eq!(u16::from(frame.code), 1009);
        }
        other => panic!("expected close frame with code 1009, got: {other:?}"),
    }

    let ended = tokio::time::timeout(Duration::from_secs(2), ws_stream.next()).await;
    assert!(
        matches!(ended, Ok(None) | Ok(Some(Err(_)))),
        "expected closed connection, got: {ended:?}"
    );
}

#[tokio::test]
async fn test_ws_upgrades_reject_cross_origin_without_csrf_header() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let mut cfg = functional_config();
    cfg.websockets = true;
    let server = FunctionalServer::spawn(cfg, executor).await;

    for path in [".json", ".raw"] {
        let mut request = format!("ws://{}/{path}", server.addr)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("origin", "https://evil.example".parse().unwrap());
        let result = connect_async(request).await;
        let response = match result {
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => response,
            other => panic!("expected HTTP 403 for cross-origin {path} upgrade, got {other:?}"),
        };
        assert_eq!(
            response.status(),
            reqwest::StatusCode::FORBIDDEN,
            "{path} cross-origin upgrade must be rejected"
        );

        let mut request = format!("ws://{}/{path}", server.addr)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("sec-fetch-site", "same-site".parse().unwrap());
        let result = connect_async(request).await;
        let response = match result {
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => response,
            other => panic!("expected HTTP 403 for same-site {path} upgrade, got {other:?}"),
        };
        assert_eq!(
            response.status(),
            reqwest::StatusCode::FORBIDDEN,
            "{path} same-site upgrade must be rejected"
        );
    }
}

#[tokio::test]
async fn test_ws_upgrade_allows_cross_origin_with_csrf_header() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let mut cfg = functional_config();
    cfg.websockets = true;
    let server = FunctionalServer::spawn(cfg, executor).await;

    for path in [".json", ".raw"] {
        let mut request = format!("ws://{}/{path}", server.addr)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("origin", "https://app.example".parse().unwrap());
        request
            .headers_mut()
            .insert("x-requested-with", "redis-web".parse().unwrap());
        let (mut ws_stream, _) = connect_async(request)
            .await
            .unwrap_or_else(|error| panic!("{path} upgrade with CSRF header failed: {error}"));

        if path == ".json" {
            ws_stream
                .send(Message::Text(r#"["PING"]"#.into()))
                .await
                .unwrap();
        } else {
            ws_stream
                .send(Message::Binary(b"*1\r\n$4\r\nPING\r\n".to_vec().into()))
                .await
                .unwrap();
        }
        let msg = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
            .await
            .expect("timed out waiting for WS response")
            .expect("WS stream ended")
            .expect("WS response error");
        assert!(
            !msg.into_data().is_empty(),
            "{path} should respond after allowed upgrade"
        );
    }
}

#[tokio::test]
async fn test_ws_upgrade_allows_explicitly_allowed_origin_without_header() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let mut cfg = functional_config();
    cfg.websockets = true;
    cfg.cors = Some(redis_web_core::config::CorsConfig {
        allowed_origins: vec!["https://app.example".to_string()],
    });
    let server = FunctionalServer::spawn(cfg, executor).await;

    for path in [".json", ".raw"] {
        let mut denied = format!("ws://{}/{path}", server.addr)
            .into_client_request()
            .unwrap();
        denied
            .headers_mut()
            .insert("origin", "https://evil.example".parse().unwrap());
        let response = match connect_async(denied).await {
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => response,
            other => panic!("expected 403 for disallowed origin on {path}, got {other:?}"),
        };
        assert_eq!(
            response.status(),
            reqwest::StatusCode::FORBIDDEN,
            "{path} must reject origins outside cors.allowed_origins"
        );

        let mut request = format!("ws://{}/{path}", server.addr)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("origin", "https://app.example".parse().unwrap());
        let (mut ws_stream, _) = connect_async(request)
            .await
            .unwrap_or_else(|error| panic!("{path} allowed-origin upgrade failed: {error}"));

        if path == ".json" {
            ws_stream
                .send(Message::Text(r#"["PING"]"#.into()))
                .await
                .unwrap();
        } else {
            ws_stream
                .send(Message::Binary(b"*1\r\n$4\r\nPING\r\n".to_vec().into()))
                .await
                .unwrap();
        }
        let msg = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
            .await
            .expect("timed out waiting for WS response")
            .expect("WS stream ended")
            .expect("WS response error");
        assert!(
            !msg.into_data().is_empty(),
            "{path} should respond after allowed-origin upgrade without X-Requested-With"
        );
    }
}

mod support;

use base64::{engine::general_purpose, Engine as _};
use futures_util::{SinkExt, StreamExt};
use redis_web_core::config::AclConfig;
#[cfg(feature = "compat")]
use redis_web_core::config::CompatHiRedisConfig;
use reqwest::Client;
use std::sync::Arc;
use support::router_harness::{functional_config, FunctionalServer};
use support::stub_executor::ScriptedStubExecutor;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::Message;

fn deny_flushall_and_subscribe() -> AclConfig {
    AclConfig {
        http_basic_auth: None,
        ip: None,
        enabled: None,
        disabled: Some(vec!["FLUSHALL".to_string(), "SUBSCRIBE".to_string()]),
    }
}

fn auth_allowlist() -> Vec<AclConfig> {
    vec![
        AclConfig {
            http_basic_auth: None,
            ip: None,
            enabled: None,
            disabled: Some(vec!["*".to_string()]),
        },
        AclConfig {
            http_basic_auth: Some("user:password".to_string()),
            ip: None,
            enabled: Some(vec!["*".to_string()]),
            disabled: None,
        },
    ]
}

fn basic_auth_header(user: &str, credential: &str) -> String {
    format!(
        "Basic {}",
        general_purpose::STANDARD.encode(format!("{user}:{credential}"))
    )
}

fn resp_command(parts: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(format!("*{}\r\n", parts.len()).as_bytes());
    for part in parts {
        out.extend_from_slice(format!("${}\r\n", part.len()).as_bytes());
        out.extend_from_slice(part.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out
}

#[tokio::test]
async fn test_http_ws_json_and_ws_raw_deny_disabled_commands() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let mut cfg = functional_config();
    cfg.acl = Some(vec![deny_flushall_and_subscribe()]);

    let server = FunctionalServer::spawn(cfg, executor.clone()).await;

    let client = Client::new();
    let resp = client
        .get(format!("http://{}/FLUSHALL", server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    let (mut ws_json, _) = connect_async(format!("ws://{}/.json", server.addr))
        .await
        .unwrap();
    ws_json
        .send(Message::Text(r#"["FLUSHALL"]"#.into()))
        .await
        .unwrap();
    let msg = ws_json.next().await.unwrap().unwrap();
    let body = String::from_utf8(msg.into_data().to_vec()).unwrap();
    assert!(
        body.contains("Forbidden"),
        "expected forbidden error over WS JSON, got: {body}"
    );

    let (mut ws_raw, _) = connect_async(format!("ws://{}/.raw", server.addr))
        .await
        .unwrap();
    ws_raw
        .send(Message::Binary(resp_command(&["FLUSHALL"]).into()))
        .await
        .unwrap();
    let msg = ws_raw.next().await.unwrap().unwrap();
    assert_eq!(msg.into_data().as_ref(), b"-ERR forbidden\r\n");

    assert!(
        executor.seen_requests().await.is_empty(),
        "denied commands must not reach the executor"
    );
}

#[tokio::test]
async fn test_ws_json_and_ws_raw_deny_subscribe() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let mut cfg = functional_config();
    cfg.acl = Some(vec![deny_flushall_and_subscribe()]);

    let server = FunctionalServer::spawn(cfg, executor).await;

    let (mut ws_json, _) = connect_async(format!("ws://{}/.json", server.addr))
        .await
        .unwrap();
    ws_json
        .send(Message::Text(r#"["SUBSCRIBE","restricted"]"#.into()))
        .await
        .unwrap();
    let msg = ws_json.next().await.unwrap().unwrap();
    let body = String::from_utf8(msg.into_data().to_vec()).unwrap();
    assert!(
        body.contains("Forbidden"),
        "expected forbidden error for WS JSON SUBSCRIBE, got: {body}"
    );

    let (mut ws_raw, _) = connect_async(format!("ws://{}/.raw", server.addr))
        .await
        .unwrap();
    ws_raw
        .send(Message::Binary(
            resp_command(&["SUBSCRIBE", "restricted"]).into(),
        ))
        .await
        .unwrap();
    let msg = ws_raw.next().await.unwrap().unwrap();
    assert_eq!(msg.into_data().as_ref(), b"-ERR forbidden\r\n");
}

#[tokio::test]
async fn test_ws_transports_use_authorization_header_from_upgrade() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let mut cfg = functional_config();
    cfg.acl = Some(auth_allowlist());

    let server = FunctionalServer::spawn(cfg, executor.clone()).await;
    let auth = basic_auth_header("user", "password");

    let mut request = format!("ws://{}/.json", server.addr)
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("authorization", auth.parse().unwrap());
    let (mut ws_json, _) = connect_async(request).await.unwrap();
    ws_json
        .send(Message::Text(r#"["PING"]"#.into()))
        .await
        .unwrap();
    let msg = ws_json.next().await.unwrap().unwrap();
    let body = String::from_utf8(msg.into_data().to_vec()).unwrap();
    assert!(
        !body.contains("Forbidden"),
        "authenticated WS JSON request should be allowed, got: {body}"
    );

    let mut request = format!("ws://{}/.raw", server.addr)
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("authorization", auth.parse().unwrap());
    let (mut ws_raw, _) = connect_async(request).await.unwrap();
    ws_raw
        .send(Message::Binary(resp_command(&["PING"]).into()))
        .await
        .unwrap();
    let msg = ws_raw.next().await.unwrap().unwrap();
    assert_ne!(msg.into_data().as_ref(), b"-ERR forbidden\r\n");

    assert!(
        !executor.seen_requests().await.is_empty(),
        "authenticated WS commands should reach the executor"
    );
}

#[tokio::test]
async fn test_http_subscribe_denies_disabled_subscribe_command() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let mut cfg = functional_config();
    cfg.acl = Some(vec![deny_flushall_and_subscribe()]);

    let server = FunctionalServer::spawn(cfg, executor).await;
    let client = Client::new();

    let resp = client
        .get(format!("http://{}/SUBSCRIBE/restricted", server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
}

#[cfg(feature = "compat")]
#[tokio::test]
async fn test_compat_session_endpoints_require_acl_auth() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let mut cfg = functional_config();
    cfg.acl = Some(auth_allowlist());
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
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::FORBIDDEN);

    let stream = client
        .get(format!(
            "http://{}/__compat/stream/missing.raw",
            server.addr
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), reqwest::StatusCode::FORBIDDEN);

    let delete = client
        .delete(format!("http://{}/__compat/session/missing", server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), reqwest::StatusCode::FORBIDDEN);

    let ws = connect_async(format!("ws://{}/__compat/ws/missing", server.addr)).await;
    let response = match ws {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => response,
        other => panic!("expected HTTP error for unauthenticated compat websocket, got {other:?}"),
    };
    assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);

    let auth = basic_auth_header("user", "password");
    let create_allowed = client
        .post(format!("http://{}/__compat/session", server.addr))
        .header("authorization", &auth)
        .send()
        .await
        .unwrap();
    assert!(
        matches!(
            create_allowed.status(),
            reqwest::StatusCode::CREATED | reqwest::StatusCode::SERVICE_UNAVAILABLE
        ),
        "authenticated create should pass ACL and only fail if Redis is unavailable; got {:?}",
        create_allowed.status()
    );

    let stream_allowed = client
        .get(format!(
            "http://{}/__compat/stream/missing.raw",
            server.addr
        ))
        .header("authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(stream_allowed.status(), reqwest::StatusCode::NOT_FOUND);

    let delete_allowed = client
        .delete(format!("http://{}/__compat/session/missing", server.addr))
        .header("authorization", auth)
        .send()
        .await
        .unwrap();
    assert_eq!(delete_allowed.status(), reqwest::StatusCode::NOT_FOUND);
}

#[cfg(feature = "compat")]
#[tokio::test]
async fn test_compat_session_create_is_rate_limited_per_ip() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let mut cfg = functional_config();
    cfg.compat_hiredis = Some(CompatHiRedisConfig {
        enabled: true,
        path_prefix: "/__compat".to_string(),
        session_ttl_sec: 300,
        max_sessions: 1024,
        max_pipeline_commands: 256,
        max_session_creates_per_minute: 1,
    });

    let server = FunctionalServer::spawn(cfg, executor).await;
    let client = Client::new();

    let first = client
        .post(format!("http://{}/__compat/session", server.addr))
        .send()
        .await
        .unwrap();
    assert_ne!(first.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);

    let second = client
        .post(format!("http://{}/__compat/session", server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    let body = second.text().await.unwrap();
    assert!(
        body.contains("rate limit"),
        "expected rate limit error, got: {body}"
    );
}

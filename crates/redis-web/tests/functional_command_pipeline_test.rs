#![cfg(feature = "grpc")]

mod support;

use futures_util::{SinkExt, StreamExt};
use redis_web_core::config::{AclConfig, TransportMode};
use redis_web_runtime::grpc::proto::{self, redis_gateway_client::RedisGatewayClient};
use reqwest::Client;
use std::sync::Arc;
use support::router_harness::{functional_config, FunctionalServer, GrpcFunctionalServer};
use support::stub_executor::ScriptedStubExecutor;
use tokio_stream::iter;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::protocol::Message;
use tonic::{Code, Request};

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

fn deny_flushall() -> Vec<AclConfig> {
    vec![AclConfig {
        http_basic_auth: None,
        ip: None,
        enabled: None,
        disabled: Some(vec!["FLUSHALL".to_string()]),
    }]
}

fn grpc_config(acl: Option<Vec<AclConfig>>) -> redis_web_core::config::Config {
    let mut cfg = functional_config();
    cfg.transport_mode = TransportMode::Grpc;
    cfg.acl = acl;
    cfg
}

fn http_config(acl: Option<Vec<AclConfig>>) -> redis_web_core::config::Config {
    let mut cfg = functional_config();
    cfg.acl = acl;
    cfg
}

async fn ws_json_send(addr: std::net::SocketAddr, payload: &str) -> String {
    let (mut ws, _) = connect_async(format!("ws://{}/.json", addr)).await.unwrap();
    ws.send(Message::Text(payload.into())).await.unwrap();
    let msg = ws.next().await.unwrap().unwrap();
    String::from_utf8(msg.into_data().to_vec()).unwrap()
}

async fn ws_raw_send(addr: std::net::SocketAddr, payload: Vec<u8>) -> Vec<u8> {
    let (mut ws, _) = connect_async(format!("ws://{}/.raw", addr)).await.unwrap();
    ws.send(Message::Binary(payload.into())).await.unwrap();
    let msg = ws.next().await.unwrap().unwrap();
    msg.into_data().to_vec()
}

#[tokio::test]
async fn test_command_construction_and_success_parity_across_transports() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let http_server = FunctionalServer::spawn(http_config(None), executor.clone()).await;
    let grpc_server = GrpcFunctionalServer::spawn(grpc_config(None), executor.clone()).await;
    let client = Client::new();

    let resp = client
        .get(format!("http://{}/SET/key/value", http_server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    let body = ws_json_send(http_server.addr, r#"["SET","key","value"]"#).await;
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["SET"], "OK");

    let raw = ws_raw_send(http_server.addr, resp_command(&["SET", "key", "value"])).await;
    assert_eq!(raw, b"+OK\r\n");

    let mut grpc = RedisGatewayClient::connect(format!("http://{}", grpc_server.addr))
        .await
        .unwrap();
    let reply = grpc
        .execute(proto::CommandRequest {
            command: "SET".to_string(),
            database: None,
            args: vec![b"key".to_vec(), b"value".to_vec()],
        })
        .await
        .unwrap()
        .into_inner();
    match reply.value.unwrap().kind.unwrap() {
        proto::redis_value::Kind::SimpleString(value) => assert_eq!(value, "OK"),
        other => panic!("unexpected gRPC reply: {other:?}"),
    }

    let seen = executor.seen_requests().await;
    assert_eq!(seen.len(), 4);
    for request in &seen {
        assert_eq!(request.target_database, 0);
        assert_eq!(request.command_name, "SET");
        assert_eq!(request.args, vec![b"key".to_vec(), b"value".to_vec()]);
    }

    // DB selection is carried through shared command normalization too.
    let start = seen.len();
    let resp = client
        .get(format!("http://{}/7/GET/db_key", http_server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    grpc.execute(proto::CommandRequest {
        command: "GET".to_string(),
        database: Some(7),
        args: vec![b"db_key".to_vec()],
    })
    .await
    .unwrap();

    let seen = executor.seen_requests().await;
    let db_selected = &seen[start..];
    assert_eq!(db_selected.len(), 2);
    for request in db_selected {
        assert_eq!(request.target_database, 7);
        assert_eq!(request.command_name, "GET");
        assert_eq!(request.args, vec![b"db_key".to_vec()]);
    }
    assert_eq!(db_selected[0], db_selected[1]);
}

#[tokio::test]
async fn test_acl_denial_parity_across_transports() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let acl = deny_flushall();
    let http_server =
        FunctionalServer::spawn(http_config(Some(acl.clone())), executor.clone()).await;
    let grpc_server = GrpcFunctionalServer::spawn(grpc_config(Some(acl)), executor.clone()).await;
    let client = Client::new();

    let resp = client
        .get(format!("http://{}/FLUSHALL", http_server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    let body = ws_json_send(http_server.addr, r#"["FLUSHALL"]"#).await;
    assert!(body.contains("Forbidden"), "unexpected body: {body}");

    let raw = ws_raw_send(http_server.addr, resp_command(&["FLUSHALL"])).await;
    assert_eq!(raw, b"-ERR forbidden\r\n");

    let mut grpc = RedisGatewayClient::connect(format!("http://{}", grpc_server.addr))
        .await
        .unwrap();
    let error = grpc
        .execute(proto::CommandRequest {
            command: "FLUSHALL".to_string(),
            database: None,
            args: Vec::new(),
        })
        .await
        .expect_err("denied command should fail");
    assert_eq!(error.code(), Code::PermissionDenied);
    assert!(
        executor.seen_requests().await.is_empty(),
        "denied commands must not reach the executor"
    );

    // Allowed commands still reach the executor identically after denial.
    let resp = client
        .get(format!("http://{}/PING", http_server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let _ = ws_json_send(http_server.addr, r#"["PING"]"#).await;
    let raw = ws_raw_send(http_server.addr, resp_command(&["PING"])).await;
    assert_eq!(raw, b"+OK\r\n");
    grpc.execute(proto::CommandRequest {
        command: "PING".to_string(),
        database: None,
        args: Vec::new(),
    })
    .await
    .unwrap();

    let seen = executor.seen_requests().await;
    assert_eq!(seen.len(), 4);
    assert!(seen.iter().all(|request| request.command_name == "PING"));
}

#[tokio::test]
async fn test_execution_error_mapping_parity_across_formats_and_transports() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let http_server = FunctionalServer::spawn(http_config(None), executor.clone()).await;
    let grpc_server = GrpcFunctionalServer::spawn(grpc_config(None), executor).await;
    let client = Client::new();

    let json_error = client
        .get(format!("http://{}/FAIL", http_server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(
        json_error.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(json_error
        .text()
        .await
        .unwrap()
        .contains("stub execution failure"));

    let text_error = client
        .get(format!("http://{}/FAIL.txt", http_server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(
        text_error.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(text_error.text().await.unwrap(), "stub execution failure");

    let raw_error = client
        .get(format!("http://{}/FAIL.raw", http_server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(raw_error.status(), reqwest::StatusCode::OK);
    assert_eq!(
        raw_error.text().await.unwrap(),
        "-ERR stub execution failure\r\n"
    );

    let unavailable = client
        .get(format!("http://{}/UNAVAILABLE.txt", http_server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(
        unavailable.status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );

    let ws_body = ws_json_send(http_server.addr, r#"["FAIL"]"#).await;
    assert!(
        ws_body.contains("stub execution failure"),
        "unexpected: {ws_body}"
    );

    let raw = ws_raw_send(http_server.addr, resp_command(&["FAIL"])).await;
    assert_eq!(raw, b"-ERR stub execution failure\r\n");

    let mut grpc = RedisGatewayClient::connect(format!("http://{}", grpc_server.addr))
        .await
        .unwrap();
    let error = grpc
        .execute(proto::CommandRequest {
            command: "FAIL".to_string(),
            database: None,
            args: Vec::new(),
        })
        .await
        .expect_err("failing command should return error");
    assert_eq!(error.code(), Code::Internal);
    assert!(error.message().contains("stub execution failure"));

    let unavailable = grpc
        .execute(proto::CommandRequest {
            command: "UNAVAILABLE".to_string(),
            database: None,
            args: Vec::new(),
        })
        .await
        .expect_err("unavailable command should return error");
    assert_eq!(unavailable.code(), Code::Unavailable);
}

#[tokio::test]
async fn test_grpc_stream_allowed_and_denied_parity() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let acl = deny_flushall();
    let grpc_server = GrpcFunctionalServer::spawn(grpc_config(Some(acl)), executor.clone()).await;
    let mut client = RedisGatewayClient::connect(format!("http://{}", grpc_server.addr))
        .await
        .unwrap();

    let stream = iter(vec![
        proto::StreamCommandRequest {
            correlation_id: "allowed".to_string(),
            command: Some(proto::CommandRequest {
                command: "PING".to_string(),
                database: None,
                args: Vec::new(),
            }),
        },
        proto::StreamCommandRequest {
            correlation_id: "denied".to_string(),
            command: Some(proto::CommandRequest {
                command: "FLUSHALL".to_string(),
                database: None,
                args: Vec::new(),
            }),
        },
    ]);
    let mut replies = client
        .execute_stream(Request::new(stream))
        .await
        .unwrap()
        .into_inner();

    let allowed = replies.message().await.unwrap().unwrap();
    assert!(matches!(
        allowed.result,
        Some(proto::stream_command_reply::Result::Value(_))
    ));
    let denied = replies.message().await.unwrap().unwrap();
    match denied.result {
        Some(proto::stream_command_reply::Result::Error(error)) => {
            assert_eq!(error.message, "Forbidden");
        }
        other => panic!("expected forbidden stream error, got: {other:?}"),
    }
    let seen = executor.seen_requests().await;
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].command_name, "PING");
}

#[tokio::test]
async fn test_empty_command_rejection_parity_across_transports() {
    let executor = Arc::new(ScriptedStubExecutor::new());
    let http_server = FunctionalServer::spawn(http_config(None), executor.clone()).await;
    let grpc_server = GrpcFunctionalServer::spawn(grpc_config(None), executor.clone()).await;

    let ws_json = ws_json_send(http_server.addr, "[]").await;
    assert!(ws_json.contains("Empty command"), "unexpected: {ws_json}");

    let ws_raw = ws_raw_send(http_server.addr, b"*0\r\n".to_vec()).await;
    assert_eq!(ws_raw, b"-ERR Empty command\r\n");

    let mut grpc = RedisGatewayClient::connect(format!("http://{}", grpc_server.addr))
        .await
        .unwrap();
    let error = grpc
        .execute(proto::CommandRequest {
            command: String::new(),
            database: None,
            args: Vec::new(),
        })
        .await
        .expect_err("empty command should fail");
    assert_eq!(error.code(), Code::InvalidArgument);
    assert_eq!(error.message(), "command must not be empty");

    assert!(
        executor.seen_requests().await.is_empty(),
        "empty commands must not reach the executor"
    );
}

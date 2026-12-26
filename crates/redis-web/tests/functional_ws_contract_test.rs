mod support;

use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use std::time::Duration;
use support::router_harness::{functional_config, FunctionalServer};
use support::stub_executor::ScriptedStubExecutor;
use tokio_tungstenite::connect_async;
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
        Some(Err(_)) => {}
        other => panic!("expected close frame or transport error, got: {other:?}"),
    }

    let ended = tokio::time::timeout(Duration::from_secs(2), ws_stream.next()).await;
    assert!(
        matches!(ended, Ok(None) | Ok(Some(Err(_)))),
        "expected closed connection, got: {ended:?}"
    );
}

use crate::handler::{cross_origin_request_rejected, redis_value_to_json, AppState};
use crate::pipeline::{auth_context_from_headers, CommandPipeline, CommandPipelineError};
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, State,
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use futures::{sink::SinkExt, stream::StreamExt};
use redis_web_core::interfaces::{AuthContext, ExecutableCommand};
use redis_web_core::resp::{self, ParsedCommand};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::debug;

fn ws_auth_context(addr: SocketAddr, headers: &HeaderMap) -> AuthContext {
    auth_context_from_headers(Some(addr.ip()), headers)
}

fn ws_csrf_rejected(state: &AppState, headers: &HeaderMap) -> bool {
    let wildcard_cors = state
        .cors
        .allowed_origins
        .iter()
        .any(|origin| origin == "*");
    cross_origin_request_rejected(headers, true, wildcard_cors)
}

fn cross_origin_forbidden_response() -> Response {
    (
        StatusCode::FORBIDDEN,
        axum::Json(serde_json::json!({
            "error": "Cross-origin request rejected; include the X-Requested-With header"
        })),
    )
        .into_response()
}

async fn send_ws_message(tx: &mpsc::Sender<Message>, message: Message) -> bool {
    match tx.send(message).await {
        Ok(()) => true,
        Err(_) => {
            debug!("WebSocket message dropped: receiver closed");
            false
        }
    }
}

pub(crate) async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if ws_csrf_rejected(&state, &headers) {
        return cross_origin_forbidden_response();
    }
    let auth = ws_auth_context(addr, &headers);
    ws.on_upgrade(move |socket| handle_socket(socket, state, auth))
}

async fn handle_socket(socket: WebSocket, state: Arc<AppState>, auth: AuthContext) {
    let (mut sender, mut receiver) = socket.split();
    let (tx, mut rx) = mpsc::channel::<Message>(100);

    // Spawn a task to forward messages from the mpsc channel to the websocket sender
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if sender.send(msg).await.is_err() {
                break;
            }
        }
    });

    while let Some(msg) = receiver.next().await {
        let msg = if let Ok(msg) = msg {
            msg
        } else {
            // client disconnected
            return;
        };

        if let Message::Text(text) = msg {
            // Parse message as JSON array: ["COMMAND", "arg1", "arg2"]
            if let Ok(parsed) = serde_json::from_str::<Vec<String>>(&text) {
                let parts: Vec<Vec<u8>> =
                    parsed.iter().map(|part| part.as_bytes().to_vec()).collect();
                let command = match ExecutableCommand::from_parts(state.default_database, parts) {
                    Ok(command) => command,
                    Err(_) => {
                        send_ws_message(
                            &tx,
                            Message::Text(
                                serde_json::json!({"error": "Empty command"})
                                    .to_string()
                                    .into(),
                            ),
                        )
                        .await;
                        continue;
                    }
                };
                let pipeline = CommandPipeline::from_state(&state);

                if command.command_name.eq_ignore_ascii_case("SUBSCRIBE") {
                    if matches!(
                        pipeline.authorize(&auth, &command),
                        Err(CommandPipelineError::Forbidden)
                    ) {
                        send_ws_message(
                            &tx,
                            Message::Text(
                                serde_json::json!({"error": "Forbidden"}).to_string().into(),
                            ),
                        )
                        .await;
                        continue;
                    }
                    if command.args.is_empty() {
                        continue;
                    }
                    let channel = String::from_utf8_lossy(&command.args[0]).into_owned();
                    let mut pubsub_rx = match state.pubsub.subscribe(channel).await {
                        Ok(rx) => rx,
                        Err(error) => {
                            send_ws_message(
                                &tx,
                                Message::Text(
                                    serde_json::json!({"error": error.to_string()})
                                        .to_string()
                                        .into(),
                                ),
                            )
                            .await;
                            continue;
                        }
                    };
                    let tx_clone = tx.clone();

                    // Spawn a task to forward Pub/Sub messages to the websocket
                    tokio::spawn(async move {
                        while let Ok(msg) = pubsub_rx.recv().await {
                            let response = serde_json::json!({"message": msg});
                            if !send_ws_message(
                                &tx_clone,
                                Message::Text(response.to_string().into()),
                            )
                            .await
                            {
                                break;
                            }
                        }
                    });
                    continue;
                }

                match pipeline.execute(&auth, &command).await {
                    Ok(val) => {
                        let json_val = redis_value_to_json(val);
                        let mut response = serde_json::Map::new();
                        response.insert(command.command_name, json_val);
                        let response = serde_json::Value::Object(response);
                        // Axum 0.8 requires Utf8Bytes for Message::Text; .into() handles the conversion from String.
                        send_ws_message(&tx, Message::Text(response.to_string().into())).await;
                    }
                    Err(CommandPipelineError::Forbidden) => {
                        send_ws_message(
                            &tx,
                            Message::Text(
                                serde_json::json!({"error": "Forbidden"}).to_string().into(),
                            ),
                        )
                        .await;
                    }
                    Err(CommandPipelineError::Execution(e)) => {
                        send_ws_message(
                            &tx,
                            Message::Text(
                                serde_json::json!({"error": e.to_string()})
                                    .to_string()
                                    .into(),
                            ),
                        )
                        .await;
                    }
                }
            }
        }
    }
}

/// Axum handler for raw RESP WebSocket connections at `/.raw`.
///
/// This endpoint allows clients to send and receive raw Redis protocol frames.
pub(crate) async fn ws_handler_raw(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if ws_csrf_rejected(&state, &headers) {
        return cross_origin_forbidden_response();
    }
    let auth = ws_auth_context(addr, &headers);
    ws.on_upgrade(move |socket| handle_socket_raw(socket, state, auth))
}

/// Main loop for raw RESP WebSocket connections.
///
/// It maintains a buffer for incoming data, parses complete RESP commands,
/// executes them against Redis, and sends the raw RESP responses back.
async fn handle_socket_raw(socket: WebSocket, state: Arc<AppState>, auth: AuthContext) {
    let (mut sender, mut receiver) = socket.split();
    let mut buffer = Vec::new();
    let max_buffer_size = state.max_request_size;

    while let Some(msg) = receiver.next().await {
        let msg = match msg {
            Ok(msg) => msg,
            Err(_) => return, // Client disconnected or error
        };

        // Handle different message types
        match msg {
            Message::Binary(data) => {
                if buffer.len().saturating_add(data.len()) > max_buffer_size {
                    close_oversized(&mut sender).await;
                    return;
                }
                buffer.extend_from_slice(&data);
            }
            Message::Text(text) => {
                if buffer.len().saturating_add(text.len()) > max_buffer_size {
                    close_oversized(&mut sender).await;
                    return;
                }
                buffer.extend_from_slice(text.as_bytes());
            }
            Message::Close(_) => return,
            Message::Ping(p) => {
                if sender.send(Message::Pong(p)).await.is_err() {
                    return;
                }
                continue;
            }
            _ => continue,
        }

        // Process any complete commands in the buffer
        loop {
            match resp::parse_next_command(&mut buffer) {
                ParsedCommand::Command(parts) => {
                    let command = match ExecutableCommand::from_parts(state.default_database, parts)
                    {
                        Ok(command) => command,
                        Err(_) => {
                            if sender
                                .send(Message::Binary(b"-ERR Empty command\r\n".to_vec().into()))
                                .await
                                .is_err()
                            {
                                return;
                            }
                            continue;
                        }
                    };
                    let pipeline = CommandPipeline::from_state(&state);

                    match pipeline.execute(&auth, &command).await {
                        Ok(val) => {
                            // Convert result to RESP and send as binary message
                            let resp = resp::value_to_resp(&val);
                            if sender.send(Message::Binary(resp.into())).await.is_err() {
                                return;
                            }
                        }
                        Err(CommandPipelineError::Forbidden) => {
                            if sender
                                .send(Message::Binary(b"-ERR forbidden\r\n".to_vec().into()))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                        Err(CommandPipelineError::Execution(error)) => {
                            let err_resp = format!("-ERR {error}\r\n");
                            if sender
                                .send(Message::Binary(err_resp.into_bytes().into()))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                }
                ParsedCommand::NeedMore => break,
                ParsedCommand::Invalid => {
                    // Fatal command format error, clear buffer and inform client
                    buffer.clear();
                    if sender
                        .send(Message::Binary(b"-ERR Invalid RESP\r\n".to_vec().into()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    break;
                }
            }
        }
    }
}

async fn close_oversized(sender: &mut futures::stream::SplitSink<WebSocket, Message>) {
    if sender
        .send(Message::Close(Some(CloseFrame {
            code: 1009,
            reason: "message too big".into(),
        })))
        .await
        .is_err()
    {
        debug!("Failed to send oversized WebSocket close frame");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct LogBuffer(Arc<Mutex<Vec<u8>>>);

    impl Write for LogBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn send_ws_message_logs_and_returns_false_when_receiver_dropped() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let buffer = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer({
                let buffer = buffer.clone();
                move || buffer.clone()
            })
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let sent = send_ws_message(&tx, Message::Text("hello".to_string().into())).await;
        drop(_guard);

        assert!(!sent);
        let logs = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert!(
            logs.to_ascii_lowercase().contains("receiver closed"),
            "expected dropped-send debug log, got: {logs}"
        );
    }
}

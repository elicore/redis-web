use crate::handler::redis_value_to_json;
use crate::handler::AppState;
use crate::pipeline::{auth_context_from_headers, CommandPipeline, CommandPipelineError};
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, State,
    },
    http::HeaderMap,
    response::Response,
};
use futures::{sink::SinkExt, stream::StreamExt};
use redis_web_core::interfaces::{AuthContext, ExecutableCommand};
use redis_web_core::resp::{self, ParsedCommand};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::mpsc;

fn ws_auth_context(addr: SocketAddr, headers: &HeaderMap) -> AuthContext {
    auth_context_from_headers(Some(addr.ip()), headers)
}

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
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
                        let _ = tx
                            .send(Message::Text(
                                serde_json::json!({"error": "Empty command"})
                                    .to_string()
                                    .into(),
                            ))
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
                        let _ = tx
                            .send(Message::Text(
                                serde_json::json!({"error": "Forbidden"}).to_string().into(),
                            ))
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
                            let _ = tx
                                .send(Message::Text(
                                    serde_json::json!({"error": error.to_string()})
                                        .to_string()
                                        .into(),
                                ))
                                .await;
                            continue;
                        }
                    };
                    let tx_clone = tx.clone();

                    // Spawn a task to forward Pub/Sub messages to the websocket
                    tokio::spawn(async move {
                        loop {
                            match pubsub_rx.recv().await {
                                Ok(msg) => {
                                    let response = serde_json::json!({"message": msg});
                                    if tx_clone
                                        .send(Message::Text(response.to_string().into()))
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                Err(_) => break,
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
                        let _ = tx.send(Message::Text(response.to_string().into())).await;
                    }
                    Err(CommandPipelineError::Forbidden) => {
                        let _ = tx
                            .send(Message::Text(
                                serde_json::json!({"error": "Forbidden"}).to_string().into(),
                            ))
                            .await;
                    }
                    Err(CommandPipelineError::Execution(e)) => {
                        let _ = tx
                            .send(Message::Text(
                                serde_json::json!({"error": e.to_string()})
                                    .to_string()
                                    .into(),
                            ))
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
pub async fn ws_handler_raw(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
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
    let _ = sender
        .send(Message::Close(Some(CloseFrame {
            code: 1009,
            reason: "message too big".into(),
        })))
        .await;
}

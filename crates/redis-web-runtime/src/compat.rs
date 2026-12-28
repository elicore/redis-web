use crate::handler::{cross_origin_request_rejected, cross_origin_websocket_rejected, AppState};
use crate::pipeline::{auth_context_from_headers, CommandPipeline, CommandPipelineError};
use axum::body::{Body, Bytes};
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::{SinkExt, StreamExt};
use redis::aio::MultiplexedConnection;
use redis::Value;
use redis_web_core::config::Config;
use redis_web_core::interfaces::{
    AuthContext, CommandExecutor, ExecutableCommand, ExecutionFuture,
};
use redis_web_core::resp::{self, ParsedCommand};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, Mutex, RwLock};
use tracing::{debug, warn};
use uuid::Uuid;

#[derive(Clone)]
pub(crate) struct CompatSessionSettings {
    pub(crate) path_prefix: String,
    pub(crate) session_ttl: Duration,
    pub(crate) max_sessions: usize,
    pub(crate) max_pipeline_commands: usize,
    pub(crate) max_session_creates_per_minute: usize,
}

impl CompatSessionSettings {
    pub(crate) fn from_config(config: &Config) -> Self {
        let cfg = config.compat_hiredis.clone().unwrap_or_default();
        let path_prefix = normalize_prefix(&cfg.path_prefix);
        Self {
            path_prefix,
            session_ttl: Duration::from_secs(cfg.session_ttl_sec),
            max_sessions: cfg.max_sessions,
            max_pipeline_commands: cfg.max_pipeline_commands,
            max_session_creates_per_minute: cfg.max_session_creates_per_minute,
        }
    }
}

fn normalize_prefix(prefix: &str) -> String {
    let mut v = prefix.trim().to_string();
    if !v.starts_with('/') {
        v = format!("/{v}");
    }
    while v.ends_with('/') && v.len() > 1 {
        v.pop();
    }
    if v.is_empty() {
        "/__compat".to_string()
    } else {
        v
    }
}

pub(crate) struct CompatSessionManager {
    settings: CompatSessionSettings,
    command_client: redis::Client,
    pubsub_client: redis::Client,
    sessions: RwLock<HashMap<String, Arc<CompatSession>>>,
    create_attempts: Mutex<HashMap<IpAddr, Vec<Instant>>>,
}

pub(crate) enum CreateSessionError {
    LimitReached,
    RateLimited,
    BackendUnavailable(String),
}

impl CompatSessionManager {
    pub(crate) fn new(config: &Config) -> Result<Self, redis::RedisError> {
        let settings = CompatSessionSettings::from_config(config);
        let command_client = crate::redis::create_client(config)?;
        let pubsub_client = crate::redis::create_pubsub_client(config)?;

        Ok(Self {
            settings,
            command_client,
            pubsub_client,
            sessions: RwLock::new(HashMap::new()),
            create_attempts: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn settings(&self) -> &CompatSessionSettings {
        &self.settings
    }

    async fn record_create_attempt(&self, client_ip: IpAddr) -> bool {
        let now = Instant::now();
        let window = Duration::from_secs(60);
        let mut attempts = self.create_attempts.lock().await;
        attempts.retain(|_, entries| {
            entries.retain(|at| now.saturating_duration_since(*at) < window);
            !entries.is_empty()
        });
        let entries = attempts.entry(client_ip).or_default();
        if entries.len() >= self.settings.max_session_creates_per_minute {
            return false;
        }
        entries.push(now);
        true
    }

    pub(crate) async fn create_session(
        &self,
        client_ip: IpAddr,
    ) -> Result<Arc<CompatSession>, CreateSessionError> {
        if !self.record_create_attempt(client_ip).await {
            return Err(CreateSessionError::RateLimited);
        }
        self.sweep_expired().await;

        {
            let sessions = self.sessions.read().await;
            if sessions.len() >= self.settings.max_sessions {
                return Err(CreateSessionError::LimitReached);
            }
        }

        let conn = self
            .command_client
            .get_multiplexed_async_connection()
            .await
            .map_err(|e| {
                CreateSessionError::BackendUnavailable(format!(
                    "failed to create compat command connection: {e}"
                ))
            })?;

        let id = Uuid::new_v4().simple().to_string();
        let session = Arc::new(CompatSession::new(
            id.clone(),
            conn,
            self.pubsub_client.clone(),
        ));

        let mut sessions = self.sessions.write().await;
        sessions.insert(id, session.clone());
        Ok(session)
    }

    pub(crate) async fn get_session(&self, id: &str) -> Option<Arc<CompatSession>> {
        self.sweep_expired().await;

        let session = {
            let sessions = self.sessions.read().await;
            sessions.get(id).cloned()
        };

        if let Some(session) = session.as_ref() {
            session.touch().await;
        }

        session
    }

    pub(crate) async fn remove_session(&self, id: &str) -> bool {
        let mut sessions = self.sessions.write().await;
        sessions.remove(id).is_some()
    }

    async fn sweep_expired(&self) {
        let mut expired = Vec::new();
        {
            let sessions = self.sessions.read().await;
            for (id, session) in sessions.iter() {
                if session.idle_for().await > self.settings.session_ttl {
                    expired.push(id.clone());
                }
            }
        }

        if expired.is_empty() {
            return;
        }

        let mut sessions = self.sessions.write().await;
        for id in expired {
            sessions.remove(&id);
        }
    }
}

pub(crate) struct CompatSession {
    id: String,
    created_at: Instant,
    last_access: Mutex<Instant>,
    command_conn: Mutex<MultiplexedConnection>,
    push_tx: broadcast::Sender<Vec<u8>>,
    pubsub_cmd_tx: Mutex<Option<mpsc::Sender<SessionPubSubCommand>>>,
    pubsub_client: redis::Client,
    http_pubsub_warning_emitted: AtomicBool,
    has_pubsub: AtomicBool,
}

impl CompatSession {
    fn new(id: String, conn: MultiplexedConnection, pubsub_client: redis::Client) -> Self {
        let (push_tx, _) = broadcast::channel(1024);
        Self {
            id,
            created_at: Instant::now(),
            last_access: Mutex::new(Instant::now()),
            command_conn: Mutex::new(conn),
            push_tx,
            pubsub_cmd_tx: Mutex::new(None),
            pubsub_client,
            http_pubsub_warning_emitted: AtomicBool::new(false),
            has_pubsub: AtomicBool::new(false),
        }
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn created_at(&self) -> Instant {
        self.created_at
    }

    async fn touch(&self) {
        let mut last = self.last_access.lock().await;
        *last = Instant::now();
    }

    async fn idle_for(&self) -> Duration {
        let last = self.last_access.lock().await;
        Instant::now().saturating_duration_since(*last)
    }

    fn subscribe_receiver(&self) -> broadcast::Receiver<Vec<u8>> {
        self.push_tx.subscribe()
    }

    fn maybe_emit_http_pubsub_warning(&self) {
        if !self.has_pubsub.load(Ordering::Relaxed) {
            return;
        }

        if std::env::var("REDIS_WEB_COMPAT_MUTE_HTTP_PUBSUB_WARNING")
            .ok()
            .as_deref()
            == Some("1")
        {
            return;
        }

        if self
            .http_pubsub_warning_emitted
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            warn!(
                session_id = %self.id,
                "compat pub/sub stream is using HTTP fallback; set REDIS_WEB_COMPAT_MUTE_HTTP_PUBSUB_WARNING=1 to mute"
            );
        }
    }

    async fn execute_command(
        &self,
        state: &AppState,
        auth: &AuthContext,
        args: Vec<Vec<u8>>,
    ) -> Vec<u8> {
        self.touch().await;

        let command = match ExecutableCommand::from_parts(state.default_database, args) {
            Ok(command) => command,
            Err(_) => return b"-ERR Empty command\r\n".to_vec(),
        };

        let pipeline = CommandPipeline::from_state(state);
        if is_pubsub_control(&command.command_name) {
            if let Err(error) = pipeline.authorize(auth, &command) {
                return pipeline_error_to_resp(error);
            }
            return self
                .execute_pubsub_control(command.command_name.to_ascii_uppercase(), command.args)
                .await;
        }

        let executor = SessionConnectionExecutor { session: self };
        let pipeline = CommandPipeline::new(&state.acl, &executor);
        match pipeline.execute(auth, &command).await {
            Ok(value) => resp::value_to_resp(&value),
            Err(error) => pipeline_error_to_resp(error),
        }
    }

    async fn execute_pubsub_control(&self, command: String, args: Vec<Vec<u8>>) -> Vec<u8> {
        self.has_pubsub.store(true, Ordering::Relaxed);

        let tx = match self.ensure_pubsub_task().await {
            Ok(tx) => tx,
            Err(error) => return format!("-ERR {}\r\n", error).into_bytes(),
        };

        let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
        if tx
            .send(SessionPubSubCommand {
                op: command,
                args,
                responder: resp_tx,
            })
            .await
            .is_err()
        {
            return b"-ERR pubsub session is unavailable\r\n".to_vec();
        }

        match resp_rx.await {
            Ok(Ok(frames)) => frames.concat(),
            Ok(Err(error)) => format!("-ERR {}\r\n", error).into_bytes(),
            Err(_) => b"-ERR pubsub response channel closed\r\n".to_vec(),
        }
    }

    async fn ensure_pubsub_task(&self) -> Result<mpsc::Sender<SessionPubSubCommand>, String> {
        {
            let guard = self.pubsub_cmd_tx.lock().await;
            if let Some(tx) = guard.as_ref() {
                return Ok(tx.clone());
            }
        }

        let (tx, mut rx) = mpsc::channel::<SessionPubSubCommand>(64);
        let push_tx = self.push_tx.clone();
        let client = self.pubsub_client.clone();

        tokio::spawn(async move {
            let mut pubsub = match client.get_async_pubsub().await {
                Ok(pubsub) => pubsub,
                Err(error) => {
                    broadcast_to_compat_clients(
                        &push_tx,
                        format!("-ERR pubsub init failed: {}\r\n", error).into_bytes(),
                        "pubsub_init_failed",
                    );
                    return;
                }
            };

            let mut channels = HashSet::<Vec<u8>>::new();
            let mut patterns = HashSet::<Vec<u8>>::new();

            loop {
                while let Ok(cmd) = rx.try_recv() {
                    let result = handle_pubsub_command(
                        &mut pubsub,
                        &mut channels,
                        &mut patterns,
                        cmd.op,
                        cmd.args,
                    )
                    .await;
                    if cmd.responder.send(result).is_err() {
                        debug!("Dropping compat pub/sub response: requester closed");
                    }
                }

                {
                    let mut stream = pubsub.on_message();
                    match tokio::time::timeout(Duration::from_millis(100), stream.next()).await {
                        Ok(Some(msg)) => {
                            let frame = if msg.from_pattern() {
                                let pattern: Vec<u8> = msg.get_pattern().unwrap_or_default();
                                let channel = msg.get_channel_name().as_bytes().to_vec();
                                let payload = msg.get_payload_bytes().to_vec();
                                resp::value_to_resp(&Value::Array(vec![
                                    Value::BulkString(b"pmessage".to_vec()),
                                    Value::BulkString(pattern),
                                    Value::BulkString(channel),
                                    Value::BulkString(payload),
                                ]))
                            } else {
                                let channel = msg.get_channel_name().as_bytes().to_vec();
                                let payload = msg.get_payload_bytes().to_vec();
                                resp::value_to_resp(&Value::Array(vec![
                                    Value::BulkString(b"message".to_vec()),
                                    Value::BulkString(channel),
                                    Value::BulkString(payload),
                                ]))
                            };
                            broadcast_to_compat_clients(&push_tx, frame, "pubsub_message");
                        }
                        Ok(None) => {
                            broadcast_to_compat_clients(
                                &push_tx,
                                b"-ERR pubsub stream ended\r\n".to_vec(),
                                "pubsub_stream_ended",
                            );
                            return;
                        }
                        Err(_) => {
                            if rx.is_closed() {
                                return;
                            }
                        }
                    }
                }
            }
        });

        let mut guard = self.pubsub_cmd_tx.lock().await;
        *guard = Some(tx.clone());
        Ok(tx)
    }
}

struct SessionConnectionExecutor<'a> {
    session: &'a CompatSession,
}

impl CommandExecutor for SessionConnectionExecutor<'_> {
    fn execute<'a>(&'a self, request: &'a ExecutableCommand) -> ExecutionFuture<'a> {
        Box::pin(async move {
            let mut connection = self.session.command_conn.lock().await;
            crate::executor::execute_redis_command(&mut *connection, request).await
        })
    }
}

fn is_pubsub_control(command_name: &str) -> bool {
    matches!(
        command_name.to_ascii_uppercase().as_str(),
        "SUBSCRIBE" | "PSUBSCRIBE" | "UNSUBSCRIBE" | "PUNSUBSCRIBE"
    )
}

fn pipeline_error_to_resp(error: CommandPipelineError) -> Vec<u8> {
    match error {
        CommandPipelineError::Forbidden => b"-ERR forbidden\r\n".to_vec(),
        CommandPipelineError::Execution(error) => format!("-ERR {}\r\n", error).into_bytes(),
    }
}

fn broadcast_to_compat_clients(
    push_tx: &broadcast::Sender<Vec<u8>>,
    frame: Vec<u8>,
    event: &'static str,
) -> bool {
    match push_tx.send(frame) {
        Ok(_) => true,
        Err(_) => {
            debug!(
                event,
                "Dropping compat pub/sub frame: no active subscribers"
            );
            false
        }
    }
}

struct SessionPubSubCommand {
    op: String,
    args: Vec<Vec<u8>>,
    responder: tokio::sync::oneshot::Sender<Result<Vec<Vec<u8>>, String>>,
}

async fn handle_pubsub_command(
    pubsub: &mut redis::aio::PubSub,
    channels: &mut HashSet<Vec<u8>>,
    patterns: &mut HashSet<Vec<u8>>,
    op: String,
    args: Vec<Vec<u8>>,
) -> Result<Vec<Vec<u8>>, String> {
    let mut replies = Vec::new();

    match op.as_str() {
        "SUBSCRIBE" => {
            if args.is_empty() {
                return Err("SUBSCRIBE requires at least one channel".to_string());
            }
            for channel in args {
                pubsub
                    .subscribe(channel.clone())
                    .await
                    .map_err(|e| e.to_string())?;
                channels.insert(channel.clone());
                let count = (channels.len() + patterns.len()) as i64;
                replies.push(resp::value_to_resp(&Value::Array(vec![
                    Value::BulkString(b"subscribe".to_vec()),
                    Value::BulkString(channel),
                    Value::Int(count),
                ])));
            }
        }
        "PSUBSCRIBE" => {
            if args.is_empty() {
                return Err("PSUBSCRIBE requires at least one pattern".to_string());
            }
            for pattern in args {
                pubsub
                    .psubscribe(pattern.clone())
                    .await
                    .map_err(|e| e.to_string())?;
                patterns.insert(pattern.clone());
                let count = (channels.len() + patterns.len()) as i64;
                replies.push(resp::value_to_resp(&Value::Array(vec![
                    Value::BulkString(b"psubscribe".to_vec()),
                    Value::BulkString(pattern),
                    Value::Int(count),
                ])));
            }
        }
        "UNSUBSCRIBE" => {
            let targets = if args.is_empty() {
                channels.iter().cloned().collect::<Vec<_>>()
            } else {
                args
            };

            if targets.is_empty() {
                replies.push(resp::value_to_resp(&Value::Array(vec![
                    Value::BulkString(b"unsubscribe".to_vec()),
                    Value::BulkString(Vec::new()),
                    Value::Int((channels.len() + patterns.len()) as i64),
                ])));
            } else {
                for channel in targets {
                    pubsub
                        .unsubscribe(channel.clone())
                        .await
                        .map_err(|e| e.to_string())?;
                    channels.remove(&channel);
                    let count = (channels.len() + patterns.len()) as i64;
                    replies.push(resp::value_to_resp(&Value::Array(vec![
                        Value::BulkString(b"unsubscribe".to_vec()),
                        Value::BulkString(channel),
                        Value::Int(count),
                    ])));
                }
            }
        }
        "PUNSUBSCRIBE" => {
            let targets = if args.is_empty() {
                patterns.iter().cloned().collect::<Vec<_>>()
            } else {
                args
            };

            if targets.is_empty() {
                replies.push(resp::value_to_resp(&Value::Array(vec![
                    Value::BulkString(b"punsubscribe".to_vec()),
                    Value::BulkString(Vec::new()),
                    Value::Int((channels.len() + patterns.len()) as i64),
                ])));
            } else {
                for pattern in targets {
                    pubsub
                        .punsubscribe(pattern.clone())
                        .await
                        .map_err(|e| e.to_string())?;
                    patterns.remove(&pattern);
                    let count = (channels.len() + patterns.len()) as i64;
                    replies.push(resp::value_to_resp(&Value::Array(vec![
                        Value::BulkString(b"punsubscribe".to_vec()),
                        Value::BulkString(pattern),
                        Value::Int(count),
                    ])));
                }
            }
        }
        _ => return Err(format!("unsupported pubsub command: {}", op)),
    }

    Ok(replies)
}

pub(crate) async fn create_session(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if csrf_rejected(&state, &headers) {
        return cross_origin_forbidden_response();
    }

    let Some(manager) = state.compat_hiredis.clone() else {
        return with_cors((StatusCode::NOT_FOUND, Body::from("compat disabled")).into_response());
    };

    if !session_endpoint_allowed(&state, addr, &headers, "SESSION") {
        return forbidden_response();
    }

    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("127.0.0.1");

    match manager.create_session(addr.ip()).await {
        Ok(session) => {
            let prefix = manager.settings().path_prefix.clone();
            let id = session.id().to_string();
            let body = json!({
                "id": id,
                "session_id": id,
                "created_at_ms": session.created_at().elapsed().as_millis(),
                "ws_url": format!("ws://{host}{prefix}/ws/{}", session.id()),
                "cmd_url": format!("http://{host}{prefix}/cmd/{}.raw", session.id()),
                "stream_url": format!("http://{host}{prefix}/stream/{}.raw", session.id()),
                "session_ttl_sec": manager.settings().session_ttl.as_secs()
            });
            with_cors((StatusCode::CREATED, axum::Json(body)).into_response())
        }
        Err(CreateSessionError::LimitReached) => with_cors(
            (
                StatusCode::TOO_MANY_REQUESTS,
                axum::Json(json!({"error": "compat session limit reached"})),
            )
                .into_response(),
        ),
        Err(CreateSessionError::RateLimited) => with_cors(
            (
                StatusCode::TOO_MANY_REQUESTS,
                axum::Json(json!({"error": "compat session rate limit exceeded"})),
            )
                .into_response(),
        ),
        Err(CreateSessionError::BackendUnavailable(error)) => with_cors(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(json!({"error": error})),
            )
                .into_response(),
        ),
    }
}

pub(crate) async fn delete_session(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if csrf_rejected(&state, &headers) {
        return cross_origin_forbidden_response();
    }

    let Some(manager) = state.compat_hiredis.clone() else {
        return with_cors((StatusCode::NOT_FOUND, Body::from("compat disabled")).into_response());
    };

    if !session_endpoint_allowed(&state, addr, &headers, "SESSION") {
        return forbidden_response();
    }

    if manager.remove_session(&session_id).await {
        with_cors(StatusCode::NO_CONTENT.into_response())
    } else {
        with_cors((StatusCode::NOT_FOUND, Body::from("session not found")).into_response())
    }
}

pub(crate) async fn command_raw(
    State(state): State<Arc<AppState>>,
    Path(session_path): Path<String>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if csrf_rejected(&state, &headers) {
        return cross_origin_forbidden_response();
    }

    let Some(manager) = state.compat_hiredis.clone() else {
        return with_cors((StatusCode::NOT_FOUND, Body::from("compat disabled")).into_response());
    };

    let session_id = normalize_raw_session_path(session_path);
    let Some(session) = manager.get_session(&session_id).await else {
        return with_cors((StatusCode::NOT_FOUND, Body::from("session not found")).into_response());
    };

    let auth = auth_context_from_headers(Some(addr.ip()), &headers);

    let mut buffer = body.to_vec();
    if buffer.is_empty() {
        return with_cors(resp_plain(
            StatusCode::BAD_REQUEST,
            b"-ERR Empty command body\r\n".to_vec(),
        ));
    }

    let mut out = Vec::new();
    let mut command_count = 0usize;
    loop {
        if buffer.is_empty() {
            break;
        }
        match resp::parse_next_command(&mut buffer) {
            ParsedCommand::Command(args) => {
                command_count += 1;
                if command_count > manager.settings().max_pipeline_commands {
                    return with_cors(resp_plain(
                        StatusCode::BAD_REQUEST,
                        b"-ERR Pipelined command limit exceeded\r\n".to_vec(),
                    ));
                }

                let frame = session.execute_command(&state, &auth, args).await;
                out.extend_from_slice(&frame);
            }
            ParsedCommand::NeedMore => {
                return with_cors(resp_plain(
                    StatusCode::BAD_REQUEST,
                    b"-ERR Incomplete RESP command\r\n".to_vec(),
                ));
            }
            ParsedCommand::Invalid => {
                return with_cors(resp_plain(
                    StatusCode::BAD_REQUEST,
                    b"-ERR Invalid RESP command\r\n".to_vec(),
                ));
            }
        }
    }

    with_cors(resp_plain(StatusCode::OK, out))
}

pub(crate) async fn stream_raw(
    State(state): State<Arc<AppState>>,
    Path(session_path): Path<String>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let Some(manager) = state.compat_hiredis.clone() else {
        return with_cors((StatusCode::NOT_FOUND, Body::from("compat disabled")).into_response());
    };

    if !session_endpoint_allowed(&state, addr, &headers, "SUBSCRIBE") {
        return forbidden_response();
    }

    let session_id = normalize_raw_session_path(session_path);
    let Some(session) = manager.get_session(&session_id).await else {
        return with_cors((StatusCode::NOT_FOUND, Body::from("session not found")).into_response());
    };

    session.maybe_emit_http_pubsub_warning();

    let mut rx = session.subscribe_receiver();
    let stream = async_stream::stream! {
        loop {
            match rx.recv().await {
                Ok(frame) => yield Ok::<Bytes, Infallible>(Bytes::from(frame)),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    };

    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/plain"),
    );

    with_cors(response)
}

pub(crate) async fn ws_raw(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if cross_origin_websocket_rejected(&headers, &state.cors.allowed_origins) {
        return cross_origin_forbidden_response();
    }

    let Some(manager) = state.compat_hiredis.clone() else {
        return with_cors((StatusCode::NOT_FOUND, Body::from("compat disabled")).into_response());
    };

    if !session_endpoint_allowed(&state, addr, &headers, "SUBSCRIBE") {
        return forbidden_response();
    }

    let Some(session) = manager.get_session(&session_id).await else {
        return with_cors((StatusCode::NOT_FOUND, Body::from("session not found")).into_response());
    };

    let auth = auth_context_from_headers(Some(addr.ip()), &headers);
    let max_pipeline_commands = manager.settings().max_pipeline_commands;

    ws.on_upgrade(move |socket| handle_ws(socket, state, session, auth, max_pipeline_commands))
}

struct AbortTaskOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortTaskOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn forward_ws_outbound<S>(mut sender: S, mut rx: mpsc::Receiver<Message>)
where
    S: futures::Sink<Message> + Unpin,
{
    while let Some(msg) = rx.recv().await {
        let is_close = matches!(&msg, Message::Close(_));
        if sender.send(msg).await.is_err() || is_close {
            break;
        }
    }
    let _ = sender.close().await;
}

async fn handle_ws(
    socket: WebSocket,
    state: Arc<AppState>,
    session: Arc<CompatSession>,
    auth: AuthContext,
    max_pipeline_commands: usize,
) {
    let (sender, mut receiver) = socket.split();
    let (tx, rx) = mpsc::channel::<Message>(128);

    tokio::spawn(forward_ws_outbound(sender, rx));

    let mut push_rx = session.subscribe_receiver();
    let tx_push = tx.clone();
    let push_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tx_push.closed() => break,
                result = push_rx.recv() => match result {
                    Ok(frame) => {
                        if tx_push.send(Message::Binary(frame.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    });
    let _push_task_guard = AbortTaskOnDrop(push_task);

    let mut buffer = Vec::new();
    let max_buffer_size = state.max_request_size;
    while let Some(next) = receiver.next().await {
        let Ok(message) = next else {
            return;
        };

        match message {
            Message::Binary(data) => {
                if buffer.len().saturating_add(data.len()) > max_buffer_size {
                    close_oversized_compat(&tx).await;
                    return;
                }
                buffer.extend_from_slice(&data);
            }
            Message::Text(text) => {
                if buffer.len().saturating_add(text.len()) > max_buffer_size {
                    close_oversized_compat(&tx).await;
                    return;
                }
                buffer.extend_from_slice(text.as_bytes());
            }
            Message::Close(_) => return,
            Message::Ping(payload) => {
                if tx.send(Message::Pong(payload)).await.is_err() {
                    return;
                }
                continue;
            }
            _ => continue,
        }

        let mut command_count = 0usize;
        loop {
            match resp::parse_next_command(&mut buffer) {
                ParsedCommand::Command(args) => {
                    command_count += 1;
                    if command_count > max_pipeline_commands {
                        if tx
                            .send(Message::Binary(
                                b"-ERR Pipelined command limit exceeded\r\n".to_vec().into(),
                            ))
                            .await
                            .is_err()
                        {
                            debug!(
                                "Dropping compat WebSocket pipeline error frame: receiver closed"
                            );
                            return;
                        }
                        buffer.clear();
                        break;
                    }
                    let frame = session.execute_command(&state, &auth, args).await;
                    if tx.send(Message::Binary(frame.into())).await.is_err() {
                        return;
                    }
                }
                ParsedCommand::NeedMore => break,
                ParsedCommand::Invalid => {
                    if tx
                        .send(Message::Binary(b"-ERR Invalid RESP\r\n".to_vec().into()))
                        .await
                        .is_err()
                    {
                        debug!("Dropping compat WebSocket error frame: receiver closed");
                        return;
                    }
                    buffer.clear();
                    break;
                }
            }
        }
    }
}

async fn close_oversized_compat(tx: &mpsc::Sender<Message>) {
    if tx
        .send(Message::Close(Some(CloseFrame {
            code: 1009,
            reason: "message too big".into(),
        })))
        .await
        .is_err()
    {
        debug!("Failed to send oversized compat WebSocket close frame");
    }
}

fn session_endpoint_allowed(
    state: &Arc<AppState>,
    addr: SocketAddr,
    headers: &HeaderMap,
    command: &str,
) -> bool {
    let auth = auth_context_from_headers(Some(addr.ip()), headers);
    state.acl.check_auth(&auth, command)
}

fn forbidden_response() -> Response {
    with_cors(
        (
            StatusCode::FORBIDDEN,
            axum::Json(json!({"error": "Forbidden"})),
        )
            .into_response(),
    )
}

fn csrf_rejected(state: &AppState, headers: &HeaderMap) -> bool {
    let wildcard_cors = state
        .cors
        .allowed_origins
        .iter()
        .any(|origin| origin == "*");
    cross_origin_request_rejected(headers, true, wildcard_cors)
}

fn cross_origin_forbidden_response() -> Response {
    with_cors(
        (
            StatusCode::FORBIDDEN,
            axum::Json(json!({"error": "Cross-origin request rejected; include the X-Requested-With header"})),
        )
            .into_response(),
    )
}

fn normalize_raw_session_path(raw: String) -> String {
    raw.strip_suffix(".raw").unwrap_or(raw.as_str()).to_string()
}

fn resp_plain(status: StatusCode, payload: Vec<u8>) -> Response {
    let mut response = Response::new(Body::from(payload));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/plain"),
    );
    response
}

fn with_cors(response: Response) -> Response {
    // CORS headers are applied by the server security-headers middleware based on
    // the configured allowlist; never emit a wildcard here.
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use redis_web_core::config::CompatHiRedisConfig;

    #[tokio::test]
    async fn session_create_rate_limit_is_per_ip() {
        let mut config = Config::default();
        config.compat_hiredis = Some(CompatHiRedisConfig {
            enabled: true,
            path_prefix: "/__compat".to_string(),
            session_ttl_sec: 300,
            max_sessions: 4,
            max_pipeline_commands: 4,
            max_session_creates_per_minute: 1,
        });
        let manager = CompatSessionManager::new(&config).unwrap();
        let first_ip = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let second_ip = IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 2));

        assert!(manager.record_create_attempt(first_ip).await);
        assert!(!manager.record_create_attempt(first_ip).await);
        assert!(manager.record_create_attempt(second_ip).await);
    }

    #[test]
    fn pipeline_errors_map_to_resp_frames() {
        assert_eq!(
            pipeline_error_to_resp(CommandPipelineError::Forbidden),
            b"-ERR forbidden\r\n"
        );
        assert_eq!(
            pipeline_error_to_resp(CommandPipelineError::Execution(
                redis_web_core::interfaces::CommandExecutionError::ExecutionFailed(
                    "boom".to_string()
                )
            )),
            b"-ERR boom\r\n"
        );
    }

    #[test]
    fn pubsub_control_matching_is_ascii_case_insensitive() {
        assert!(is_pubsub_control("subscribe"));
        assert!(is_pubsub_control("PUNSUBSCRIBE"));
        assert!(!is_pubsub_control("GET"));
    }

    #[test]
    fn dropped_compat_subscriber_is_logged() {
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

        let (push_tx, push_rx) = broadcast::channel(4);
        drop(push_rx);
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

        let delivered = broadcast_to_compat_clients(&push_tx, b"frame".to_vec(), "test_event");
        drop(_guard);

        assert!(!delivered);
        let logs = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert!(
            logs.contains("test_event") && logs.contains("no active subscribers"),
            "expected dropped compat frame debug log, got: {logs}"
        );
    }

    #[tokio::test]
    async fn outbound_forwarder_exits_after_close_with_live_pubsub_sender() {
        use futures::StreamExt;

        let (tx, rx) = mpsc::channel::<Message>(4);
        let (sink_tx, mut sink_rx) = futures::channel::mpsc::unbounded::<Message>();
        let handle = tokio::spawn(forward_ws_outbound(sink_tx, rx));
        let _pubsub_tx = tx.clone();

        tx.send(Message::Close(None)).await.unwrap();
        let sent = sink_rx.next().await;
        assert!(matches!(sent, Some(Message::Close(_))));

        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("outbound forwarder should exit after Close")
            .expect("forwarder task panicked");
    }
}

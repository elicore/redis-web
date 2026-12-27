//! Redis Pub/Sub fanout for HTTP and WebSocket consumers.
//!
//! This module owns a single long-lived Redis Pub/Sub connection and fans incoming
//! messages out to in-process `broadcast` channels keyed by Redis channel name.
//! HTTP `/SUBSCRIBE/*channel` and WebSocket subscribers then attach to those
//! broadcast channels.
//!
//! The HTTP endpoint supports:
//! - SSE (default, modern clients)
//! - Chunked JSON stream (legacy-friendly Comet mode when JSON is negotiated)
//! - Chunked JSONP stream (legacy Comet mode when `jsonp`/`callback` is present)

use crate::handler::AppState;
use axum::{
    body::{Body, Bytes},
    extract::{ConnectInfo, Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::sse::{Event, KeepAlive},
    response::{IntoResponse, Response, Sse},
};
use futures::stream::StreamExt;
use redis_web_core::format::{is_valid_jsonp_callback, select_jsonp_callback};
use redis_web_core::interfaces::AuthContext;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, error, info};

const MAX_LOCAL_CHANNELS: usize = 1024;
const BROADCAST_CAPACITY: usize = 100;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const RECONNECT_DELAY: Duration = Duration::from_secs(5);

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Errors returned when a local Pub/Sub subscription cannot be registered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubscribeError {
    ChannelLimitReached { limit: usize },
    Unavailable,
}

impl std::fmt::Display for SubscribeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ChannelLimitReached { limit } => {
                write!(formatter, "pub/sub channel limit reached ({limit})")
            }
            Self::Unavailable => formatter.write_str("pub/sub manager unavailable"),
        }
    }
}

impl std::error::Error for SubscribeError {}

struct ChannelEntry {
    sender: broadcast::Sender<String>,
    refs: usize,
}

enum Command {
    Subscribe,
    Unsubscribe,
}

enum PubSubEvent {
    Message { channel: String, payload: String },
    Timeout,
    Closed,
}

trait PubSubSession: Send {
    fn subscribe<'a>(&'a mut self, channel: &'a str) -> BoxFuture<'a, Result<(), String>>;
    fn unsubscribe<'a>(&'a mut self, channel: &'a str) -> BoxFuture<'a, Result<(), String>>;
    fn next_event<'a>(&'a mut self, timeout: Duration) -> BoxFuture<'a, PubSubEvent>;
}

trait PubSubConnector: Send + Sync {
    fn connect(&self) -> BoxFuture<'_, Result<Box<dyn PubSubSession>, String>>;
}

struct RedisPubSubConnector {
    client: redis::Client,
}

struct RedisPubSubSession {
    pubsub: redis::aio::PubSub,
}

impl PubSubConnector for RedisPubSubConnector {
    fn connect(&self) -> BoxFuture<'_, Result<Box<dyn PubSubSession>, String>> {
        Box::pin(async move {
            let pubsub = self
                .client
                .get_async_pubsub()
                .await
                .map_err(|error| error.to_string())?;
            Ok(Box::new(RedisPubSubSession { pubsub }) as Box<dyn PubSubSession>)
        })
    }
}

impl PubSubSession for RedisPubSubSession {
    fn subscribe<'a>(&'a mut self, channel: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.pubsub
                .subscribe(channel)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn unsubscribe<'a>(&'a mut self, channel: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.pubsub
                .unsubscribe(channel)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn next_event<'a>(&'a mut self, timeout: Duration) -> BoxFuture<'a, PubSubEvent> {
        Box::pin(async move {
            let mut stream = self.pubsub.on_message();
            match tokio::time::timeout(timeout, stream.next()).await {
                Ok(Some(message)) => {
                    let channel = message.get_channel_name().to_string();
                    match message.get_payload::<String>() {
                        Ok(payload) => PubSubEvent::Message { channel, payload },
                        Err(error) => {
                            error!("Failed to get payload: {}", error);
                            PubSubEvent::Timeout
                        }
                    }
                }
                Ok(None) => PubSubEvent::Closed,
                Err(_) => PubSubEvent::Timeout,
            }
        })
    }
}

fn lock_channels(
    channels: &Mutex<HashMap<String, ChannelEntry>>,
) -> MutexGuard<'_, HashMap<String, ChannelEntry>> {
    channels
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn dispatch_message(
    channels: &Mutex<HashMap<String, ChannelEntry>>,
    channel: &str,
    payload: String,
) -> bool {
    let map = lock_channels(channels);
    let Some(entry) = map.get(channel) else {
        debug!(channel = %channel, "Dropping pub/sub message: no local subscribers");
        return false;
    };
    if entry.sender.send(payload).is_err() {
        debug!(
            channel = %channel,
            "Dropping pub/sub message: no active local receivers"
        );
        return false;
    }
    true
}

async fn reconcile_subscriptions(
    session: &mut dyn PubSubSession,
    channels: &Mutex<HashMap<String, ChannelEntry>>,
    subscribed: &mut HashSet<String>,
) {
    let wanted: HashSet<String> = lock_channels(channels).keys().cloned().collect();

    let missing: Vec<String> = wanted.difference(subscribed).cloned().collect();
    for channel in missing {
        if !lock_channels(channels).contains_key(&channel) {
            continue;
        }
        match session.subscribe(&channel).await {
            Ok(()) => {
                info!("Subscribed to {}", channel);
                subscribed.insert(channel);
            }
            Err(error) => {
                error!("Failed to subscribe to {}: {}", channel, error);
            }
        }
    }

    let wanted: HashSet<String> = lock_channels(channels).keys().cloned().collect();
    let stale: Vec<String> = subscribed
        .iter()
        .filter(|channel| !wanted.contains(*channel))
        .cloned()
        .collect();
    for channel in stale {
        if lock_channels(channels).contains_key(&channel) {
            continue;
        }
        match session.unsubscribe(&channel).await {
            Ok(()) => {
                info!("Unsubscribed from {}", channel);
                subscribed.remove(&channel);
            }
            Err(error) => {
                error!("Failed to unsubscribe from {}: {}", channel, error);
            }
        }
    }
}

fn request_reconcile(cmd_tx: &mpsc::Sender<Command>, kind: Command) -> Result<(), ()> {
    match cmd_tx.try_send(kind) {
        Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => Ok(()),
        Err(mpsc::error::TrySendError::Closed(_)) => Err(()),
    }
}

async fn run_pubsub_loop(
    connector: Arc<dyn PubSubConnector>,
    mut cmd_rx: mpsc::Receiver<Command>,
    channels: Arc<Mutex<HashMap<String, ChannelEntry>>>,
    reconnect_delay: Duration,
    poll_interval: Duration,
) {
    loop {
        info!("Starting Pub/Sub background task...");
        let mut session = match connector.connect().await {
            Ok(session) => session,
            Err(error) => {
                error!("Failed to get Redis Pub/Sub connection: {}", error);
                tokio::time::sleep(reconnect_delay).await;
                continue;
            }
        };

        let mut subscribed = HashSet::new();
        reconcile_subscriptions(session.as_mut(), &channels, &mut subscribed).await;

        loop {
            // Commands only wake the loop; the desired channel state lives in
            // `channels`. Reconciliation below applies diffs and retries any
            // previously failed SUBSCRIBE/UNSUBSCRIBE operations.
            let mut disconnected = false;
            loop {
                match cmd_rx.try_recv() {
                    Ok(Command::Subscribe | Command::Unsubscribe) => {}
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            reconcile_subscriptions(session.as_mut(), &channels, &mut subscribed).await;
            if disconnected {
                return;
            }

            match session.next_event(poll_interval).await {
                PubSubEvent::Message { channel, payload } => {
                    dispatch_message(&channels, &channel, payload);
                }
                PubSubEvent::Timeout => continue,
                PubSubEvent::Closed => {
                    error!("Pub/Sub stream ended, reconnecting...");
                    break;
                }
            }
        }
    }
}

#[derive(Clone)]
/// Coordinates Redis channel subscriptions and local fanout receivers.
///
/// `PubSubManager` keeps an in-memory map from channel name to `broadcast::Sender`.
/// The first local subscriber to a channel enqueues a `Subscribe` command to the
/// background Redis Pub/Sub loop. Additional local subscribers reuse the same sender
/// and increment a per-channel reference count. Dropping the last subscription removes
/// the entry and enqueues an `Unsubscribe` command.
pub(crate) struct PubSubManager {
    // Capacity-1 signal channel: commands only wake the loop to reconcile
    // against `channels`, so extra notifications coalesce (and `Drop` never
    // blocks on a full queue) instead of growing during a Redis outage.
    cmd_tx: mpsc::Sender<Command>,
    channels: Arc<Mutex<HashMap<String, ChannelEntry>>>,
    max_channels: usize,
}

/// A local Pub/Sub subscription handle.
///
/// Dropping the handle decrements the channel reference count and unsubscribes from
/// Redis when the last local receiver for that channel is dropped.
pub(crate) struct PubSubSubscription {
    channel: String,
    rx: broadcast::Receiver<String>,
    channels: Arc<Mutex<HashMap<String, ChannelEntry>>>,
    cmd_tx: mpsc::Sender<Command>,
}

impl PubSubSubscription {
    /// Receives the next payload for the subscribed channel.
    ///
    /// Reports broadcast lag and closure at debug level before returning the error.
    pub(crate) async fn recv(&mut self) -> Result<String, broadcast::error::RecvError> {
        match self.rx.recv().await {
            Ok(payload) => Ok(payload),
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                debug!(
                    channel = %self.channel,
                    skipped,
                    "Pub/Sub receiver lagged; dropped messages"
                );
                Err(broadcast::error::RecvError::Lagged(skipped))
            }
            Err(broadcast::error::RecvError::Closed) => {
                debug!(channel = %self.channel, "Pub/Sub receiver closed");
                Err(broadcast::error::RecvError::Closed)
            }
        }
    }
}

impl Drop for PubSubSubscription {
    fn drop(&mut self) {
        let mut map = lock_channels(&self.channels);
        let removed = match map.get_mut(&self.channel) {
            Some(entry) => {
                entry.refs = entry.refs.saturating_sub(1);
                entry.refs == 0
            }
            None => false,
        };
        if removed {
            map.remove(&self.channel);
            if request_reconcile(&self.cmd_tx, Command::Unsubscribe).is_err() {
                debug!(
                    channel = %self.channel,
                    "Failed to enqueue pub/sub unsubscribe: background task closed"
                );
            }
        }
    }
}

impl PubSubManager {
    /// Creates a new manager and spawns the Redis Pub/Sub background task.
    ///
    /// The task keeps reconnecting on failure and replays all active channel
    /// subscriptions on each new connection. A dedicated Redis Pub/Sub connection
    /// is required because normal multiplexed Redis connections cannot run the
    /// blocking subscription message loop.
    pub(crate) fn new(client: redis::Client) -> Self {
        Self::with_connector(
            Arc::new(RedisPubSubConnector { client }),
            MAX_LOCAL_CHANNELS,
            RECONNECT_DELAY,
            POLL_INTERVAL,
        )
    }

    fn with_connector(
        connector: Arc<dyn PubSubConnector>,
        max_channels: usize,
        reconnect_delay: Duration,
        poll_interval: Duration,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(1);
        let channels: Arc<Mutex<HashMap<String, ChannelEntry>>> =
            Arc::new(Mutex::new(HashMap::new()));
        tokio::spawn(run_pubsub_loop(
            connector,
            cmd_rx,
            channels.clone(),
            reconnect_delay,
            poll_interval,
        ));
        Self {
            cmd_tx,
            channels,
            max_channels,
        }
    }

    /// Subscribes to a Redis channel and returns a local subscription handle.
    ///
    /// If this is the first subscriber for `channel`, a Redis `SUBSCRIBE` command
    /// is sent to the background task. Additional subscribers share the same local
    /// broadcast sender. Rejects new distinct channels once the configured channel
    /// cap is reached. Receivers can observe lag if they fall behind the broadcast
    /// buffer; callers must handle `RecvError::Lagged`.
    pub(crate) async fn subscribe(
        &self,
        channel: String,
    ) -> Result<PubSubSubscription, SubscribeError> {
        let mut map = lock_channels(&self.channels);
        if let Some(entry) = map.get_mut(&channel) {
            entry.refs += 1;
            let rx = entry.sender.subscribe();
            return Ok(PubSubSubscription {
                channel,
                rx,
                channels: self.channels.clone(),
                cmd_tx: self.cmd_tx.clone(),
            });
        }

        if map.len() >= self.max_channels {
            return Err(SubscribeError::ChannelLimitReached {
                limit: self.max_channels,
            });
        }

        let (sender, rx) = broadcast::channel(BROADCAST_CAPACITY);
        map.insert(channel.clone(), ChannelEntry { sender, refs: 1 });
        if request_reconcile(&self.cmd_tx, Command::Subscribe).is_err() {
            error!(
                channel = %channel,
                "Failed to enqueue pub/sub subscribe: background task closed"
            );
            map.remove(&channel);
            return Err(SubscribeError::Unavailable);
        }
        Ok(PubSubSubscription {
            channel,
            rx,
            channels: self.channels.clone(),
            cmd_tx: self.cmd_tx.clone(),
        })
    }
}

/// Handles HTTP Pub/Sub subscriptions on `/SUBSCRIBE/{*channel}`.
///
/// Mode selection:
/// - If `jsonp` or `callback` query parameter is present: stream chunked JSONP
///   chunks as `<callback>(<json>);\n`.
/// - Else if request `Accept` explicitly negotiates JSON and does not request SSE:
///   stream chunked JSON chunks (newline-delimited JSON documents).
/// - Else: default to SSE for compatibility with existing clients.
///
/// All modes keep the connection open and emit messages as they arrive.
pub(crate) async fn handle_subscribe(
    Path(channel): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
    let auth = AuthContext {
        client_ip: Some(addr.ip()),
        authorization: headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
    };
    if !state.acl.check_auth(&auth, "SUBSCRIBE") {
        return with_cors(
            (
                StatusCode::FORBIDDEN,
                axum::Json(json!({"error": "Forbidden"})),
            )
                .into_response(),
        );
    }

    let jsonp_callback = select_jsonp_callback(&params);
    if let Some(callback) = jsonp_callback {
        if !is_valid_jsonp_callback(callback) {
            return with_cors(
                (
                    StatusCode::BAD_REQUEST,
                    axum::Json(json!({"error": "Invalid JSONP callback"})),
                )
                    .into_response(),
            );
        }
    }

    let mut rx = match state.pubsub.subscribe(channel.clone()).await {
        Ok(rx) => rx,
        Err(error) => {
            let status = match error {
                SubscribeError::ChannelLimitReached { .. } => StatusCode::TOO_MANY_REQUESTS,
                SubscribeError::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            };
            return with_cors(
                (status, axum::Json(json!({"error": error.to_string()}))).into_response(),
            );
        }
    };

    if let Some(callback) = jsonp_callback {
        let channel_name = channel.clone();
        let callback_name = callback.to_string();
        let stream = async_stream::stream! {
            loop {
                match rx.recv().await {
                    Ok(msg) => {
                        let payload = json!({
                            "SUBSCRIBE": ["message", channel_name.as_str(), msg]
                        });
                        let chunk = format!("{callback_name}({payload});\n");
                        yield Ok::<Bytes, Infallible>(Bytes::from(chunk));
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let payload = json!({
                            "SUBSCRIBE": ["error", channel_name.as_str(), "lagged"]
                        });
                        let chunk = format!("{callback_name}({payload});\n");
                        yield Ok(Bytes::from(chunk));
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        };

        let mut response = Response::new(Body::from_stream(stream));
        *response.status_mut() = StatusCode::OK;
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/javascript; charset=utf-8"),
        );
        return with_cors(response);
    }

    if wants_chunked_json(&headers) {
        let channel_name = channel.clone();
        let stream = async_stream::stream! {
            loop {
                match rx.recv().await {
                    Ok(msg) => {
                        let payload = json!({
                            "SUBSCRIBE": ["message", channel_name.as_str(), msg]
                        });
                        let chunk = format!("{payload}\n");
                        yield Ok::<Bytes, Infallible>(Bytes::from(chunk));
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let payload = json!({
                            "SUBSCRIBE": ["error", channel_name.as_str(), "lagged"]
                        });
                        let chunk = format!("{payload}\n");
                        yield Ok(Bytes::from(chunk));
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        };

        let mut response = Response::new(Body::from_stream(stream));
        *response.status_mut() = StatusCode::OK;
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json; charset=utf-8"),
        );
        return with_cors(response);
    }

    let stream = async_stream::stream! {
        loop {
            match rx.recv().await {
                Ok(msg) => yield Ok::<_, Infallible>(Event::default().data(msg)),
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    yield Ok(Event::default().event("error").data("lagged"))
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    };

    with_cors(
        Sse::new(stream)
            .keep_alive(KeepAlive::default())
            .into_response(),
    )
}

/// Returns true when the request explicitly negotiates JSON streaming.
///
/// `Accept: text/event-stream` always wins and keeps SSE behavior.
/// We require an explicit JSON media range; wildcard-only accepts continue
/// to use SSE by default for backward compatibility.
fn wants_chunked_json(headers: &HeaderMap) -> bool {
    let Some(accept) = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()) else {
        return false;
    };

    let lowered = accept.to_ascii_lowercase();
    if lowered.contains("text/event-stream") {
        return false;
    }

    lowered.contains("application/json") || lowered.contains("application/*+json")
}

fn with_cors(response: Response) -> Response {
    // CORS headers are applied by the server security-headers middleware based on
    // the configured allowlist; never emit a wildcard here.
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::sync::mpsc;

    enum FakeInput {
        Message(String, String),
        Close,
    }

    struct FakeSessionState {
        input_tx: mpsc::UnboundedSender<FakeInput>,
        subscribe_calls: Mutex<Vec<String>>,
        unsubscribe_calls: Mutex<Vec<String>>,
        fail_next_subscribe: AtomicBool,
        fail_next_unsubscribe: AtomicBool,
    }

    struct FakePubSub {
        sessions: Mutex<Vec<Arc<FakeSessionState>>>,
        fail_subscribe_on_new_session: AtomicBool,
    }

    impl FakePubSub {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                sessions: Mutex::new(Vec::new()),
                fail_subscribe_on_new_session: AtomicBool::new(false),
            })
        }

        fn fail_next_subscribe(&self, index: usize) {
            self.session(index)
                .fail_next_subscribe
                .store(true, Ordering::SeqCst);
        }

        fn fail_next_unsubscribe(&self, index: usize) {
            self.session(index)
                .fail_next_unsubscribe
                .store(true, Ordering::SeqCst);
        }

        fn fail_subscribe_on_next_session(&self) {
            self.fail_subscribe_on_new_session
                .store(true, Ordering::SeqCst);
        }

        fn session_count(&self) -> usize {
            self.sessions.lock().unwrap().len()
        }

        fn session(&self, index: usize) -> Arc<FakeSessionState> {
            self.sessions
                .lock()
                .unwrap()
                .get(index)
                .cloned()
                .expect("fake session missing")
        }

        fn subscribe_calls(&self, index: usize) -> Vec<String> {
            self.session(index).subscribe_calls.lock().unwrap().clone()
        }

        fn unsubscribe_calls(&self, index: usize) -> Vec<String> {
            self.session(index)
                .unsubscribe_calls
                .lock()
                .unwrap()
                .clone()
        }

        fn send_message(&self, index: usize, channel: &str, payload: &str) {
            self.session(index)
                .input_tx
                .send(FakeInput::Message(channel.to_string(), payload.to_string()))
                .expect("send fake message");
        }

        fn close_session(&self, index: usize) {
            self.session(index)
                .input_tx
                .send(FakeInput::Close)
                .expect("close fake session");
        }
    }

    struct FakeSession {
        state: Arc<FakeSessionState>,
        input_rx: mpsc::UnboundedReceiver<FakeInput>,
    }

    impl PubSubSession for FakeSession {
        fn subscribe<'a>(&'a mut self, channel: &'a str) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                let fail = self.state.fail_next_subscribe.swap(false, Ordering::SeqCst);
                self.state
                    .subscribe_calls
                    .lock()
                    .unwrap()
                    .push(channel.to_string());
                if fail {
                    Err("injected subscribe failure".to_string())
                } else {
                    Ok(())
                }
            })
        }

        fn unsubscribe<'a>(&'a mut self, channel: &'a str) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                let fail = self
                    .state
                    .fail_next_unsubscribe
                    .swap(false, Ordering::SeqCst);
                self.state
                    .unsubscribe_calls
                    .lock()
                    .unwrap()
                    .push(channel.to_string());
                if fail {
                    Err("injected unsubscribe failure".to_string())
                } else {
                    Ok(())
                }
            })
        }

        fn next_event<'a>(&'a mut self, timeout: Duration) -> BoxFuture<'a, PubSubEvent> {
            Box::pin(async move {
                match tokio::time::timeout(timeout, self.input_rx.recv()).await {
                    Ok(Some(FakeInput::Message(channel, payload))) => {
                        PubSubEvent::Message { channel, payload }
                    }
                    Ok(Some(FakeInput::Close)) | Ok(None) => PubSubEvent::Closed,
                    Err(_) => PubSubEvent::Timeout,
                }
            })
        }
    }

    impl PubSubConnector for FakePubSub {
        fn connect(&self) -> BoxFuture<'_, Result<Box<dyn PubSubSession>, String>> {
            Box::pin(async move {
                let (input_tx, input_rx) = mpsc::unbounded_channel();
                let fail_subscribe = self
                    .fail_subscribe_on_new_session
                    .swap(false, Ordering::SeqCst);
                let session = Arc::new(FakeSessionState {
                    input_tx,
                    subscribe_calls: Mutex::new(Vec::new()),
                    unsubscribe_calls: Mutex::new(Vec::new()),
                    fail_next_subscribe: AtomicBool::new(fail_subscribe),
                    fail_next_unsubscribe: AtomicBool::new(false),
                });
                self.sessions.lock().unwrap().push(session.clone());
                Ok(Box::new(FakeSession {
                    state: session,
                    input_rx,
                }) as Box<dyn PubSubSession>)
            })
        }
    }

    fn test_manager(fake: Arc<FakePubSub>, max_channels: usize) -> PubSubManager {
        PubSubManager::with_connector(
            fake,
            max_channels,
            Duration::from_millis(5),
            Duration::from_millis(5),
        )
    }

    async fn wait_for(label: &str, mut condition: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if condition() {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {label}"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    async fn wait_for_session(fake: &FakePubSub, index: usize) {
        wait_for("fake pub/sub session", || fake.session_count() > index).await;
    }

    async fn recv_with_timeout(
        rx: &mut PubSubSubscription,
    ) -> Result<String, broadcast::error::RecvError> {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for pub/sub message")
    }

    fn channel_count(manager: &PubSubManager) -> usize {
        lock_channels(&manager.channels).len()
    }

    fn channel_refs(manager: &PubSubManager, channel: &str) -> Option<usize> {
        lock_channels(&manager.channels)
            .get(channel)
            .map(|entry| entry.refs)
    }

    fn sender_len(manager: &PubSubManager, channel: &str) -> Option<usize> {
        lock_channels(&manager.channels)
            .get(channel)
            .map(|entry| entry.sender.len())
    }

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

    fn log_subscriber(buffer: LogBuffer) -> impl tracing::Subscriber + Send + Sync + 'static {
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || buffer.clone())
            .finish()
    }

    fn captured_logs(buffer: &LogBuffer) -> String {
        String::from_utf8(buffer.0.lock().unwrap().clone()).expect("log buffer is utf-8")
    }

    #[tokio::test]
    async fn dropping_last_receiver_removes_channel_and_unsubscribes() {
        let fake = FakePubSub::new();
        let manager = test_manager(fake.clone(), MAX_LOCAL_CHANNELS);
        wait_for_session(&fake, 0).await;

        let first = manager
            .subscribe("channel".into())
            .await
            .expect("first subscribe");
        let second = manager
            .subscribe("channel".into())
            .await
            .expect("second subscribe");
        wait_for("initial SUBSCRIBE", || {
            fake.subscribe_calls(0) == vec!["channel".to_string()]
        })
        .await;
        assert_eq!(channel_count(&manager), 1);
        assert_eq!(channel_refs(&manager, "channel"), Some(2));

        drop(first);
        assert_eq!(channel_refs(&manager, "channel"), Some(1));
        assert!(fake.unsubscribe_calls(0).is_empty());

        drop(second);
        assert_eq!(channel_count(&manager), 0);
        wait_for("UNSUBSCRIBE", || {
            fake.unsubscribe_calls(0) == vec!["channel".to_string()]
        })
        .await;

        let _third = manager
            .subscribe("channel".into())
            .await
            .expect("third subscribe");
        wait_for("second SUBSCRIBE", || {
            fake.subscribe_calls(0) == vec!["channel".to_string(), "channel".to_string()]
        })
        .await;
        assert_eq!(channel_count(&manager), 1);
    }

    #[tokio::test]
    async fn reconnect_replays_active_channel_subscriptions() {
        let fake = FakePubSub::new();
        let manager = test_manager(fake.clone(), MAX_LOCAL_CHANNELS);
        wait_for_session(&fake, 0).await;

        let mut rx = manager.subscribe("events".into()).await.expect("subscribe");
        wait_for("initial SUBSCRIBE", || {
            fake.subscribe_calls(0) == vec!["events".to_string()]
        })
        .await;

        fake.send_message(0, "events", "before");
        assert_eq!(recv_with_timeout(&mut rx).await.unwrap(), "before");

        fake.close_session(0);
        wait_for("reconnected session", || fake.session_count() >= 2).await;
        wait_for("replayed SUBSCRIBE", || {
            fake.subscribe_calls(1) == vec!["events".to_string()]
        })
        .await;

        fake.send_message(1, "events", "after");
        assert_eq!(recv_with_timeout(&mut rx).await.unwrap(), "after");
    }

    #[tokio::test]
    async fn failed_subscribe_is_retried_on_live_connection() {
        let fake = FakePubSub::new();
        let manager = test_manager(fake.clone(), MAX_LOCAL_CHANNELS);
        wait_for_session(&fake, 0).await;

        fake.fail_next_subscribe(0);
        let _rx = manager.subscribe("flaky".into()).await.expect("subscribe");
        wait_for("failed SUBSCRIBE and retry", || {
            fake.subscribe_calls(0) == vec!["flaky".to_string(), "flaky".to_string()]
        })
        .await;
        assert_eq!(
            fake.session_count(),
            1,
            "retry should not require a reconnect"
        );
    }

    #[tokio::test]
    async fn failed_replay_subscribe_is_retried_after_reconnect() {
        let fake = FakePubSub::new();
        let manager = test_manager(fake.clone(), MAX_LOCAL_CHANNELS);
        wait_for_session(&fake, 0).await;

        let _rx = manager.subscribe("events".into()).await.expect("subscribe");
        wait_for("initial SUBSCRIBE", || {
            fake.subscribe_calls(0) == vec!["events".to_string()]
        })
        .await;

        fake.fail_subscribe_on_next_session();
        fake.close_session(0);
        wait_for("reconnected session", || fake.session_count() >= 2).await;
        wait_for("failed replay SUBSCRIBE and retry", || {
            fake.subscribe_calls(1) == vec!["events".to_string(), "events".to_string()]
        })
        .await;
        assert_eq!(fake.session_count(), 2);
    }

    #[tokio::test]
    async fn failed_unsubscribe_keeps_state_for_retry() {
        let fake = FakePubSub::new();
        let manager = test_manager(fake.clone(), MAX_LOCAL_CHANNELS);
        wait_for_session(&fake, 0).await;

        let rx = manager.subscribe("sticky".into()).await.expect("subscribe");
        wait_for("initial SUBSCRIBE", || {
            fake.subscribe_calls(0) == vec!["sticky".to_string()]
        })
        .await;

        fake.fail_next_unsubscribe(0);
        drop(rx);
        wait_for("failed UNSUBSCRIBE and retry", || {
            fake.unsubscribe_calls(0) == vec!["sticky".to_string(), "sticky".to_string()]
        })
        .await;
    }

    #[tokio::test]
    async fn rejects_channels_above_distinct_cap() {
        let fake = FakePubSub::new();
        let manager = test_manager(fake.clone(), 2);

        let first = manager
            .subscribe("one".into())
            .await
            .expect("subscribe one");
        let second = manager
            .subscribe("two".into())
            .await
            .expect("subscribe two");
        assert_eq!(
            manager.subscribe("three".into()).await.err(),
            Some(SubscribeError::ChannelLimitReached { limit: 2 })
        );
        assert_eq!(channel_count(&manager), 2);

        drop(first);
        let third = manager
            .subscribe("three".into())
            .await
            .expect("cap frees after drop");
        assert_eq!(channel_count(&manager), 2);
        drop(second);
        drop(third);
    }

    #[tokio::test]
    async fn lagged_receiver_is_reported_and_logged() {
        let fake = FakePubSub::new();
        let manager = test_manager(fake.clone(), MAX_LOCAL_CHANNELS);
        wait_for_session(&fake, 0).await;

        let mut rx = manager.subscribe("burst".into()).await.expect("subscribe");
        wait_for("initial SUBSCRIBE", || !fake.subscribe_calls(0).is_empty()).await;

        // Tokio rounds broadcast capacity up to the next power of two.
        let capacity = BROADCAST_CAPACITY.next_power_of_two();
        for i in 0..(capacity + 5) {
            fake.send_message(0, "burst", &format!("m{i}"));
        }
        wait_for("burst backlog", || {
            sender_len(&manager, "burst") == Some(capacity)
        })
        .await;

        let buffer = LogBuffer::default();
        let _guard = tracing::subscriber::set_default(log_subscriber(buffer.clone()));
        let result = recv_with_timeout(&mut rx).await;
        drop(_guard);

        assert!(matches!(
            result,
            Err(broadcast::error::RecvError::Lagged(_))
        ));
        let logs = captured_logs(&buffer);
        assert!(
            logs.to_ascii_lowercase().contains("lagged"),
            "expected lagged receiver debug log, got: {logs}"
        );
    }

    #[tokio::test]
    async fn subscribe_with_closed_background_task_logs_and_returns_unavailable() {
        let (cmd_tx, cmd_rx) = mpsc::channel(1);
        drop(cmd_rx);
        let manager = PubSubManager {
            cmd_tx,
            channels: Arc::new(Mutex::new(HashMap::new())),
            max_channels: 4,
        };

        let buffer = LogBuffer::default();
        let _guard = tracing::subscriber::set_default(log_subscriber(buffer.clone()));
        let result = manager.subscribe("closed".into()).await;
        drop(_guard);

        let error = match result {
            Ok(_) => panic!("closed background task must not accept subscriptions"),
            Err(error) => error,
        };
        assert_eq!(error, SubscribeError::Unavailable);
        let logs = captured_logs(&buffer);
        assert!(
            logs.contains("closed") && logs.contains("background task closed"),
            "expected subscribe failure log, got: {logs}"
        );
    }

    #[tokio::test]
    async fn drop_with_closed_background_task_logs_unsubscribe_failure() {
        let (cmd_tx, cmd_rx) = mpsc::channel(1);
        let manager = PubSubManager {
            cmd_tx,
            channels: Arc::new(Mutex::new(HashMap::new())),
            max_channels: 4,
        };
        let subscription = manager
            .subscribe("orphan".into())
            .await
            .expect("subscribe should be queued");
        drop(cmd_rx);

        let buffer = LogBuffer::default();
        let _guard = tracing::subscriber::set_default(log_subscriber(buffer.clone()));
        drop(subscription);
        drop(_guard);

        let logs = captured_logs(&buffer);
        assert!(
            logs.contains("orphan") && logs.contains("background task closed"),
            "expected unsubscribe failure log, got: {logs}"
        );
    }

    #[tokio::test]
    async fn reconcile_notifications_are_bounded_and_coalesced() {
        let (cmd_tx, cmd_rx) = mpsc::channel(1);
        assert!(request_reconcile(&cmd_tx, Command::Subscribe).is_ok());
        assert!(request_reconcile(&cmd_tx, Command::Unsubscribe).is_ok());
        assert_eq!(
            cmd_rx.len(),
            1,
            "extra reconcile signals must coalesce instead of queueing"
        );
        drop(cmd_rx);
        assert!(request_reconcile(&cmd_tx, Command::Subscribe).is_err());
    }

    #[test]
    fn dropped_send_without_receivers_is_logged() {
        let channels = Mutex::new(HashMap::new());
        let (sender, receiver) = broadcast::channel(BROADCAST_CAPACITY);
        drop(receiver);
        channels
            .lock()
            .unwrap()
            .insert("orphan".to_string(), ChannelEntry { sender, refs: 1 });

        let buffer = LogBuffer::default();
        let _guard = tracing::subscriber::set_default(log_subscriber(buffer.clone()));
        let delivered = dispatch_message(&channels, "orphan", "payload".to_string());
        drop(_guard);

        assert!(!delivered);
        let logs = captured_logs(&buffer);
        assert!(
            logs.contains("orphan") && logs.to_ascii_lowercase().contains("dropping"),
            "expected dropped-send debug log, got: {logs}"
        );
    }
}

//! HTTP (REST), WebSocket, and SSE benchmark workloads.

use crate::model::{
    CommandSuiteConfig, MetricSummary, StreamingSuiteConfig, SuiteResult, SuiteStatus,
    WebSocketSuiteConfig, WorkloadResult,
};
use anyhow::{anyhow, bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use redis::aio::MultiplexedConnection;
use redis_web_core::config::Config;
use std::time::{Duration, Instant};
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use super::keys::{
    read_heavy_distributed_key, read_heavy_hash_fields, read_heavy_hash_key, read_heavy_hot_key,
    read_heavy_mget_keys,
};
use super::redis::{publish_message, redis_connection};
use super::streaming::{
    new_send_times, spawn_tracked_publisher, take_send_time, STREAM_DELIVERY_TIMEOUT,
    STREAM_READY_ATTEMPTS, STREAM_READY_SENTINEL, STREAM_READY_TIMEOUT,
};
use super::workload::{run_workload, WorkloadShape, WorkloadTransport};
use super::{completed_workload, summarize_metrics};

#[derive(Clone)]
struct HttpWorkerState {
    client: reqwest::Client,
    base_url: String,
}

fn http_worker_init(
    state: HttpWorkerState,
) -> impl Fn(usize) -> std::future::Ready<Result<HttpWorkerState>> + Send + Sync + 'static {
    move |_worker| std::future::ready(Ok(state.clone()))
}

pub(crate) async fn common_commands(
    variant_name: &str,
    base_url: String,
    suite: &CommandSuiteConfig,
) -> Result<Vec<WorkloadResult>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("failed to build HTTP client")?;

    for _ in 0..suite.warmup_ops {
        client
            .get(format!("{base_url}/PING.raw"))
            .send()
            .await?
            .error_for_status()?;
    }

    let ping_state = HttpWorkerState {
        client: client.clone(),
        base_url: base_url.clone(),
    };
    let ping_metrics = run_workload(
        WorkloadTransport::Http,
        WorkloadShape::command("ping", suite),
        http_worker_init(ping_state),
        |state: HttpWorkerState, _worker, _idx| async move {
            let result: Result<()> = async {
                state
                    .client
                    .get(format!("{}/PING.raw", state.base_url))
                    .send()
                    .await?
                    .error_for_status()?;
                Ok(())
            }
            .await;
            (state, result)
        },
    )
    .await?;

    let small_metrics = run_http_set_get_workload(
        variant_name,
        &client,
        &base_url,
        suite,
        "small",
        "small-value".to_string(),
    )
    .await?;
    let medium_metrics = run_http_set_get_workload(
        variant_name,
        &client,
        &base_url,
        suite,
        "medium",
        "m".repeat(4096),
    )
    .await?;

    Ok(vec![
        completed_workload("ping", ping_metrics),
        completed_workload("small_set_get", small_metrics),
        completed_workload("medium_set_get", medium_metrics),
    ])
}

async fn run_http_set_get_workload(
    variant_name: &str,
    client: &reqwest::Client,
    base_url: &str,
    suite: &CommandSuiteConfig,
    label: &'static str,
    payload: String,
) -> Result<MetricSummary> {
    for idx in 0..suite.warmup_ops {
        let key = format!("redis-web-bench:{variant_name}:http:{label}:warmup:{idx}");
        http_set_get_once(client, base_url, &key, &payload).await?;
    }

    let state = HttpWorkerState {
        client: client.clone(),
        base_url: base_url.to_string(),
    };
    let shape = WorkloadShape::command(label, suite);
    let variant_name = variant_name.to_string();
    run_workload(
        WorkloadTransport::Http,
        shape,
        http_worker_init(state),
        move |state, worker, idx| {
            let key = shape.key(&variant_name, WorkloadTransport::Http, worker, idx);
            let payload = payload.clone();
            async move {
                let result =
                    http_set_get_once(&state.client, &state.base_url, &key, &payload).await;
                (state, result)
            }
        },
    )
    .await
}

pub(crate) async fn read_heavy_cache(
    variant_name: &str,
    base_url: String,
    suite: &CommandSuiteConfig,
) -> Result<Vec<WorkloadResult>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("failed to build HTTP client")?;
    let state = HttpWorkerState {
        client,
        base_url: base_url.clone(),
    };

    let hot_key = read_heavy_hot_key(variant_name);
    for _ in 0..suite.warmup_ops {
        http_get_once(&state.client, &state.base_url, &hot_key).await?;
    }
    let hot_metrics = {
        let hot_key = hot_key.clone();
        run_workload(
            WorkloadTransport::Http,
            WorkloadShape::command("get_hot_key", suite),
            http_worker_init(state.clone()),
            move |state, _worker, _idx| {
                let hot_key = hot_key.clone();
                async move {
                    let result = http_get_once(&state.client, &state.base_url, &hot_key).await;
                    (state, result)
                }
            },
        )
        .await?
    };

    for idx in 0..suite.warmup_ops {
        http_get_once(
            &state.client,
            &state.base_url,
            &read_heavy_distributed_key(variant_name, idx),
        )
        .await?;
    }
    let distributed_get_metrics = {
        let variant_name = variant_name.to_string();
        run_workload(
            WorkloadTransport::Http,
            WorkloadShape::command("get_distributed_key", suite),
            http_worker_init(state.clone()),
            move |state, _worker, idx| {
                let key = read_heavy_distributed_key(&variant_name, idx);
                async move {
                    let result = http_get_once(&state.client, &state.base_url, &key).await;
                    (state, result)
                }
            },
        )
        .await?
    };

    for idx in 0..suite.warmup_ops {
        http_mget_once(
            &state.client,
            &state.base_url,
            &read_heavy_mget_keys(variant_name, idx),
        )
        .await?;
    }
    let mget_metrics = {
        let variant_name = variant_name.to_string();
        run_workload(
            WorkloadTransport::Http,
            WorkloadShape::command("mget_4", suite),
            http_worker_init(state.clone()),
            move |state, _worker, idx| {
                let keys = read_heavy_mget_keys(&variant_name, idx);
                async move {
                    let result = http_mget_once(&state.client, &state.base_url, &keys).await;
                    (state, result)
                }
            },
        )
        .await?
    };

    let hash_key = read_heavy_hash_key(variant_name);
    let hash_fields = read_heavy_hash_fields();
    for _ in 0..suite.warmup_ops {
        http_hmget_once(&state.client, &state.base_url, &hash_key, &hash_fields).await?;
    }
    let hash_metrics = {
        let hash_key = hash_key.clone();
        let hash_fields = hash_fields.clone();
        run_workload(
            WorkloadTransport::Http,
            WorkloadShape::command("hmget_4_fields", suite),
            http_worker_init(state),
            move |state, _worker, _idx| {
                let hash_key = hash_key.clone();
                let hash_fields = hash_fields.clone();
                async move {
                    let result =
                        http_hmget_once(&state.client, &state.base_url, &hash_key, &hash_fields)
                            .await;
                    (state, result)
                }
            },
        )
        .await?
    };

    Ok(vec![
        completed_workload("get_hot_key", hot_metrics),
        completed_workload("get_distributed_key", distributed_get_metrics),
        completed_workload("mget_4", mget_metrics),
        completed_workload("hmget_4_fields", hash_metrics),
    ])
}

async fn http_set_get_once(
    client: &reqwest::Client,
    base_url: &str,
    key: &str,
    payload: &str,
) -> Result<()> {
    client
        .put(format!("{base_url}/SET/{key}"))
        .body(payload.to_string())
        .send()
        .await?
        .error_for_status()?;
    client
        .get(format!("{base_url}/GET/{key}.raw"))
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

async fn http_get_once(client: &reqwest::Client, base_url: &str, key: &str) -> Result<()> {
    client
        .get(format!("{base_url}/GET/{key}.raw"))
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

async fn http_mget_once(
    client: &reqwest::Client,
    base_url: &str,
    keys: &[String; 4],
) -> Result<()> {
    client
        .get(format!(
            "{base_url}/MGET/{}/{}/{}/{}.raw",
            keys[0], keys[1], keys[2], keys[3]
        ))
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

async fn http_hmget_once(
    client: &reqwest::Client,
    base_url: &str,
    hash_key: &str,
    fields: &[String; 4],
) -> Result<()> {
    client
        .get(format!(
            "{base_url}/HMGET/{}/{}/{}/{}/{}.raw",
            hash_key, fields[0], fields[1], fields[2], fields[3]
        ))
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

pub(crate) async fn websocket_commands(
    variant_name: &str,
    ws_url: String,
    suite: &WebSocketSuiteConfig,
) -> Result<SuiteResult> {
    let ping_metrics =
        websocket_roundtrip_workload(&ws_url, suite, variant_name, "ping", WebSocketPayload::Ping)
            .await?;
    let small_metrics = websocket_roundtrip_workload(
        &ws_url,
        suite,
        variant_name,
        "small_set_get",
        WebSocketPayload::SetGet {
            value: "small-value".to_string(),
        },
    )
    .await?;
    let medium_metrics = websocket_roundtrip_workload(
        &ws_url,
        suite,
        variant_name,
        "medium_set_get",
        WebSocketPayload::SetGet {
            value: "m".repeat(4096),
        },
    )
    .await?;

    Ok(SuiteResult {
        suite: "websocket_commands".to_string(),
        status: SuiteStatus::Completed,
        workloads: vec![
            completed_workload("ping", ping_metrics),
            completed_workload("small_set_get", small_metrics),
            completed_workload("medium_set_get", medium_metrics),
        ],
    })
}

#[derive(Clone)]
enum WebSocketPayload {
    Ping,
    SetGet { value: String },
}

async fn websocket_roundtrip_workload(
    ws_url: &str,
    suite: &WebSocketSuiteConfig,
    variant_name: &str,
    label: &'static str,
    payload: WebSocketPayload,
) -> Result<MetricSummary> {
    for warmup_idx in 0..suite.warmup_ops {
        let (mut socket, _) = connect_async(ws_url).await?;
        run_websocket_operation(
            &mut socket,
            variant_name,
            label,
            0,
            warmup_idx,
            payload.clone(),
        )
        .await?;
    }

    let ws_url = ws_url.to_string();
    let variant_name = variant_name.to_string();
    run_workload(
        WorkloadTransport::WebSocket,
        WorkloadShape::websocket(label, suite),
        move |_worker| {
            let ws_url = ws_url.clone();
            async move {
                let (socket, _) = connect_async(ws_url).await?;
                Ok(socket)
            }
        },
        move |mut socket, worker, idx| {
            let variant_name = variant_name.clone();
            let payload = payload.clone();
            async move {
                let result = run_websocket_operation(
                    &mut socket,
                    &variant_name,
                    label,
                    worker,
                    idx,
                    payload,
                )
                .await;
                (socket, result)
            }
        },
    )
    .await
}

async fn run_websocket_operation(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    variant_name: &str,
    label: &str,
    worker: usize,
    idx: u64,
    payload: WebSocketPayload,
) -> Result<()> {
    match payload {
        WebSocketPayload::Ping => {
            socket
                .send(Message::Text(serde_json::to_string(&vec!["PING"])?.into()))
                .await?;
            let _ = next_websocket_text(socket).await?;
        }
        WebSocketPayload::SetGet { value } => {
            let key = format!("redis-web-bench:{variant_name}:ws:{label}:{worker}:{idx}");
            socket
                .send(Message::Text(
                    serde_json::to_string(&vec!["SET", key.as_str(), value.as_str()])?.into(),
                ))
                .await?;
            let _ = next_websocket_text(socket).await?;
            socket
                .send(Message::Text(
                    serde_json::to_string(&vec!["GET", key.as_str()])?.into(),
                ))
                .await?;
            let _ = next_websocket_text(socket).await?;
        }
    }
    Ok(())
}

async fn next_websocket_text(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Result<String> {
    let message = timeout(Duration::from_secs(5), socket.next())
        .await
        .context("timed out waiting for websocket response")?
        .ok_or_else(|| anyhow!("websocket stream ended unexpectedly"))??;
    match message {
        Message::Text(text) => Ok(text.to_string()),
        Message::Binary(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        other => Err(anyhow!("unexpected websocket message: {other:?}")),
    }
}

pub(crate) async fn streaming_workloads(
    variant_name: &str,
    base_url: &str,
    suite: &StreamingSuiteConfig,
    config: &Config,
) -> Result<Vec<WorkloadResult>> {
    Ok(vec![
        completed_workload(
            "subscribe_startup",
            sse_startup_workload(variant_name, base_url, suite, config).await?,
        ),
        completed_workload(
            "delivery_stream",
            sse_delivery_workload(variant_name, base_url, suite, config).await?,
        ),
    ])
}

async fn sse_startup_workload(
    variant_name: &str,
    base_url: &str,
    suite: &StreamingSuiteConfig,
    config: &Config,
) -> Result<MetricSummary> {
    let client = reqwest::Client::builder().build()?;
    let mut publisher = redis_connection(config).await?;

    for idx in 0..suite.startup_warmup_ops {
        let channel = format!("redis-web-bench:{variant_name}:sse-startup:warmup:{idx}");
        measure_sse_startup_once(
            &client,
            base_url,
            &mut publisher,
            &channel,
            &format!("warmup-{idx}"),
        )
        .await?;
    }

    let mut latencies = Vec::with_capacity(suite.startup_measured_ops as usize);
    let start = Instant::now();
    let mut errors = 0;
    for idx in 0..suite.startup_measured_ops {
        let channel = format!("redis-web-bench:{variant_name}:sse-startup:{idx}");
        match measure_sse_startup_once(
            &client,
            base_url,
            &mut publisher,
            &channel,
            &format!("measured-{idx}"),
        )
        .await
        {
            Ok(latency) => latencies.push(latency),
            Err(_) => errors += 1,
        }
    }

    Ok(summarize_metrics(
        latencies,
        start.elapsed(),
        suite.startup_measured_ops,
        errors,
    ))
}

async fn measure_sse_startup_once(
    client: &reqwest::Client,
    base_url: &str,
    publisher: &mut MultiplexedConnection,
    channel: &str,
    payload: &str,
) -> Result<Duration> {
    let started = Instant::now();
    let mut response = client
        .get(format!("{base_url}/SUBSCRIBE/{channel}"))
        .send()
        .await?
        .error_for_status()?;
    wait_for_sse_subscription_ready(&mut response, publisher, channel).await?;

    for _ in 0..STREAM_READY_ATTEMPTS {
        publish_message(publisher, channel, payload).await?;
        match read_next_sse_payload_with_timeout(&mut response, STREAM_READY_TIMEOUT).await {
            Ok(received) if received == payload => return Ok(started.elapsed()),
            Ok(_) => continue,
            Err(_) => continue,
        }
    }

    bail!("timed out waiting for SSE startup payload `{payload}`")
}

async fn sse_delivery_workload(
    variant_name: &str,
    base_url: &str,
    suite: &StreamingSuiteConfig,
    config: &Config,
) -> Result<MetricSummary> {
    let client = reqwest::Client::builder().build()?;
    let mut warmup_publisher = redis_connection(config).await?;
    let channel = format!("redis-web-bench:{variant_name}:sse-stream");
    let mut response = client
        .get(format!("{base_url}/SUBSCRIBE/{channel}"))
        .send()
        .await?
        .error_for_status()?;
    wait_for_sse_subscription_ready(&mut response, &mut warmup_publisher, &channel).await?;

    for idx in 0..suite.warmup_messages {
        let payload = format!("warmup:{idx}");
        publish_message(&mut warmup_publisher, &channel, &payload).await?;
        let _ = read_next_sse_payload_with_timeout(&mut response, STREAM_DELIVERY_TIMEOUT).await?;
    }

    let send_times = new_send_times(suite.measured_messages);
    let measured_publisher = redis_connection(config).await?;
    let publish_task = spawn_tracked_publisher(
        measured_publisher,
        channel,
        send_times.clone(),
        suite.measured_messages,
    );

    let start = Instant::now();
    let mut latencies = Vec::with_capacity(suite.measured_messages as usize);
    let mut errors = 0;
    for _ in 0..suite.measured_messages {
        match read_next_sse_payload_with_timeout(&mut response, STREAM_DELIVERY_TIMEOUT).await {
            Ok(payload) => {
                let idx = payload
                    .parse::<u64>()
                    .context("invalid SSE payload index")?;
                let sent_at = take_send_time(&send_times, idx)?;
                latencies.push(sent_at.elapsed());
            }
            Err(_) => errors += 1,
        }
    }
    publish_task
        .await
        .context("SSE publisher task panicked")??;

    Ok(summarize_metrics(
        latencies,
        start.elapsed(),
        suite.measured_messages,
        errors,
    ))
}

async fn wait_for_sse_subscription_ready(
    response: &mut reqwest::Response,
    publisher: &mut MultiplexedConnection,
    channel: &str,
) -> Result<()> {
    for _ in 0..STREAM_READY_ATTEMPTS {
        publish_message(publisher, channel, STREAM_READY_SENTINEL).await?;
        match read_next_sse_payload_with_timeout(response, STREAM_READY_TIMEOUT).await {
            Ok(payload) if payload == STREAM_READY_SENTINEL => return Ok(()),
            Ok(_) => continue,
            Err(_) => continue,
        }
    }

    bail!("timed out waiting for SSE subscription readiness on channel `{channel}`")
}

async fn read_next_sse_payload_with_timeout(
    response: &mut reqwest::Response,
    timeout_duration: Duration,
) -> Result<String> {
    let mut buffer = String::new();
    loop {
        let chunk = timeout(timeout_duration, response.chunk())
            .await
            .context("timed out waiting for SSE chunk")??
            .ok_or_else(|| anyhow!("SSE stream ended unexpectedly"))?;
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(idx) = buffer.find('\n') {
            let mut line = buffer[..idx].to_string();
            if line.ends_with('\r') {
                line.pop();
            }
            buffer = buffer[idx + 1..].to_string();
            if let Some(payload) = line.strip_prefix("data:") {
                let payload = payload.trim_start().to_string();
                if !payload.is_empty() {
                    return Ok(payload);
                }
            }
        }
    }
}

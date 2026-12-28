//! gRPC benchmark workloads, including gRPC streaming.

use crate::model::{CommandSuiteConfig, MetricSummary, StreamingSuiteConfig, WorkloadResult};
use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use redis::aio::MultiplexedConnection;
use redis_web_core::config::Config;
use redis_web_runtime::grpc::proto::{
    redis_gateway_client::RedisGatewayClient, CommandRequest, SubscribeRequest,
};
use std::time::{Duration, Instant};
use tokio::time::timeout;
use tonic::Request;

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

type GatewayClient = RedisGatewayClient<tonic::transport::Channel>;

async fn connect_client(endpoint: String) -> Result<GatewayClient> {
    Ok(RedisGatewayClient::connect(endpoint).await?)
}

pub(crate) async fn common_commands(
    variant_name: &str,
    endpoint: String,
    suite: &CommandSuiteConfig,
) -> Result<Vec<WorkloadResult>> {
    {
        let mut client = connect_client(endpoint.clone()).await?;
        for _ in 0..suite.warmup_ops {
            grpc_ping_once(&mut client).await?;
        }
    }
    let ping_metrics = {
        let endpoint_for_init = endpoint.clone();
        run_workload(
            WorkloadTransport::Grpc,
            WorkloadShape::command("ping", suite),
            move |_worker| {
                let endpoint = endpoint_for_init.clone();
                connect_client(endpoint)
            },
            |mut client: GatewayClient, _worker, _idx| async move {
                let result = grpc_ping_once(&mut client).await;
                (client, result)
            },
        )
        .await?
    };

    let small_metrics = run_grpc_set_get_workload(
        variant_name,
        endpoint.clone(),
        suite,
        "small",
        b"small-value".to_vec(),
    )
    .await?;
    let medium_metrics =
        run_grpc_set_get_workload(variant_name, endpoint, suite, "medium", vec![b'm'; 4096])
            .await?;

    Ok(vec![
        completed_workload("ping", ping_metrics),
        completed_workload("small_set_get", small_metrics),
        completed_workload("medium_set_get", medium_metrics),
    ])
}

async fn run_grpc_set_get_workload(
    variant_name: &str,
    endpoint: String,
    suite: &CommandSuiteConfig,
    label: &'static str,
    payload: Vec<u8>,
) -> Result<MetricSummary> {
    {
        let mut client = connect_client(endpoint.clone()).await?;
        for idx in 0..suite.warmup_ops {
            let key = format!("redis-web-bench:{variant_name}:grpc:{label}:warmup:{idx}");
            grpc_set_get_once(&mut client, &key, payload.clone()).await?;
        }
    }

    let shape = WorkloadShape::command(label, suite);
    let variant_name = variant_name.to_string();
    let endpoint_for_init = endpoint;
    run_workload(
        WorkloadTransport::Grpc,
        shape,
        move |_worker| {
            let endpoint = endpoint_for_init.clone();
            connect_client(endpoint)
        },
        move |mut client, worker, idx| {
            let key = shape.key(&variant_name, WorkloadTransport::Grpc, worker, idx);
            let payload = payload.clone();
            async move {
                let result = grpc_set_get_once(&mut client, &key, payload).await;
                (client, result)
            }
        },
    )
    .await
}

pub(crate) async fn read_heavy_cache(
    variant_name: &str,
    endpoint: String,
    suite: &CommandSuiteConfig,
) -> Result<Vec<WorkloadResult>> {
    let hot_key = read_heavy_hot_key(variant_name);
    {
        let mut client = connect_client(endpoint.clone()).await?;
        for _ in 0..suite.warmup_ops {
            grpc_get_once(&mut client, &hot_key).await?;
        }
    }
    let hot_metrics = {
        let hot_key = hot_key.clone();
        let endpoint_for_init = endpoint.clone();
        run_workload(
            WorkloadTransport::Grpc,
            WorkloadShape::command("get_hot_key", suite),
            move |_worker| {
                let endpoint = endpoint_for_init.clone();
                connect_client(endpoint)
            },
            move |mut client, _worker, _idx| {
                let hot_key = hot_key.clone();
                async move {
                    let result = grpc_get_once(&mut client, &hot_key).await;
                    (client, result)
                }
            },
        )
        .await?
    };

    {
        let mut client = connect_client(endpoint.clone()).await?;
        for idx in 0..suite.warmup_ops {
            grpc_get_once(&mut client, &read_heavy_distributed_key(variant_name, idx)).await?;
        }
    }
    let distributed_get_metrics = {
        let variant_name = variant_name.to_string();
        let endpoint_for_init = endpoint.clone();
        run_workload(
            WorkloadTransport::Grpc,
            WorkloadShape::command("get_distributed_key", suite),
            move |_worker| {
                let endpoint = endpoint_for_init.clone();
                connect_client(endpoint)
            },
            move |mut client, _worker, idx| {
                let key = read_heavy_distributed_key(&variant_name, idx);
                async move {
                    let result = grpc_get_once(&mut client, &key).await;
                    (client, result)
                }
            },
        )
        .await?
    };

    {
        let mut client = connect_client(endpoint.clone()).await?;
        for idx in 0..suite.warmup_ops {
            grpc_mget_once(&mut client, &read_heavy_mget_keys(variant_name, idx)).await?;
        }
    }
    let mget_metrics = {
        let variant_name = variant_name.to_string();
        let endpoint_for_init = endpoint.clone();
        run_workload(
            WorkloadTransport::Grpc,
            WorkloadShape::command("mget_4", suite),
            move |_worker| {
                let endpoint = endpoint_for_init.clone();
                connect_client(endpoint)
            },
            move |mut client, _worker, idx| {
                let keys = read_heavy_mget_keys(&variant_name, idx);
                async move {
                    let result = grpc_mget_once(&mut client, &keys).await;
                    (client, result)
                }
            },
        )
        .await?
    };

    let hash_key = read_heavy_hash_key(variant_name);
    let hash_fields = read_heavy_hash_fields();
    {
        let mut client = connect_client(endpoint.clone()).await?;
        for _ in 0..suite.warmup_ops {
            grpc_hmget_once(&mut client, &hash_key, &hash_fields).await?;
        }
    }
    let hash_metrics = {
        let hash_key = hash_key.clone();
        let hash_fields = hash_fields.clone();
        let endpoint_for_init = endpoint;
        run_workload(
            WorkloadTransport::Grpc,
            WorkloadShape::command("hmget_4_fields", suite),
            move |_worker| {
                let endpoint = endpoint_for_init.clone();
                connect_client(endpoint)
            },
            move |mut client, _worker, _idx| {
                let hash_key = hash_key.clone();
                let hash_fields = hash_fields.clone();
                async move {
                    let result = grpc_hmget_once(&mut client, &hash_key, &hash_fields).await;
                    (client, result)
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

async fn grpc_ping_once(client: &mut GatewayClient) -> Result<()> {
    client
        .execute(CommandRequest {
            command: "PING".to_string(),
            database: None,
            args: Vec::new(),
        })
        .await?;
    Ok(())
}

async fn grpc_set_get_once(client: &mut GatewayClient, key: &str, payload: Vec<u8>) -> Result<()> {
    client
        .execute(CommandRequest {
            command: "SET".to_string(),
            database: None,
            args: vec![key.as_bytes().to_vec(), payload],
        })
        .await?;
    client
        .execute(CommandRequest {
            command: "GET".to_string(),
            database: None,
            args: vec![key.as_bytes().to_vec()],
        })
        .await?;
    Ok(())
}

async fn grpc_get_once(client: &mut GatewayClient, key: &str) -> Result<()> {
    grpc_execute_once(client, "GET", vec![key.as_bytes().to_vec()]).await
}

async fn grpc_mget_once(client: &mut GatewayClient, keys: &[String; 4]) -> Result<()> {
    grpc_execute_once(
        client,
        "MGET",
        keys.iter().map(|key| key.as_bytes().to_vec()).collect(),
    )
    .await
}

async fn grpc_hmget_once(
    client: &mut GatewayClient,
    hash_key: &str,
    fields: &[String; 4],
) -> Result<()> {
    let mut args = Vec::with_capacity(1 + fields.len());
    args.push(hash_key.as_bytes().to_vec());
    args.extend(fields.iter().map(|field| field.as_bytes().to_vec()));
    grpc_execute_once(client, "HMGET", args).await
}

async fn grpc_execute_once(
    client: &mut GatewayClient,
    command: &str,
    args: Vec<Vec<u8>>,
) -> Result<()> {
    client
        .execute(CommandRequest {
            command: command.to_string(),
            database: None,
            args,
        })
        .await?;
    Ok(())
}

pub(crate) async fn streaming_workloads(
    variant_name: &str,
    endpoint: &str,
    suite: &StreamingSuiteConfig,
    config: &Config,
) -> Result<Vec<WorkloadResult>> {
    Ok(vec![
        completed_workload(
            "subscribe_startup",
            grpc_startup_workload(variant_name, endpoint, suite, config).await?,
        ),
        completed_workload(
            "delivery_stream",
            grpc_delivery_workload(variant_name, endpoint, suite, config).await?,
        ),
    ])
}

async fn grpc_startup_workload(
    variant_name: &str,
    endpoint: &str,
    suite: &StreamingSuiteConfig,
    config: &Config,
) -> Result<MetricSummary> {
    let mut publisher = redis_connection(config).await?;

    for idx in 0..suite.startup_warmup_ops {
        let channel = format!("redis-web-bench:{variant_name}:grpc-startup:warmup:{idx}");
        measure_grpc_startup_once(endpoint, &mut publisher, &channel, &format!("warmup-{idx}"))
            .await?;
    }

    let mut latencies = Vec::with_capacity(suite.startup_measured_ops as usize);
    let start = Instant::now();
    let mut errors = 0;
    for idx in 0..suite.startup_measured_ops {
        let channel = format!("redis-web-bench:{variant_name}:grpc-startup:{idx}");
        match measure_grpc_startup_once(
            endpoint,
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

async fn measure_grpc_startup_once(
    endpoint: &str,
    publisher: &mut MultiplexedConnection,
    channel: &str,
    payload: &str,
) -> Result<Duration> {
    let started = Instant::now();
    let mut client = connect_client(endpoint.to_string()).await?;
    let mut stream = client
        .subscribe(Request::new(SubscribeRequest {
            channel: channel.to_string(),
        }))
        .await?
        .into_inner();
    wait_for_grpc_subscription_ready(&mut stream, publisher, channel).await?;

    for _ in 0..STREAM_READY_ATTEMPTS {
        publish_message(publisher, channel, payload).await?;
        match next_grpc_payload(&mut stream, STREAM_READY_TIMEOUT).await {
            Ok(received) if received == payload => return Ok(started.elapsed()),
            Ok(_) => continue,
            Err(_) => continue,
        }
    }

    bail!("timed out waiting for gRPC startup payload `{payload}`")
}

async fn grpc_delivery_workload(
    variant_name: &str,
    endpoint: &str,
    suite: &StreamingSuiteConfig,
    config: &Config,
) -> Result<MetricSummary> {
    let mut publisher = redis_connection(config).await?;
    let mut client = connect_client(endpoint.to_string()).await?;
    let channel = format!("redis-web-bench:{variant_name}:grpc-stream");
    let mut stream = client
        .subscribe(Request::new(SubscribeRequest {
            channel: channel.clone(),
        }))
        .await?
        .into_inner();
    wait_for_grpc_subscription_ready(&mut stream, &mut publisher, &channel).await?;

    for idx in 0..suite.warmup_messages {
        let payload = format!("warmup:{idx}");
        publish_message(&mut publisher, &channel, &payload).await?;
        let _ = next_grpc_payload(&mut stream, STREAM_DELIVERY_TIMEOUT).await?;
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
        match next_grpc_payload(&mut stream, STREAM_DELIVERY_TIMEOUT).await {
            Ok(payload) => {
                let idx = payload
                    .parse::<u64>()
                    .context("invalid gRPC payload index")?;
                let sent_at = take_send_time(&send_times, idx)?;
                latencies.push(sent_at.elapsed());
            }
            _ => errors += 1,
        }
    }
    publish_task
        .await
        .context("gRPC publisher task panicked")??;

    Ok(summarize_metrics(
        latencies,
        start.elapsed(),
        suite.measured_messages,
        errors,
    ))
}

async fn wait_for_grpc_subscription_ready(
    stream: &mut tonic::Streaming<redis_web_runtime::grpc::proto::SubscribeEvent>,
    publisher: &mut MultiplexedConnection,
    channel: &str,
) -> Result<()> {
    for _ in 0..STREAM_READY_ATTEMPTS {
        publish_message(publisher, channel, STREAM_READY_SENTINEL).await?;
        match next_grpc_payload(stream, STREAM_READY_TIMEOUT).await {
            Ok(payload) if payload == STREAM_READY_SENTINEL => return Ok(()),
            Ok(_) => continue,
            Err(_) => continue,
        }
    }

    bail!("timed out waiting for gRPC subscription readiness on channel `{channel}`")
}

async fn next_grpc_payload(
    stream: &mut tonic::Streaming<redis_web_runtime::grpc::proto::SubscribeEvent>,
    timeout_duration: Duration,
) -> Result<String> {
    let event = timeout(timeout_duration, stream.next())
        .await
        .context("timed out waiting for gRPC subscribe event")?
        .ok_or_else(|| anyhow!("gRPC subscribe stream ended unexpectedly"))??;
    String::from_utf8(event.payload).context("gRPC payload was not UTF-8")
}

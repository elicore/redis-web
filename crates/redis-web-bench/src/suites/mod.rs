//! Benchmark suite execution.

mod grpc;
mod http;
mod keys;
mod redis;
mod streaming;
mod workload;

use crate::model::{
    CommandSuiteConfig, MetricSummary, StreamingSuiteConfig, SuiteResult, SuiteStatus,
    VariantBenchmarkResult, VariantRunContext, WebSocketSuiteConfig, WorkloadResult,
};
use crate::process::LaunchedServer;
use crate::summary::redis_endpoint_summary;
use anyhow::{Context, Result};
use redis_web_core::config::{Config, TransportMode};
use std::time::Duration;

pub(crate) async fn benchmark_variant(
    context: VariantRunContext,
    common_commands: &CommandSuiteConfig,
    read_heavy_cache: &CommandSuiteConfig,
    websocket_commands: &WebSocketSuiteConfig,
    streaming: &StreamingSuiteConfig,
    workspace_root: &std::path::Path,
) -> Result<VariantBenchmarkResult> {
    let server = LaunchedServer::start(&context.config, workspace_root)
        .await
        .with_context(|| format!("failed to start redis-web for variant `{}`", context.name))?;

    let suites = vec![
        run_common_commands_suite(&context.name, &context.config, &server, common_commands).await?,
        run_read_heavy_cache_suite(&context.name, &context.config, &server, read_heavy_cache)
            .await?,
        run_websocket_commands_suite(&context.name, &context.config, &server, websocket_commands)
            .await?,
        run_streaming_suite(&context.name, &context.config, &server, streaming).await?,
    ];

    Ok(VariantBenchmarkResult {
        name: context.name,
        redis_endpoint: redis_endpoint_summary(&context.config),
        transport_mode: transport_mode_name(context.config.transport_mode).to_string(),
        config_diff: context.diff,
        suites,
    })
}

fn transport_mode_name(mode: TransportMode) -> &'static str {
    match mode {
        TransportMode::Rest => "rest",
        TransportMode::Grpc => "grpc",
    }
}

async fn run_common_commands_suite(
    variant_name: &str,
    config: &Config,
    server: &LaunchedServer,
    suite: &CommandSuiteConfig,
) -> Result<SuiteResult> {
    let workloads = match config.transport_mode {
        TransportMode::Rest => {
            http::common_commands(variant_name, server.http_base_url(), suite).await?
        }
        TransportMode::Grpc => {
            grpc::common_commands(variant_name, server.grpc_endpoint(), suite).await?
        }
    };

    Ok(SuiteResult {
        suite: "common_commands".to_string(),
        status: SuiteStatus::Completed,
        workloads,
    })
}

async fn run_read_heavy_cache_suite(
    variant_name: &str,
    config: &Config,
    server: &LaunchedServer,
    suite: &CommandSuiteConfig,
) -> Result<SuiteResult> {
    redis::seed_read_heavy_cache_data(variant_name, config, suite).await?;

    let workloads = match config.transport_mode {
        TransportMode::Rest => {
            http::read_heavy_cache(variant_name, server.http_base_url(), suite).await?
        }
        TransportMode::Grpc => {
            grpc::read_heavy_cache(variant_name, server.grpc_endpoint(), suite).await?
        }
    };

    Ok(SuiteResult {
        suite: "read_heavy_cache".to_string(),
        status: SuiteStatus::Completed,
        workloads,
    })
}

async fn run_websocket_commands_suite(
    variant_name: &str,
    config: &Config,
    server: &LaunchedServer,
    suite: &WebSocketSuiteConfig,
) -> Result<SuiteResult> {
    if config.transport_mode != TransportMode::Rest || !config.websockets {
        return Ok(skipped_suite(
            "websocket_commands",
            "requires `transport_mode = rest` and `websockets = true`",
        ));
    }

    http::websocket_commands(variant_name, server.websocket_url(), suite).await
}

async fn run_streaming_suite(
    variant_name: &str,
    config: &Config,
    server: &LaunchedServer,
    suite: &StreamingSuiteConfig,
) -> Result<SuiteResult> {
    let workloads = match config.transport_mode {
        TransportMode::Rest => {
            http::streaming_workloads(variant_name, &server.http_base_url(), suite, config).await?
        }
        TransportMode::Grpc => {
            grpc::streaming_workloads(variant_name, &server.grpc_endpoint(), suite, config).await?
        }
    };

    Ok(SuiteResult {
        suite: "streaming_pubsub".to_string(),
        status: SuiteStatus::Completed,
        workloads,
    })
}

pub(crate) fn completed_workload(name: &str, metrics: MetricSummary) -> WorkloadResult {
    WorkloadResult {
        name: name.to_string(),
        metrics: Some(metrics),
        notes: None,
    }
}

pub(crate) fn skipped_suite(name: &str, reason: &str) -> SuiteResult {
    SuiteResult {
        suite: name.to_string(),
        status: SuiteStatus::Skipped {
            reason: reason.to_string(),
        },
        workloads: Vec::new(),
    }
}

pub(crate) fn summarize_metrics(
    mut latencies: Vec<Duration>,
    elapsed: Duration,
    attempted_ops: u64,
    error_count: u64,
) -> MetricSummary {
    latencies.sort_unstable();
    let success_count = latencies.len() as u64;
    MetricSummary {
        attempted_ops,
        success_count,
        error_count,
        p50_ms: percentile_ms(&latencies, 0.50),
        p95_ms: percentile_ms(&latencies, 0.95),
        p99_ms: percentile_ms(&latencies, 0.99),
        throughput_per_sec: if elapsed.is_zero() {
            0.0
        } else {
            success_count as f64 / elapsed.as_secs_f64()
        },
    }
}

fn percentile_ms(latencies: &[Duration], percentile: f64) -> Option<f64> {
    if latencies.is_empty() {
        return None;
    }
    let idx = ((latencies.len() as f64 - 1.0) * percentile).round() as usize;
    Some(latencies[idx].as_secs_f64() * 1000.0)
}

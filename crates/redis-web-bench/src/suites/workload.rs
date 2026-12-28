//! Shared parallel workload runner and latency collection.

use crate::model::{CommandSuiteConfig, MetricSummary, WebSocketSuiteConfig};
use anyhow::{anyhow, Context, Result};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

use super::summarize_metrics;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkloadTransport {
    Http,
    Grpc,
    WebSocket,
}

impl WorkloadTransport {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Grpc => "grpc",
            Self::WebSocket => "ws",
        }
    }

    fn panic_context(self) -> &'static str {
        match self {
            Self::Http => "HTTP worker task panicked",
            Self::Grpc => "gRPC worker task panicked",
            Self::WebSocket => "websocket worker task panicked",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WorkloadShape {
    pub(crate) label: &'static str,
    pub(crate) measured_ops: u64,
    pub(crate) concurrency: usize,
}

impl WorkloadShape {
    pub(crate) fn command(label: &'static str, suite: &CommandSuiteConfig) -> Self {
        Self {
            label,
            measured_ops: suite.measured_ops,
            concurrency: suite.concurrency,
        }
    }

    pub(crate) fn websocket(label: &'static str, suite: &WebSocketSuiteConfig) -> Self {
        Self {
            label,
            measured_ops: suite.measured_ops,
            concurrency: suite.persistent_connections,
        }
    }

    pub(crate) fn key(
        &self,
        variant_name: &str,
        transport: WorkloadTransport,
        worker: usize,
        idx: u64,
    ) -> String {
        format!(
            "redis-web-bench:{variant_name}:{}:{}:{worker}:{idx}",
            transport.label(),
            self.label
        )
    }
}

/// Runs a parallel workload and returns aggregated metrics.
///
/// Each worker initializes its own state and then pulls operation indices until
/// `shape.measured_ops` is reached. Operation errors increment the error count;
/// worker panics and initialization failures surface as errors.
pub(crate) async fn run_workload<State, Init, InitFut, Op, OpFut>(
    transport: WorkloadTransport,
    shape: WorkloadShape,
    init: Init,
    op: Op,
) -> Result<MetricSummary>
where
    State: Send + 'static,
    Init: Fn(usize) -> InitFut + Send + Sync + 'static,
    InitFut: Future<Output = Result<State>> + Send + 'static,
    Op: Fn(State, usize, u64) -> OpFut + Send + Sync + 'static,
    OpFut: Future<Output = (State, Result<()>)> + Send + 'static,
{
    let init = Arc::new(init);
    let op = Arc::new(op);
    let counter = Arc::new(AtomicU64::new(0));
    let latencies = Arc::new(tokio::sync::Mutex::new(Vec::with_capacity(
        shape.measured_ops as usize,
    )));
    let error_count = Arc::new(AtomicU64::new(0));
    let mut join_set = JoinSet::new();
    let start = Instant::now();

    for worker in 0..shape.concurrency {
        let init = init.clone();
        let op = op.clone();
        let counter = counter.clone();
        let latencies = latencies.clone();
        let error_count = error_count.clone();
        let measured_ops = shape.measured_ops;
        join_set.spawn(async move {
            let mut state = init(worker).await?;
            loop {
                let idx = counter.fetch_add(1, Ordering::Relaxed);
                if idx >= measured_ops {
                    break;
                }
                let op_start = Instant::now();
                let (returned, outcome) = op(state, worker, idx).await;
                state = returned;
                match outcome {
                    Ok(()) => latencies.lock().await.push(op_start.elapsed()),
                    Err(_) => {
                        error_count.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            Result::<()>::Ok(())
        });
    }

    while let Some(result) = join_set.join_next().await {
        result.with_context(|| transport.panic_context())??;
    }

    let latencies = take_latencies(latencies)?;
    Ok(summarize_metrics(
        latencies,
        start.elapsed(),
        shape.measured_ops,
        error_count.load(Ordering::Relaxed),
    ))
}

pub(crate) fn take_latencies(
    latencies: Arc<tokio::sync::Mutex<Vec<Duration>>>,
) -> Result<Vec<Duration>> {
    let latencies = Arc::into_inner(latencies)
        .ok_or_else(|| anyhow!("latencies still referenced after workers joined"))?;
    Ok(latencies.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workload_shape_derives_config_and_keys() {
        let command = WorkloadShape::command(
            "small",
            &CommandSuiteConfig {
                warmup_ops: 5,
                measured_ops: 20,
                concurrency: 4,
            },
        );
        assert_eq!(command.measured_ops, 20);
        assert_eq!(command.concurrency, 4);
        assert_eq!(
            command.key("baseline", WorkloadTransport::Http, 3, 7),
            "redis-web-bench:baseline:http:small:3:7"
        );

        let websocket = WorkloadShape::websocket(
            "small_set_get",
            &WebSocketSuiteConfig {
                warmup_ops: 3,
                measured_ops: 12,
                persistent_connections: 2,
            },
        );
        assert_eq!(websocket.measured_ops, 12);
        assert_eq!(websocket.concurrency, 2);
        assert_eq!(
            websocket.key("baseline", WorkloadTransport::WebSocket, 1, 5),
            "redis-web-bench:baseline:ws:small_set_get:1:5"
        );
    }

    #[tokio::test]
    async fn run_workload_surfaces_worker_panic_as_error() {
        let shape = WorkloadShape {
            label: "panic",
            measured_ops: 1,
            concurrency: 1,
        };
        let result = run_workload(
            WorkloadTransport::Http,
            shape,
            |_worker| async { Ok(()) },
            |_state: (), _worker, _idx| async {
                panic!("boom");
                #[allow(unreachable_code)]
                ((), Ok::<(), anyhow::Error>(()))
            },
        )
        .await;

        let err = result.expect_err("worker panic should surface as an error");
        let chain = format!("{err:#}");
        assert!(chain.contains("panicked"), "unexpected error: {chain}");
    }

    #[tokio::test]
    async fn take_latencies_errors_when_handle_remains() {
        let latencies = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let clone = latencies.clone();

        let err = take_latencies(latencies).expect_err("live handle should return an error");
        assert!(err.to_string().contains("latencies still referenced"));
        drop(clone);
    }
}

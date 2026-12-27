//! Shared streaming pub/sub workload helpers.

use anyhow::{anyhow, Result};
use redis::aio::MultiplexedConnection;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;

use super::redis::publish_message;

pub(crate) const STREAM_PUBLISH_YIELD_INTERVAL: u64 = 16;
pub(crate) const STREAM_MAX_IN_FLIGHT_MESSAGES: usize = 32;
pub(crate) const STREAM_READY_SENTINEL: &str = "__redis_web_bench_ready__";
pub(crate) const STREAM_READY_ATTEMPTS: usize = 50;
pub(crate) const STREAM_READY_TIMEOUT: Duration = Duration::from_millis(200);
pub(crate) const STREAM_DELIVERY_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn new_send_times(capacity: u64) -> Arc<Mutex<HashMap<u64, Instant>>> {
    Arc::new(Mutex::new(HashMap::with_capacity(capacity as usize)))
}

pub(crate) fn spawn_tracked_publisher(
    mut publisher: MultiplexedConnection,
    channel: String,
    send_times: Arc<Mutex<HashMap<u64, Instant>>>,
    measured_messages: u64,
) -> JoinHandle<Result<()>> {
    tokio::spawn(async move {
        for idx in 0..measured_messages {
            loop {
                let in_flight = send_times
                    .lock()
                    .map_err(|_| anyhow!("send timestamp lock poisoned"))?
                    .len();
                if in_flight < STREAM_MAX_IN_FLIGHT_MESSAGES {
                    break;
                }
                tokio::task::yield_now().await;
            }
            send_times
                .lock()
                .map_err(|_| anyhow!("send timestamp lock poisoned"))?
                .insert(idx, Instant::now());
            let payload = format!("{idx}");
            publish_message(&mut publisher, &channel, &payload).await?;
            if idx % STREAM_PUBLISH_YIELD_INTERVAL == STREAM_PUBLISH_YIELD_INTERVAL - 1 {
                tokio::task::yield_now().await;
            }
        }
        Result::<()>::Ok(())
    })
}

pub(crate) fn take_send_time(
    send_times: &Mutex<HashMap<u64, Instant>>,
    idx: u64,
) -> Result<Instant> {
    send_times
        .lock()
        .map_err(|_| anyhow!("send timestamp lock poisoned"))?
        .remove(&idx)
        .ok_or_else(|| anyhow!("missing send timestamp for payload `{idx}`"))
}

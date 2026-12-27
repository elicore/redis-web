//! Redis helpers shared by benchmark suites.

use crate::model::CommandSuiteConfig;
use anyhow::{Context, Result};
use redis::aio::MultiplexedConnection;
use redis_web_core::config::Config;

use super::keys::{
    read_heavy_distributed_key, read_heavy_hash_fields, read_heavy_hash_key, read_heavy_hot_key,
    read_heavy_mget_keys,
};

pub(crate) async fn seed_read_heavy_cache_data(
    variant_name: &str,
    config: &Config,
    suite: &CommandSuiteConfig,
) -> Result<()> {
    let mut conn = redis_connection(config).await?;
    let seed_count = suite.warmup_ops.max(suite.measured_ops);

    redis::cmd("SET")
        .arg(read_heavy_hot_key(variant_name))
        .arg("hot-cache-value")
        .query_async::<String>(&mut conn)
        .await
        .context("failed to seed hot cache key")?;

    for idx in 0..seed_count {
        redis::cmd("SET")
            .arg(read_heavy_distributed_key(variant_name, idx))
            .arg(format!("value-{idx}"))
            .query_async::<String>(&mut conn)
            .await
            .context("failed to seed distributed cache key")?;

        let mget_keys = read_heavy_mget_keys(variant_name, idx);
        for (slot, key) in mget_keys.iter().enumerate() {
            redis::cmd("SET")
                .arg(key)
                .arg(format!("mget-value-{idx}-{slot}"))
                .query_async::<String>(&mut conn)
                .await
                .context("failed to seed multi-key cache entry")?;
        }
    }

    let hash_key = read_heavy_hash_key(variant_name);
    let hash_fields = read_heavy_hash_fields();
    let mut hset = redis::cmd("HSET");
    hset.arg(&hash_key);
    for (idx, field) in hash_fields.iter().enumerate() {
        hset.arg(field).arg(format!("field-value-{idx}"));
    }
    hset.query_async::<usize>(&mut conn)
        .await
        .context("failed to seed hash cache entry")?;

    Ok(())
}

pub(crate) async fn redis_connection(config: &Config) -> Result<MultiplexedConnection> {
    let client =
        redis::Client::open(config.get_redis_url()).context("failed to create Redis client")?;
    client
        .get_multiplexed_async_connection()
        .await
        .context("failed to connect to Redis")
}

pub(crate) async fn publish_message(
    conn: &mut MultiplexedConnection,
    channel: &str,
    payload: &str,
) -> Result<()> {
    redis::cmd("PUBLISH")
        .arg(channel)
        .arg(payload)
        .query_async::<i64>(conn)
        .await
        .context("failed to publish Redis message")?;
    Ok(())
}

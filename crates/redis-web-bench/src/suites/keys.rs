//! Benchmark workload key generation.

pub(crate) fn read_heavy_hot_key(variant_name: &str) -> String {
    format!("redis-web-bench:{variant_name}:cache:hot")
}

pub(crate) fn read_heavy_distributed_key(variant_name: &str, idx: u64) -> String {
    format!("redis-web-bench:{variant_name}:cache:distributed:{idx}")
}

pub(crate) fn read_heavy_mget_keys(variant_name: &str, idx: u64) -> [String; 4] {
    [
        format!("redis-web-bench:{variant_name}:cache:mget:{idx}:0"),
        format!("redis-web-bench:{variant_name}:cache:mget:{idx}:1"),
        format!("redis-web-bench:{variant_name}:cache:mget:{idx}:2"),
        format!("redis-web-bench:{variant_name}:cache:mget:{idx}:3"),
    ]
}

pub(crate) fn read_heavy_hash_key(variant_name: &str) -> String {
    format!("redis-web-bench:{variant_name}:cache:hash")
}

pub(crate) fn read_heavy_hash_fields() -> [String; 4] {
    [
        "field0".to_string(),
        "field1".to_string(),
        "field2".to_string(),
        "field3".to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_heavy_keys_match_seeded_layout() {
        assert_eq!(read_heavy_hot_key("v1"), "redis-web-bench:v1:cache:hot");
        assert_eq!(
            read_heavy_distributed_key("v1", 9),
            "redis-web-bench:v1:cache:distributed:9"
        );
        assert_eq!(
            read_heavy_mget_keys("v1", 2),
            [
                "redis-web-bench:v1:cache:mget:2:0",
                "redis-web-bench:v1:cache:mget:2:1",
                "redis-web-bench:v1:cache:mget:2:2",
                "redis-web-bench:v1:cache:mget:2:3",
            ]
        );
        assert_eq!(read_heavy_hash_key("v1"), "redis-web-bench:v1:cache:hash");
        assert_eq!(
            read_heavy_hash_fields(),
            ["field0", "field1", "field2", "field3"]
        );
    }
}

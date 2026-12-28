//! Configuration parsing and validation tests for Webdis.
//!
//! This module tests the configuration system to ensure:
//! - JSON config files are correctly parsed
//! - All configuration fields are properly deserialized
//! - Default values are applied when fields are missing
//! - Invalid configurations are rejected
//!
//! These tests use temporary files to avoid polluting the filesystem.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use redis_web_core::config::{
    AclConfig, CompatHiRedisConfig, Config, CorsConfig, GrpcConfig, HiRedisConfig, SslConfig,
    TransportMode, DEFAULT_HTTP_HEADER_READ_TIMEOUT_SECS, DEFAULT_HTTP_MAX_REQUEST_SIZE,
    DEFAULT_HTTP_REQUEST_TIMEOUT_SECS, DEFAULT_HTTP_THREADS, DEFAULT_POOL_SIZE_PER_THREAD,
    DEFAULT_VERBOSITY,
};
use redis_web_runtime::server;
use serde_json::{json, Value};

/// Tests in this module may temporarily set process-wide environment variables.
///
/// Since Rust tests can run in parallel, we guard these mutations behind a mutex
/// to avoid cross-test interference.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Tests that all configuration fields are correctly loaded from a JSON file.
///
/// This test validates:
/// - All required fields are parsed correctly
/// - Optional fields are properly deserialized when present
/// - Field types match expected Rust types (String, u16, bool, etc.)
/// - The Config struct correctly represents the JSON structure
///
/// The test uses a comprehensive configuration with all fields populated
/// to ensure complete coverage of the configuration system.
#[test]
fn test_config_loading() {
    // Create a comprehensive test configuration with all fields populated
    let config_json = r#"{
        "redis_host": "127.0.0.1",
        "redis_port": 6379,
        "http_host": "0.0.0.0",
        "http_port": 7379,
        "database": 0,
        "websockets": true,
        "http_max_request_size": 1024,
        "verbosity": 5
    }"#;

    // Write to a temporary file (automatically cleaned up when dropped)
    let mut file = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
    write!(file, "{}", config_json).unwrap();
    let path = file.path().to_str().unwrap();

    // Load and parse the configuration
    let config = Config::new(path).unwrap();

    // Verify required fields
    assert_eq!(config.redis_host, "127.0.0.1");
    assert!(config.websockets);

    // Verify optional fields are correctly parsed as Some(value)
    assert_eq!(config.http_max_request_size, Some(1024));
    assert_eq!(config.verbosity, Some(5));
}

/// Tests that default values are applied for missing optional fields.
///
/// This test validates:
/// - Missing optional fields don't cause parsing errors
/// - Default values are correctly applied (e.g., `false` for booleans)
/// - Optional fields are represented as `None` when not present
/// - The configuration system is robust to minimal configurations
///
/// This ensures that users can provide minimal configurations and the
/// system will fill in sensible defaults.
#[test]
fn test_default_values() {
    // Create a minimal configuration with only required fields
    let config_json = r#"{
        "redis_host": "127.0.0.1",
        "redis_port": 6379,
        "http_host": "0.0.0.0",
        "http_port": 7379,
        "database": 0
    }"#;

    let mut file = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
    write!(file, "{}", config_json).unwrap();
    let path = file.path().to_str().unwrap();

    let config = Config::new(path).unwrap();

    // Verify boolean defaults are false
    assert!(!config.websockets);
    assert_eq!(config.transport_mode, TransportMode::Rest);
    assert_eq!(config.runtime_worker_threads, None);

    // Verify optional fields are None when not specified
    assert_eq!(config.http_max_request_size, None);
    assert!(config.compat_hiredis.is_none());
    assert_eq!(config.grpc.host, "0.0.0.0");
    assert_eq!(config.grpc.port, 7379);
    assert!(config.grpc.enable_health_service);
    assert!(!config.grpc.enable_reflection);
}

/// Tests that Config can be created from a JSON object (hash/dict) via `Config::from_value`.
#[test]
fn test_config_from_value() {
    let obj = json!({
        "redis_host": "localhost",
        "redis_port": 6380,
        "http_port": 7380,
        "database": 1
    });
    let config = Config::from_value(obj).unwrap();
    assert_eq!(config.redis_host, "localhost");
    assert_eq!(config.redis_port, 6380);
    assert_eq!(config.http_port, 7380);
    assert_eq!(config.database, 1);
    // Defaults applied for missing fields
    assert_eq!(config.http_host, "0.0.0.0");
}

/// Regression test for GH #57: the default HTTP request limit must stay in the
/// safe 1–16 MiB range, and timeout defaults must be present on `Config::default()`.
#[test]
fn test_default_http_limits_are_safe() {
    let config = Config::default();
    assert_eq!(
        config.http_max_request_size,
        Some(DEFAULT_HTTP_MAX_REQUEST_SIZE)
    );
    assert_eq!(DEFAULT_HTTP_MAX_REQUEST_SIZE, 16 * 1024 * 1024);
    assert!(
        (1024 * 1024..=16 * 1024 * 1024).contains(&DEFAULT_HTTP_MAX_REQUEST_SIZE),
        "default body limit must stay within 1–16 MiB"
    );
    assert_eq!(
        config.http_request_timeout_sec,
        Some(DEFAULT_HTTP_REQUEST_TIMEOUT_SECS)
    );
    assert_eq!(
        config.http_header_read_timeout_sec,
        Some(DEFAULT_HTTP_HEADER_READ_TIMEOUT_SECS)
    );
}

/// Ensures the generated default configuration document contains the expected
/// defaults and omits unset optional fields.
#[test]
fn test_default_document_generation() {
    let value = Config::default_document("./webdis.schema.json");
    let obj = value
        .as_object()
        .expect("default document should be a JSON object");

    assert_eq!(
        obj.get("$schema").and_then(|v| v.as_str()),
        Some("./webdis.schema.json")
    );
    assert_eq!(
        obj.get("http_threads").and_then(|v| v.as_u64()),
        Some(DEFAULT_HTTP_THREADS as u64)
    );
    assert!(
        !obj.contains_key("runtime_worker_threads"),
        "runtime_worker_threads should be omitted when unset"
    );
    assert_eq!(
        obj.get("pool_size_per_thread").and_then(|v| v.as_u64()),
        Some(DEFAULT_POOL_SIZE_PER_THREAD as u64)
    );
    assert_eq!(
        obj.get("http_max_request_size").and_then(|v| v.as_u64()),
        Some(DEFAULT_HTTP_MAX_REQUEST_SIZE as u64)
    );
    assert_eq!(
        obj.get("http_request_timeout_sec").and_then(|v| v.as_u64()),
        Some(DEFAULT_HTTP_REQUEST_TIMEOUT_SECS)
    );
    assert_eq!(
        obj.get("http_header_read_timeout_sec")
            .and_then(|v| v.as_u64()),
        Some(DEFAULT_HTTP_HEADER_READ_TIMEOUT_SECS)
    );
    assert_eq!(
        obj.get("verbosity").and_then(|v| v.as_u64()),
        Some(DEFAULT_VERBOSITY as u64)
    );
    assert_eq!(
        obj.get("transport_mode").and_then(|v| v.as_str()),
        Some("rest")
    );
    assert_eq!(
        obj.get("grpc")
            .and_then(|v| v.as_object())
            .and_then(|grpc| grpc.get("port"))
            .and_then(|v| v.as_u64()),
        Some(7379)
    );
    assert!(!obj.contains_key("redis_auth"));
    assert!(
        !obj.contains_key("compat_hiredis"),
        "compat_hiredis should be omitted from the default document"
    );
}

/// Ensures the generated starter configuration stays intentionally small.
#[test]
fn test_starter_document_generation() {
    let value = Config::starter_document("./redis-web.schema.json");
    let obj = value
        .as_object()
        .expect("starter document should be a JSON object");

    assert_eq!(
        obj.get("$schema").and_then(|v| v.as_str()),
        Some("./redis-web.schema.json")
    );
    assert_eq!(
        obj.get("redis_host").and_then(|v| v.as_str()),
        Some("127.0.0.1")
    );
    assert_eq!(obj.get("redis_port").and_then(|v| v.as_u64()), Some(6379));
    assert_eq!(
        obj.get("http_host").and_then(|v| v.as_str()),
        Some("127.0.0.1")
    );
    assert_eq!(obj.get("http_port").and_then(|v| v.as_u64()), Some(7379));
    assert_eq!(obj.get("database").and_then(|v| v.as_u64()), Some(0));
    assert!(!obj.contains_key("compat_hiredis"));
    assert!(!obj.contains_key("websockets"));
}

/// Ensures legacy aliases (`threads`, `pool_size`) are mapped when canonical
/// fields are absent.
#[test]
fn test_legacy_alias_fallback() {
    let config_json = r#"{
        "redis_host": "127.0.0.1",
        "redis_port": 6379,
        "http_host": "0.0.0.0",
        "http_port": 7379,
        "threads": 6,
        "pool_size": 12,
        "database": 0
    }"#;

    let mut file = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
    write!(file, "{}", config_json).unwrap();
    let path = file.path().to_str().unwrap();

    let config = Config::new(path).unwrap();
    assert_eq!(config.http_threads, Some(6));
    assert_eq!(config.pool_size_per_thread, Some(12));
}

/// Ensures canonical fields override legacy aliases when both are present.
#[test]
fn test_legacy_alias_precedence() {
    let config_json = r#"{
        "redis_host": "127.0.0.1",
        "redis_port": 6379,
        "http_host": "0.0.0.0",
        "http_port": 7379,
        "threads": 2,
        "pool_size": 5,
        "http_threads": 8,
        "pool_size_per_thread": 25,
        "database": 0
    }"#;

    let mut file = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
    write!(file, "{}", config_json).unwrap();
    let path = file.path().to_str().unwrap();

    let config = Config::new(path).unwrap();
    assert_eq!(config.http_threads, Some(8));
    assert_eq!(config.pool_size_per_thread, Some(25));
}

/// Env-var expansion works for `$VARNAME` placeholders in string values.
///
/// This covers a compatibility feature from the original Webdis where config values can
/// be specified indirectly via environment variables (including for numeric fields like ports).
#[test]
fn test_env_var_expansion_works() {
    let _guard = ENV_LOCK.lock().unwrap();

    std::env::set_var("REDIS_HOST", "redis.example.test");
    std::env::set_var("REDIS_PORT", "6380");

    let config_json = r#"{
        "redis_host": "$REDIS_HOST",
        "redis_port": "$REDIS_PORT",
        "http_host": "127.0.0.1",
        "http_port": 7379,
        "database": 0
    }"#;

    let mut file = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
    write!(file, "{}", config_json).unwrap();
    let path = file.path().to_str().unwrap();

    let config = Config::new(path).unwrap();
    assert_eq!(config.redis_host, "redis.example.test");
    assert_eq!(config.redis_port, 6380);
}

/// Missing env vars referenced via `$VARNAME` produce a clear configuration error.
#[test]
fn test_env_var_expansion_missing_var_fails() {
    let _guard = ENV_LOCK.lock().unwrap();

    std::env::remove_var("MISSING_VAR");

    let config_json = r#"{
        "redis_host": "127.0.0.1",
        "redis_port": 6379,
        "http_host": "127.0.0.1",
        "http_port": 7379,
        "database": 0,
        "default_root": "$MISSING_VAR"
    }"#;

    let mut file = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
    write!(file, "{}", config_json).unwrap();
    let path = file.path().to_str().unwrap();

    let err = Config::new(path).expect_err("expected missing env var to fail config loading");
    let msg = err.to_string();
    assert!(
        msg.contains("MISSING_VAR"),
        "error should mention missing env var name, got: {msg}"
    );
    assert!(
        msg.contains("default_root"),
        "error should mention the config key path, got: {msg}"
    );
}

/// The `redis_socket` field is parsed when present.
#[test]
fn test_redis_socket_parses() {
    let config_json = r#"{
        "redis_socket": "/tmp/redis.sock"
    }"#;

    let mut file = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
    write!(file, "{}", config_json).unwrap();

    let config = Config::new(file.path().to_str().unwrap()).unwrap();
    assert_eq!(config.redis_socket.as_deref(), Some("/tmp/redis.sock"));
}

/// Env-var expansion works for `redis_socket` paths (like any other string field).
#[test]
fn test_redis_socket_env_var_expansion_works() {
    let _guard = ENV_LOCK.lock().unwrap();

    std::env::set_var("REDIS_SOCKET", "/tmp/redis.sock");

    let config_json = r#"{
        "redis_socket": "$REDIS_SOCKET"
    }"#;

    let mut file = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
    write!(file, "{}", config_json).unwrap();

    let config = Config::new(file.path().to_str().unwrap()).unwrap();
    assert_eq!(config.redis_socket.as_deref(), Some("/tmp/redis.sock"));
}

/// When both `redis_socket` and TCP settings are provided, `redis_socket` takes precedence.
///
/// We validate this by asserting we fail fast due to the socket path, even if TCP
/// fields are present (i.e., we don't attempt to interpret host/port instead).
#[test]
fn test_redis_socket_precedence_over_tcp() {
    let config_json = r#"{
        "redis_host": "127.0.0.1",
        "redis_port": 6379,
        "redis_socket": "/path/that/does/not/exist.sock"
    }"#;

    let mut file = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
    write!(file, "{}", config_json).unwrap();

    let config = Config::new(file.path().to_str().unwrap()).unwrap();
    let err =
        server::build_router(&config).expect_err("expected invalid redis_socket to fail fast");
    let msg = err.to_string();
    assert!(
        msg.contains("redis_socket"),
        "error should mention redis_socket, got: {msg}"
    );
}

/// TLS settings are rejected when `redis_socket` is used (TLS does not apply to UNIX sockets).
#[test]
fn test_redis_socket_rejects_ssl() {
    let config_json = r#"{
        "redis_socket": "/tmp/redis.sock",
        "ssl": {
            "enabled": true
        }
    }"#;

    let mut file = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
    write!(file, "{}", config_json).unwrap();

    let config = Config::new(file.path().to_str().unwrap()).unwrap();
    let err = server::build_router(&config).expect_err("expected ssl+redis_socket to be rejected");
    let msg = err.to_string();
    assert!(
        msg.contains("ssl is not supported with redis_socket"),
        "error should explain ssl/socket incompatibility, got: {msg}"
    );
}

/// Non-empty custom TLS fields are rejected at config load so they cannot silently no-op.
#[test]
fn test_ssl_unsupported_fields_rejected_at_config_load() {
    let config_json = r#"{
        "redis_host": "127.0.0.1",
        "redis_port": 6379,
        "ssl": {
            "enabled": true,
            "ca_cert_bundle": "/etc/redis-web/private-ca.pem"
        }
    }"#;

    let mut file = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
    write!(file, "{}", config_json).unwrap();

    let err = Config::new(file.path().to_str().unwrap())
        .expect_err("non-empty unsupported TLS field should fail config validation");
    let msg = err.to_string();
    assert!(
        msg.contains("unsupported ssl configuration field") && msg.contains("ca_cert_bundle"),
        "error should explain unsupported TLS fields, got: {msg}"
    );
}

/// Programmatic config bypassing the loader is still rejected when opening connections.
#[test]
fn test_runtime_rejects_unsupported_ssl_fields() {
    let mut config = Config::from_value(json!({ "ssl": { "enabled": true } })).unwrap();
    config.ssl = Some(redis_web_core::config::SslConfig {
        enabled: true,
        ca_cert_bundle: String::new(),
        path_to_certs: None,
        client_cert: "/etc/redis-web/client.pem".to_string(),
        client_key: String::new(),
        redis_sni: None,
    });

    let err = server::build_router(&config)
        .expect_err("create_pool should reject unsupported TLS fields");
    let msg = err.to_string();
    assert!(
        msg.contains("unsupported ssl configuration field") && msg.contains("client_cert"),
        "error should explain unsupported TLS fields, got: {msg}"
    );
}

/// The legacy `hiredis.keep_alive_sec` value is parsed and plumbed into Config.
#[test]
fn test_hiredis_keep_alive_sec_parses() {
    let config_json = r#"{
        "hiredis": { "keep_alive_sec": 15 }
    }"#;

    let mut file = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
    write!(file, "{}", config_json).unwrap();

    let config = Config::new(file.path().to_str().unwrap()).unwrap();
    assert_eq!(
        config.hiredis.as_ref().and_then(|h| h.keep_alive_sec),
        Some(15)
    );
}

#[test]
fn test_compat_hiredis_config_parses() {
    let config_json = r#"{
        "compat_hiredis": {
            "enabled": true,
            "path_prefix": "/bridge",
            "session_ttl_sec": 120,
            "max_sessions": 64,
            "max_pipeline_commands": 32,
            "max_session_creates_per_minute": 7
        }
    }"#;

    let mut file = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
    write!(file, "{}", config_json).unwrap();

    let config = Config::new(file.path().to_str().unwrap()).unwrap();
    let compat = config.compat_hiredis.expect("compat_hiredis should parse");
    assert!(compat.enabled);
    assert_eq!(compat.path_prefix, "/bridge");
    assert_eq!(compat.session_ttl_sec, 120);
    assert_eq!(compat.max_sessions, 64);
    assert_eq!(compat.max_pipeline_commands, 32);
    assert_eq!(compat.max_session_creates_per_minute, 7);
}

#[test]
fn test_compat_hiredis_config_rate_limit_default() {
    let config_json = r#"{
        "compat_hiredis": {
            "enabled": true,
            "path_prefix": "/bridge",
            "session_ttl_sec": 120,
            "max_sessions": 64,
            "max_pipeline_commands": 32
        }
    }"#;

    let mut file = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
    write!(file, "{}", config_json).unwrap();

    let config = Config::new(file.path().to_str().unwrap()).unwrap();
    let compat = config.compat_hiredis.expect("compat_hiredis should parse");
    assert_eq!(compat.max_session_creates_per_minute, 60);
}

#[test]
fn test_cors_config_parses_and_defaults_empty() {
    let default_config = Config::default();
    assert!(
        default_config
            .cors
            .as_ref()
            .map(|c| c.allowed_origins.is_empty())
            .unwrap_or(true),
        "CORS must not default to a wildcard"
    );

    let config_json = r#"{
        "cors": { "allowed_origins": ["https://app.example"] }
    }"#;
    let mut file = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
    write!(file, "{}", config_json).unwrap();
    let config = Config::new(file.path().to_str().unwrap()).unwrap();
    assert_eq!(
        config.cors.expect("cors should parse").allowed_origins,
        vec!["https://app.example".to_string()]
    );
}

#[test]
fn test_http_timeouts_reject_zero() {
    for key in ["http_request_timeout_sec", "http_header_read_timeout_sec"] {
        let err = Config::from_value(json!({ key: 0 }))
            .expect_err("zero timeout should be rejected to match schema minimum 1");
        assert!(
            err.to_string().contains(key),
            "error should name the invalid key, got: {err}"
        );
    }
}

#[test]
fn test_grpc_config_parses() {
    let config_json = r#"{
        "transport_mode": "grpc",
        "runtime_worker_threads": 6,
        "grpc": {
            "host": "127.0.0.1",
            "port": 50051,
            "enable_health_service": false,
            "enable_reflection": true,
            "max_decoding_message_size": 4096,
            "max_encoding_message_size": 8192
        }
    }"#;

    let mut file = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
    write!(file, "{}", config_json).unwrap();

    let config = Config::new(file.path().to_str().unwrap()).unwrap();
    assert_eq!(config.transport_mode, TransportMode::Grpc);
    assert_eq!(config.runtime_worker_threads, Some(6));
    assert_eq!(config.grpc.host, "127.0.0.1");
    assert_eq!(config.grpc.port, 50051);
    assert!(!config.grpc.enable_health_service);
    assert!(config.grpc.enable_reflection);
    assert_eq!(config.grpc.max_decoding_message_size, Some(4096));
    assert_eq!(config.grpc.max_encoding_message_size, Some(8192));
}

#[test]
fn test_default_document_can_use_redis_web_schema_reference() {
    let value = Config::default_document("./redis-web.schema.json");
    let obj = value
        .as_object()
        .expect("default document should be a JSON object");
    assert_eq!(
        obj.get("$schema").and_then(|v| v.as_str()),
        Some("./redis-web.schema.json")
    );
    assert!(
        !obj.contains_key("runtime_worker_threads"),
        "runtime_worker_threads should be omitted when unset"
    );
}

#[test]
fn test_legacy_webdis_fixture_still_loads() {
    let workspace_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root should exist")
        .to_path_buf();
    let legacy_path = workspace_root.join("docs/examples/config/webdis.legacy.json");
    let config = Config::new(legacy_path.to_str().expect("path should be valid"));
    assert!(
        config.is_ok(),
        "webdis.legacy.json should remain loadable for compatibility: {config:?}"
    );
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root should exist")
        .to_path_buf()
}

fn load_json(path: &Path) -> Value {
    let raw = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid JSON in {}: {e}", path.display()))
}

fn object_keys(value: &Value) -> BTreeSet<String> {
    value
        .as_object()
        .expect("expected JSON object")
        .keys()
        .cloned()
        .collect()
}

fn schema_property_keys(schema: &Value, pointer: &str) -> BTreeSet<String> {
    let node = if pointer.is_empty() {
        schema
    } else {
        schema
            .pointer(pointer)
            .unwrap_or_else(|| panic!("schema pointer {pointer} should exist"))
    };
    let properties = node
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or_else(|| panic!("schema node {pointer} should define properties"));
    properties.keys().cloned().collect()
}

/// Every Config field must be accepted by both schemas, and every schema property
/// must correspond to a real Config field (plus `$schema` and the two legacy aliases).
/// This catches a new field landing in `Config` without schema updates, or schema-only drift.
#[test]
fn test_schemas_match_config_fields() {
    let root = workspace_root();
    let expected_top_level: BTreeSet<String> =
        object_keys(&serde_json::to_value(Config::default()).unwrap())
            .into_iter()
            .chain(["$schema", "threads", "pool_size"].map(String::from))
            .collect();

    let ssl = SslConfig {
        enabled: false,
        ca_cert_bundle: String::new(),
        path_to_certs: None,
        client_cert: String::new(),
        client_key: String::new(),
        redis_sni: None,
    };
    let acl = AclConfig {
        disabled: None,
        enabled: None,
        http_basic_auth: None,
        ip: None,
    };
    let hiredis = HiRedisConfig {
        keep_alive_sec: None,
    };

    let expected_blocks: [(&str, BTreeSet<String>); 5] = [
        (
            "/$defs/grpcConfig",
            object_keys(&serde_json::to_value(GrpcConfig::default()).unwrap()),
        ),
        (
            "/$defs/compatHiredisConfig",
            object_keys(&serde_json::to_value(CompatHiRedisConfig::default()).unwrap()),
        ),
        (
            "/$defs/corsConfig",
            object_keys(&serde_json::to_value(CorsConfig::default()).unwrap()),
        ),
        (
            "/$defs/aclRule",
            object_keys(&serde_json::to_value(&acl).unwrap()),
        ),
        (
            "/$defs/sslConfig",
            object_keys(&serde_json::to_value(&ssl).unwrap()),
        ),
    ];

    for schema_file in ["redis-web.schema.json", "webdis.schema.json"] {
        let schema = load_json(&root.join(schema_file));

        assert_eq!(
            schema_property_keys(&schema, ""),
            expected_top_level,
            "{schema_file}: top-level properties must match Config fields plus $schema and legacy aliases"
        );
        assert_eq!(
            schema_property_keys(&schema, "/properties/hiredis"),
            object_keys(&serde_json::to_value(&hiredis).unwrap()),
            "{schema_file}: hiredis properties must match HiRedisConfig fields"
        );
        for (pointer, expected) in &expected_blocks {
            assert_eq!(
                schema_property_keys(&schema, pointer),
                *expected,
                "{schema_file}: {pointer} properties must match the corresponding Config block fields"
            );
        }
    }
}

fn validate_against_schema(
    value: &Value,
    schema: &Value,
    root: &Value,
    path: &str,
) -> Result<(), String> {
    let schema = match schema.get("$ref").and_then(Value::as_str) {
        Some(reference) => {
            let pointer = reference
                .strip_prefix('#')
                .ok_or_else(|| format!("{path}: unsupported $ref {reference}"))?;
            root.pointer(pointer)
                .ok_or_else(|| format!("{path}: unresolved $ref {reference}"))?
        }
        None => schema,
    };

    if let Some(options) = schema.get("oneOf").and_then(Value::as_array) {
        let matches = options
            .iter()
            .filter(|option| validate_against_schema(value, option, root, path).is_ok())
            .count();
        if matches != 1 {
            return Err(format!(
                "{path}: value did not match exactly one oneOf branch"
            ));
        }
    }

    if let Some(expected) = schema.get("enum").and_then(Value::as_array) {
        if !expected.contains(value) {
            return Err(format!("{path}: value not in enum"));
        }
    }

    if let Some(type_name) = schema.get("type").and_then(Value::as_str) {
        let matches_type = match type_name {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
            "boolean" => value.is_boolean(),
            other => return Err(format!("{path}: unsupported schema type {other}")),
        };
        if !matches_type {
            return Err(format!("{path}: expected type {type_name}, got {value}"));
        }
    }

    if let Some(minimum) = schema.get("minimum").and_then(Value::as_i64) {
        if value.as_i64().is_none_or(|actual| actual < minimum) {
            return Err(format!("{path}: value must be >= {minimum}"));
        }
    }
    if let Some(min_length) = schema.get("minLength").and_then(Value::as_u64) {
        if value
            .as_str()
            .is_none_or(|actual| actual.chars().count() < min_length as usize)
        {
            return Err(format!("{path}: string shorter than {min_length}"));
        }
    }

    if let Some(items) = schema.get("items") {
        if let Some(array) = value.as_array() {
            let min_items = schema.get("minItems").and_then(Value::as_u64).unwrap_or(0) as usize;
            let max_items = schema
                .get("maxItems")
                .and_then(Value::as_u64)
                .map(|max| max as usize);
            if array.len() < min_items {
                return Err(format!("{path}: array shorter than {min_items}"));
            }
            if let Some(max) = max_items {
                if array.len() > max {
                    return Err(format!("{path}: array longer than {max}"));
                }
            }
            for (idx, item) in array.iter().enumerate() {
                validate_against_schema(item, items, root, &format!("{path}[{idx}]"))?;
            }
        }
    }

    if let Some(object) = value.as_object() {
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(key) {
                    return Err(format!("{path}: missing required key {key}"));
                }
            }
        }
        let properties = schema.get("properties").and_then(Value::as_object);
        let deny_unknown = schema.get("additionalProperties") == Some(&Value::Bool(false));
        for (key, child) in object {
            match properties.and_then(|props| props.get(key)) {
                Some(child_schema) => {
                    validate_against_schema(child, child_schema, root, &format!("{path}.{key}"))?
                }
                None if deny_unknown => {
                    return Err(format!("{path}: unknown property {key}"));
                }
                None => {}
            }
        }
    }

    Ok(())
}

/// The generated default document must validate against both schemas, including
/// nested blocks such as `grpc`, after unset optional nulls are pruned.
#[test]
fn test_default_document_validates_against_schemas() {
    let root = workspace_root();
    for schema_file in ["redis-web.schema.json", "webdis.schema.json"] {
        let schema = load_json(&root.join(schema_file));
        let value = Config::default_document("./redis-web.schema.json");
        if let Err(err) = validate_against_schema(&value, &schema, &schema, "$") {
            panic!("default document must validate against {schema_file}: {err}");
        }
        let grpc = value
            .get("grpc")
            .and_then(Value::as_object)
            .expect("default document should contain grpc object");
        assert!(!grpc.contains_key("max_decoding_message_size"));
        assert!(!grpc.contains_key("max_encoding_message_size"));
    }
}

/// Every canonical sample config must validate against `redis-web.schema.json`,
/// including rejecting unknown keys. This prevents samples and schema from drifting apart.
#[test]
fn test_samples_validate_against_redis_web_schema() {
    let root = workspace_root();
    let schema = load_json(&root.join("redis-web.schema.json"));
    for sample in [
        "redis-web.json",
        "redis-web.min.json",
        "redis-web.prod.json",
        "docs/examples/config/redis-web.grpc.json",
    ] {
        let value = load_json(&root.join(sample));
        if let Err(err) = validate_against_schema(&value, &schema, &schema, "$") {
            panic!("{sample} must validate against redis-web.schema.json: {err}");
        }
    }
}

/// The schema validator itself must reject unknown keys inside top-level and nested blocks,
/// so the sample validation test cannot silently pass on drift.
#[test]
fn test_schema_validator_rejects_unknown_keys() {
    let root = workspace_root();
    let schema = load_json(&root.join("redis-web.schema.json"));

    let top_level = load_json(&root.join("redis-web.min.json"));
    let mut with_unknown = top_level.clone();
    with_unknown["unknown_future_field"] = json!(true);
    assert!(validate_against_schema(&with_unknown, &schema, &schema, "$").is_err());

    let mut nested_unknown = top_level.clone();
    nested_unknown["grpc"] = json!({ "unknown_nested": 1 });
    assert!(validate_against_schema(&nested_unknown, &schema, &schema, "$").is_err());
}

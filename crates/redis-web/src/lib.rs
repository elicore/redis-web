#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use clap::Parser;
use redis_web_compat::{
    legacy_alias_notice, resolve_default_config, InvocationKind, LEGACY_CONFIG_NAME,
};
use redis_web_core::config::{Config, ConfigError, TransportMode, DEFAULT_VERBOSITY};
#[cfg(feature = "grpc")]
use redis_web_runtime::grpc;
use redis_web_runtime::server;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;
use std::process;
use tracing::info;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

const HTTP_APP_NAME: &str = "redis-web";
#[cfg(feature = "grpc")]
const GRPC_APP_NAME: &str = "redis-web-grpc";

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Path to configuration file (positional form)
    config: Option<String>,

    /// Path to configuration file
    #[arg(long = "config")]
    config_path: Option<String>,

    /// Write the default configuration to --config (or default file) and exit
    #[arg(long)]
    write_default_config: bool,

    /// Write the minimal starter configuration to --config (or starter file) and exit
    #[arg(long)]
    write_minimal_config: bool,
}

#[derive(Debug)]
pub enum ConfigWriteError {
    AlreadyExists(String),
    Serialize(serde_json::Error),
    Io(io::Error),
}

impl fmt::Display for ConfigWriteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyExists(path) => write!(formatter, "{path} already exists"),
            Self::Serialize(error) => {
                write!(formatter, "failed to serialize configuration: {error}")
            }
            Self::Io(error) => write!(formatter, "failed to write configuration: {error}"),
        }
    }
}

impl std::error::Error for ConfigWriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::AlreadyExists(_) => None,
            Self::Serialize(error) => Some(error),
            Self::Io(error) => Some(error),
        }
    }
}

impl From<serde_json::Error> for ConfigWriteError {
    fn from(error: serde_json::Error) -> Self {
        Self::Serialize(error)
    }
}

impl From<io::Error> for ConfigWriteError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Debug)]
pub enum StartupError {
    Config(ConfigError),
    InvalidArguments(String),
    WriteConfig {
        mode: &'static str,
        source: ConfigWriteError,
    },
    RuntimeBuild(io::Error),
    ServerBuild(server::ServerBuildError),
    Serve {
        transport: &'static str,
        source: io::Error,
    },
}

impl fmt::Display for StartupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(error) => write!(formatter, "Failed to load configuration: {error}"),
            Self::InvalidArguments(message) => formatter.write_str(message),
            Self::WriteConfig { mode, source } => {
                write!(formatter, "Failed to write {mode} configuration: {source}")
            }
            Self::RuntimeBuild(error) => {
                write!(formatter, "Failed to build Tokio runtime: {error}")
            }
            Self::ServerBuild(error) => {
                write!(
                    formatter,
                    "Server startup failed during runtime build: {error}"
                )
            }
            Self::Serve { transport, source } => {
                write!(formatter, "Failed to serve {transport} traffic: {source}")
            }
        }
    }
}

impl std::error::Error for StartupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Config(error) => Some(error),
            Self::InvalidArguments(_) => None,
            Self::WriteConfig { source, .. } => Some(source),
            Self::RuntimeBuild(error) => Some(error),
            Self::ServerBuild(error) => Some(error),
            Self::Serve { source, .. } => Some(source),
        }
    }
}

pub fn run(kind: InvocationKind) {
    if let Err(error) = run_rest(kind) {
        eprintln!("{error}");
        process::exit(1);
    }
}

#[cfg(feature = "grpc")]
pub fn run_grpc(kind: InvocationKind) {
    if let Err(error) = run_grpc_entry(kind) {
        eprintln!("{error}");
        process::exit(1);
    }
}

fn run_rest(kind: InvocationKind) -> Result<(), StartupError> {
    if matches!(kind, InvocationKind::LegacyAlias) {
        eprintln!("{}", legacy_alias_notice());
    }

    let Some(LoadedConfig {
        config,
        config_path,
    }) = load_config(kind)?
    else {
        return Ok(());
    };
    init_logging(&config, &config_path, HTTP_APP_NAME);
    if config.transport_mode != TransportMode::Rest {
        return Err(StartupError::InvalidArguments(format!(
            "{} only serves REST/WebSocket traffic. Use `redis-web-grpc` for gRPC configs.",
            HTTP_APP_NAME
        )));
    }

    start_http_runtime(config)
}

#[cfg(feature = "grpc")]
fn run_grpc_entry(kind: InvocationKind) -> Result<(), StartupError> {
    if matches!(kind, InvocationKind::LegacyAlias) {
        eprintln!("{}", legacy_alias_notice());
    }

    let Some(LoadedConfig {
        config,
        config_path,
    }) = load_config(kind)?
    else {
        return Ok(());
    };
    init_logging(&config, &config_path, GRPC_APP_NAME);
    if config.transport_mode != TransportMode::Grpc {
        return Err(StartupError::InvalidArguments(format!(
            "{} requires `transport_mode: \"grpc\"` in the config file.",
            GRPC_APP_NAME
        )));
    }

    start_grpc_runtime(config)
}

struct LoadedConfig {
    config: Config,
    config_path: String,
}

fn load_config(kind: InvocationKind) -> Result<Option<LoadedConfig>, StartupError> {
    let args = Args::parse();
    let explicit_config = args.config_path.or(args.config);
    let has_explicit_config = explicit_config.is_some();
    if args.write_default_config && args.write_minimal_config {
        return Err(StartupError::InvalidArguments(
            "`--write-default-config` and `--write-minimal-config` cannot be combined.".to_string(),
        ));
    }

    let config_path = explicit_config.clone().unwrap_or_else(|| {
        if args.write_minimal_config {
            kind.default_minimal_config_name().to_string()
        } else if args.write_default_config {
            kind.default_config_name().to_string()
        } else {
            resolve_default_config(kind)
        }
    });

    if !has_explicit_config
        && matches!(kind, InvocationKind::Canonical)
        && config_path == LEGACY_CONFIG_NAME
    {
        eprintln!(
            "[compat] No `redis-web.json` or `redis-web.min.json` found. Falling back to legacy `{}`.",
            LEGACY_CONFIG_NAME
        );
    }

    if args.write_default_config {
        write_default_config(&config_path, kind).map_err(|source| StartupError::WriteConfig {
            mode: "default",
            source,
        })?;
        println!("Default configuration written to {}", config_path);
        return Ok(None);
    }

    if args.write_minimal_config {
        write_minimal_config(&config_path, kind).map_err(|source| StartupError::WriteConfig {
            mode: "minimal",
            source,
        })?;
        println!("Minimal configuration written to {}", config_path);
        return Ok(None);
    }

    let config = Config::new(&config_path).map_err(StartupError::Config)?;

    Ok(Some(LoadedConfig {
        config,
        config_path,
    }))
}

fn init_logging(config: &Config, config_path: &str, app_name: &str) {
    let log_level = match config.verbosity.unwrap_or(DEFAULT_VERBOSITY) {
        0 => tracing::Level::ERROR,
        1 => tracing::Level::WARN,
        2 => tracing::Level::INFO,
        3 => tracing::Level::INFO,
        4 => tracing::Level::DEBUG,
        _ => tracing::Level::TRACE,
    };

    tracing_subscriber::registry()
        .with(tracing_subscriber::filter::LevelFilter::from_level(
            log_level,
        ))
        .with(tracing_subscriber::fmt::layer())
        .init();

    info!("Starting {}", app_name);
    info!("Using configuration file: {}", config_path);
    info!("Configuration loaded successfully: {:?}", config);
    info!(
        "Logging initialized at level {:?}, destination: stderr",
        log_level
    );
}

fn start_http_runtime(config: Config) -> Result<(), StartupError> {
    info!("Building Tokio runtime");
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    runtime.enable_all();
    if let Some(worker_threads) = config.runtime_worker_threads {
        runtime.worker_threads(worker_threads);
    }
    let runtime = runtime.build().map_err(StartupError::RuntimeBuild)?;
    runtime.block_on(async_main_http(config))
}

#[cfg(feature = "grpc")]
fn start_grpc_runtime(config: Config) -> Result<(), StartupError> {
    info!("Building Tokio runtime");
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    runtime.enable_all();
    if let Some(worker_threads) = config.runtime_worker_threads {
        runtime.worker_threads(worker_threads);
    }
    let runtime = runtime.build().map_err(StartupError::RuntimeBuild)?;
    runtime.block_on(async_main_grpc(config))
}

async fn async_main_http(config: Config) -> Result<(), StartupError> {
    let components = server::build_runtime(&config).map_err(StartupError::ServerBuild)?;

    let app = server::build_router_from_components(&config, components);

    info!(
        "Starting HTTP server on {}:{}",
        config.http_host, config.http_port
    );
    server::serve(&config, app)
        .await
        .map_err(|source| StartupError::Serve {
            transport: "HTTP",
            source,
        })
}

#[cfg(feature = "grpc")]
async fn async_main_grpc(config: Config) -> Result<(), StartupError> {
    let components = server::build_runtime(&config).map_err(StartupError::ServerBuild)?;

    log_ignored_rest_settings(&config);
    info!(
        "Starting gRPC server on {}:{}",
        config.grpc.host, config.grpc.port
    );
    grpc::serve(&config, components.app_state)
        .await
        .map_err(|source| StartupError::Serve {
            transport: "gRPC",
            source,
        })
}

#[cfg(feature = "grpc")]
fn log_ignored_rest_settings(config: &Config) {
    let mut ignored = Vec::new();
    if config.websockets {
        ignored.push("websockets");
    }
    if config.default_root.is_some() {
        ignored.push("default_root");
    }
    if config
        .compat_hiredis
        .as_ref()
        .is_some_and(|cfg| cfg.enabled)
    {
        ignored.push("compat_hiredis");
    }
    if config.http_host != "0.0.0.0" || config.http_port != 7379 {
        ignored.push("http_host/http_port");
    }

    if !ignored.is_empty() {
        info!(
            "Ignoring REST-only settings in gRPC mode: {}",
            ignored.join(", ")
        );
    }
}

fn write_default_config(path: &str, kind: InvocationKind) -> Result<(), ConfigWriteError> {
    write_generated_config(path, Config::default_document(kind.default_schema_path()))
}

fn write_minimal_config(path: &str, kind: InvocationKind) -> Result<(), ConfigWriteError> {
    write_generated_config(path, Config::starter_document(kind.default_schema_path()))
}

fn write_generated_config(path: &str, value: serde_json::Value) -> Result<(), ConfigWriteError> {
    let path_ref = Path::new(path);
    if path_ref.exists() {
        return Err(ConfigWriteError::AlreadyExists(path.to_string()));
    }

    let json = serde_json::to_string_pretty(&value)?;
    fs::write(path_ref, format!("{json}\n"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_error_display_is_structured() {
        let error = StartupError::InvalidArguments("bad flag combination".to_string());
        assert_eq!(error.to_string(), "bad flag combination");

        let write = StartupError::WriteConfig {
            mode: "default",
            source: ConfigWriteError::AlreadyExists("redis-web.json".to_string()),
        };
        assert_eq!(
            write.to_string(),
            "Failed to write default configuration: redis-web.json already exists"
        );
    }

    #[test]
    fn write_config_refuses_existing_file_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("existing.json");
        fs::write(&path, "{}").unwrap();

        let error = write_default_config(path.to_str().unwrap(), InvocationKind::Canonical)
            .expect_err("existing config must be rejected");
        assert!(matches!(error, ConfigWriteError::AlreadyExists(_)));
        assert!(error.to_string().contains("already exists"));
    }
}

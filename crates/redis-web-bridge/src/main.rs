//! `redis-web-bridge`: HTTP bridge implementing the zedis-bridge `/v1/*` API.

use clap::Parser;
use redis_web_bridge::auth::SignupPolicy;
use redis_web_bridge::layout::ConfigDir;
use redis_web_bridge::state::BridgeOptions;
use redis_web_bridge::{routes, AppState};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process;
use std::sync::Arc;

#[derive(Parser, Debug)]
#[command(
    name = "redis-web-bridge",
    version,
    about = "HTTP bridge that forwards RESP frames to the Redis servers the bridge has configured.",
    long_about = "HTTP bridge serving the zedis-bridge /v1 contract: /v1/exec, sessions, server registry, accounts and admin routes. Listens on 127.0.0.1:7379 by default."
)]
struct Args {
    /// Address to listen on (default 127.0.0.1:7379)
    #[arg(long, env = "ZEDIS_BRIDGE_LISTEN", default_value = "127.0.0.1:7379")]
    listen: String,

    /// Config/state directory (default $ZEDIS_CONFIG_DIR or ~/.config/zedis-bridge)
    #[arg(long, env = "ZEDIS_BRIDGE_CONFIG_DIR")]
    config_dir: Option<PathBuf>,

    /// Mount the API and page under this path prefix
    #[arg(long, env = "ZEDIS_BRIDGE_BASE_PATH")]
    base_path: Option<String>,

    /// Serve the web build from this directory (M3 static-web work wires it up)
    #[arg(long)]
    static_dir: Option<PathBuf>,

    /// Append one JSON audit line per audited event
    #[arg(long)]
    audit_log: bool,

    /// Do not mark the login cookie Secure
    #[arg(long)]
    insecure_cookie: bool,

    /// Trust this header's identity (requires --trusted-proxy)
    #[arg(long, env = "ZEDIS_BRIDGE_TRUSTED_HEADER")]
    trusted_header: Option<String>,

    /// Comma-separated CIDRs allowed to assert --trusted-header
    #[arg(long, env = "ZEDIS_BRIDGE_TRUSTED_PROXY")]
    trusted_proxy: Option<String>,

    /// Allow account signups: off (default), open, or approval
    #[arg(long, env = "ZEDIS_BRIDGE_SIGNUP")]
    signup: Option<String>,
}

fn normalize_base_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if !trimmed.starts_with('/') {
        return Err(format!("--base-path '{raw}' must start with '/'"));
    }
    Ok(trimmed.to_string())
}

fn run(args: Args) -> Result<(), String> {
    if args.trusted_header.is_some() != args.trusted_proxy.is_some() {
        return Err("--trusted-header and --trusted-proxy must be given together".to_string());
    }
    let trusted_proxy = match &args.trusted_proxy {
        Some(list) => {
            let cidrs: Vec<String> = list
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if cidrs.is_empty() {
                return Err("--trusted-proxy needs at least one CIDR".to_string());
            }
            Some(cidrs)
        }
        None => None,
    };
    let signup = SignupPolicy::from_setting(args.signup.as_deref())?;
    let base_path = normalize_base_path(args.base_path.as_deref().unwrap_or(""))?;
    if args.audit_log {
        // ensure dir exists for audit file later
    }
    let dir = match args.config_dir {
        Some(path) => ConfigDir::at(path),
        None => ConfigDir::from_env()?,
    };
    let state = Arc::new(AppState::open(
        dir,
        BridgeOptions {
            base_path,
            static_dir: args.static_dir,
            audit_log: args.audit_log,
            insecure_cookie: args.insecure_cookie,
            trusted_header: args.trusted_header,
            trusted_proxy,
            signup,
            listen: args.listen.clone(),
        },
    )?);

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to build tokio runtime: {e}"))?;
    runtime.block_on(async move {
        let app = routes::router(state);
        let listener = tokio::net::TcpListener::bind(&args.listen)
            .await
            .map_err(|e| format!("cannot bind {}: {e}", args.listen))?;
        tracing::info!("redis-web-bridge listening on {}", args.listen);
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .map_err(|e| format!("server error: {e}"))
    })
}

fn main() {
    let args = Args::parse();
    if let Err(error) = run(args) {
        eprintln!("redis-web-bridge: {error}");
        process::exit(1);
    }
}

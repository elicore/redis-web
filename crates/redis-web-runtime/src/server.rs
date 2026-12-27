use crate::executor::RedisCommandExecutor;
use crate::handler;
use crate::pubsub::{self, PubSubManager};
use crate::redis::{self, DatabasePoolRegistry};
use crate::websocket;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Extension, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
#[cfg(feature = "compat")]
use axum::routing::{delete, post};
use axum::{
    routing::{get, options},
    Router,
};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder as ConnectionBuilder;
use hyper_util::service::TowerToHyperService;
use redis_web_core::acl;
use redis_web_core::config::{
    Config, TransportMode, DEFAULT_HTTP_HEADER_READ_TIMEOUT_SECS, DEFAULT_HTTP_MAX_REQUEST_SIZE,
    DEFAULT_HTTP_REQUEST_TIMEOUT_SECS,
};
use redis_web_core::interfaces::{CommandExecutor, RequestParser};
use redis_web_core::request::WebdisRequestParser;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tower_http::timeout::TimeoutLayer;
use tracing::{error, info};

use crate::handler::AppState;

pub use crate::redis::RedisCreatePoolError;

/// Injectable dependencies for embedding redis-web with custom parser/executor
/// implementations.
///
/// Construct this with [`ServerDependencies::new`]; fields stay private so new
/// required dependencies can be added without breaking embedders.
#[non_exhaustive]
pub struct ServerDependencies {
    request_parser: Arc<dyn RequestParser>,
    command_executor: Arc<dyn CommandExecutor>,
}

impl ServerDependencies {
    /// Creates dependencies from a custom request parser and command executor.
    pub fn new(
        request_parser: Arc<dyn RequestParser>,
        command_executor: Arc<dyn CommandExecutor>,
    ) -> Self {
        Self {
            request_parser,
            command_executor,
        }
    }
}

/// Built runtime pieces available to embeddings that need direct state access
/// (for example, serving the gRPC surface).
#[non_exhaustive]
pub struct RuntimeComponents {
    app_state: Arc<AppState>,
    compat_hiredis: Option<handler::CompatSessionHandle>,
}

impl RuntimeComponents {
    /// Returns the shared application state for transport adapters.
    pub fn app_state(&self) -> Arc<AppState> {
        Arc::clone(&self.app_state)
    }

    /// Consumes the components and returns the shared application state.
    pub fn into_app_state(self) -> Arc<AppState> {
        self.app_state
    }
}

/// Builder for constructing a router or runtime from config and dependencies.
///
/// Default Redis pools, Pub/Sub manager, and optional compat session manager are
/// derived from `config`; callers only provide the parser/executor pair they
/// want to customize.
pub struct ServerBuilder<'a> {
    config: &'a Config,
    dependencies: ServerDependencies,
    pubsub_manager: PubSubManager,
    compat_hiredis: Option<handler::CompatSessionHandle>,
}

impl<'a> ServerBuilder<'a> {
    /// Creates a builder with default Redis resources for `config`.
    pub fn new(
        config: &'a Config,
        dependencies: ServerDependencies,
    ) -> Result<Self, ServerBuildError> {
        let (_redis_pools, pubsub_manager, compat_hiredis) = create_runtime_resources(config)?;
        Ok(Self {
            config,
            dependencies,
            pubsub_manager,
            compat_hiredis,
        })
    }

    /// Builds the application state and optional compat handle.
    pub fn build_runtime(self) -> Result<RuntimeComponents, ServerBuildError> {
        build_runtime_from_parts(
            self.config,
            self.dependencies,
            self.pubsub_manager,
            self.compat_hiredis,
        )
    }

    /// Builds the Axum router wired to the configured redis-web routes.
    pub fn build_router(self) -> Result<Router, ServerBuildError> {
        let config = self.config;
        let components = self.build_runtime()?;
        Ok(build_router_from_components(config, components))
    }
}

fn create_runtime_resources(
    config: &Config,
) -> Result<
    (
        Arc<DatabasePoolRegistry>,
        PubSubManager,
        Option<handler::CompatSessionHandle>,
    ),
    ServerBuildError,
> {
    #[cfg(not(feature = "compat"))]
    if matches!(
        (config.transport_mode, config.compat_hiredis.as_ref()),
        (TransportMode::Rest, Some(cfg)) if cfg.enabled
    ) {
        return Err(ServerBuildError::CompatFeatureDisabled);
    }

    info!("Initializing Redis command pool");
    let redis_pool = redis::create_pool(config).map_err(ServerBuildError::RedisPool)?;
    let redis_pools = Arc::new(DatabasePoolRegistry::new(config.clone(), redis_pool));

    info!("Initializing Redis pub/sub client");
    let pubsub_client = redis::create_pubsub_client(config).map_err(ServerBuildError::PubSub)?;
    let pubsub_manager = pubsub::PubSubManager::new(pubsub_client);

    #[cfg(feature = "compat")]
    let compat_hiredis = match (config.transport_mode, config.compat_hiredis.as_ref()) {
        (TransportMode::Rest, Some(cfg)) if cfg.enabled => {
            let manager = crate::compat::CompatSessionManager::new(config)
                .map_err(ServerBuildError::Compat)?;
            Some(Arc::new(manager))
        }
        _ => None,
    };
    #[cfg(not(feature = "compat"))]
    let compat_hiredis = None;

    Ok((redis_pools, pubsub_manager, compat_hiredis))
}

/// Builds a server state and router from config and injected dependencies.
///
/// This function is suitable for embedding in another process that already has
/// its own Tokio runtime and needs to host redis-web beside other services.
pub fn build_router_with_dependencies(
    config: &Config,
    dependencies: ServerDependencies,
) -> Result<Router, ServerBuildError> {
    ServerBuilder::new(config, dependencies)?.build_router()
}

/// Builds runtime components from config and injected dependencies.
pub fn build_runtime_with_dependencies(
    config: &Config,
    dependencies: ServerDependencies,
) -> Result<RuntimeComponents, ServerBuildError> {
    ServerBuilder::new(config, dependencies)?.build_runtime()
}

fn build_runtime_from_parts(
    config: &Config,
    dependencies: ServerDependencies,
    pubsub_manager: PubSubManager,
    compat_hiredis: Option<handler::CompatSessionHandle>,
) -> Result<RuntimeComponents, ServerBuildError> {
    let acl = acl::Acl::new(config.acl.clone()).map_err(ServerBuildError::Acl)?;
    let max_request_size = config
        .http_max_request_size
        .unwrap_or(DEFAULT_HTTP_MAX_REQUEST_SIZE);
    #[cfg(feature = "compat")]
    let state_compat_hiredis = compat_hiredis.clone();
    #[cfg(not(feature = "compat"))]
    let state_compat_hiredis = compat_hiredis;
    let app_state = Arc::new(AppState {
        default_database: config.database,
        request_parser: dependencies.request_parser,
        command_executor: dependencies.command_executor,
        acl,
        pubsub: pubsub_manager,
        compat_hiredis: state_compat_hiredis,
        cors: config.cors.clone().unwrap_or_default(),
        max_request_size,
    });

    Ok(RuntimeComponents {
        app_state,
        compat_hiredis,
    })
}

fn build_router_from_components(config: &Config, components: RuntimeComponents) -> Router {
    let app_state = components.app_state;

    let mut app = Router::new()
        .route(
            "/{*command}",
            get(handler::handle_get)
                .post(handler::handle_post)
                .put(handler::handle_put)
                .options(handler::handle_options),
        )
        .route("/SUBSCRIBE/{*channel}", get(pubsub::handle_subscribe));

    #[cfg(feature = "compat")]
    if let Some(compat) = components.compat_hiredis {
        let prefix = compat.settings().path_prefix.clone();
        let create_path = format!("{}/session", prefix);
        let delete_path = format!("{}/session/{{session_id}}", prefix);
        let cmd_path = format!("{}/cmd/{{*session_id}}", prefix);
        let stream_path = format!("{}/stream/{{*session_id}}", prefix);
        let ws_path = format!("{}/ws/{{session_id}}", prefix);

        app = app
            .route(
                &create_path,
                post(crate::compat::create_session).options(handler::handle_options),
            )
            .route(&delete_path, delete(crate::compat::delete_session))
            .route(&cmd_path, post(crate::compat::command_raw))
            .route(&stream_path, get(crate::compat::stream_raw))
            .route(&ws_path, get(crate::compat::ws_raw));
    }
    #[cfg(not(feature = "compat"))]
    let _ = components.compat_hiredis;

    if let Some(default_root) = config.default_root.clone() {
        app = app.route(
            "/",
            get(move |state, addr, headers, query| {
                handler::handle_default_root(state, addr, headers, query, default_root)
            })
            .options(handler::handle_options),
        );
    } else {
        app = app.route("/", options(handler::handle_options));
    }

    if config.websockets {
        app = app.route("/.json", get(websocket::ws_handler));
        app = app.route("/.raw", get(websocket::ws_handler_raw));
    }

    let cors_allowed_origins = config
        .cors
        .as_ref()
        .map(|cors| cors.allowed_origins.clone())
        .unwrap_or_default();

    let request_timeout = Duration::from_secs(
        config
            .http_request_timeout_sec
            .unwrap_or(DEFAULT_HTTP_REQUEST_TIMEOUT_SECS),
    );

    app.layer(DefaultBodyLimit::max(
        config
            .http_max_request_size
            .unwrap_or(DEFAULT_HTTP_MAX_REQUEST_SIZE),
    ))
    .layer(TimeoutLayer::with_status_code(
        StatusCode::REQUEST_TIMEOUT,
        request_timeout,
    ))
    .layer(middleware::from_fn_with_state(
        Arc::new(cors_allowed_origins),
        security_headers_middleware,
    ))
    .with_state(app_state)
}

/// Adds `X-Content-Type-Options: nosniff` to every response and applies
/// allowlist-based CORS headers when the request `Origin` is configured.
async fn security_headers_middleware(
    State(allowed_origins): State<Arc<Vec<String>>>,
    request: Request,
    next: Next,
) -> Response {
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);

    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );

    if !allowed_origins.is_empty() {
        headers.append(header::VARY, HeaderValue::from_static("Origin"));
    }

    if let Some(origin) = origin {
        if allowed_origins.iter().any(|allowed| allowed == "*") {
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                HeaderValue::from_static("*"),
            );
        } else if allowed_origins.iter().any(|allowed| allowed == &origin) {
            if let Ok(value) = HeaderValue::from_str(&origin) {
                headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
            }
        }
    }

    response
}

/// Builds the default redis-web router using the built-in parser and Redis executor.
pub fn build_router(config: &Config) -> Result<Router, ServerBuildError> {
    let components = build_runtime(config)?;
    Ok(build_router_from_components(config, components))
}

/// Builds the default runtime components using the built-in parser and Redis executor.
pub fn build_runtime(config: &Config) -> Result<RuntimeComponents, ServerBuildError> {
    let (redis_pools, pubsub_manager, compat_hiredis) = create_runtime_resources(config)?;
    let dependencies = ServerDependencies::new(
        Arc::new(WebdisRequestParser),
        Arc::new(RedisCommandExecutor::new(redis_pools.clone())),
    );

    build_runtime_from_parts(config, dependencies, pubsub_manager, compat_hiredis)
}

/// Serves a pre-built Axum router on the configured host/port.
pub async fn serve(config: &Config, app: Router) -> Result<(), std::io::Error> {
    let ip: IpAddr = config.http_host.parse().map_err(|_| {
        let err = std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid HTTP host {}", config.http_host),
        );
        error!("{}", err);
        err
    })?;
    let addr = SocketAddr::from((ip, config.http_port));
    info!("Binding HTTP listener to {}", addr);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!("HTTP listener bound to {}", addr);
    serve_with_listener(config, app, listener).await
}

/// Serves a pre-built Axum router on an already-bound TCP listener with
/// request-header and response timeouts enforced.
pub async fn serve_with_listener(
    config: &Config,
    app: Router,
    listener: tokio::net::TcpListener,
) -> Result<(), std::io::Error> {
    let header_read_timeout = Duration::from_secs(
        config
            .http_header_read_timeout_sec
            .unwrap_or(DEFAULT_HTTP_HEADER_READ_TIMEOUT_SECS),
    );

    loop {
        let (stream, remote_addr) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(err) => {
                if !matches!(
                    err.kind(),
                    std::io::ErrorKind::ConnectionRefused
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::ConnectionReset
                ) {
                    error!("accept error: {err}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                continue;
            }
        };

        let io = TokioIo::new(stream);
        let service = app.clone().layer(Extension(ConnectInfo(remote_addr)));
        let hyper_service = TowerToHyperService::new(service);

        tokio::spawn(async move {
            let mut builder = ConnectionBuilder::new(TokioExecutor::new());
            builder
                .http1()
                .timer(TokioTimer::new())
                .header_read_timeout(header_read_timeout);
            builder.http2().enable_connect_protocol();

            if let Err(err) = builder
                .serve_connection_with_upgrades(io, hyper_service)
                .await
            {
                tracing::debug!("HTTP connection error: {err}");
            }
        });
    }
}

#[derive(Debug)]
pub enum ServerBuildError {
    RedisPool(redis::RedisCreatePoolError),
    PubSub(::redis::RedisError),
    #[cfg(feature = "compat")]
    Compat(::redis::RedisError),
    CompatFeatureDisabled,
    Acl(redis_web_core::acl::AclError),
}

impl std::fmt::Display for ServerBuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServerBuildError::RedisPool(error) => write!(f, "failed to create Redis pool: {error}"),
            ServerBuildError::PubSub(error) => {
                write!(f, "failed to create Redis pub/sub client: {error}")
            }
            #[cfg(feature = "compat")]
            ServerBuildError::Compat(error) => {
                write!(
                    f,
                    "failed to create hiredis-compat session manager: {error}"
                )
            }
            ServerBuildError::CompatFeatureDisabled => write!(
                f,
                "compat_hiredis is enabled but this redis-web build was compiled without the `compat` feature"
            ),
            ServerBuildError::Acl(error) => write!(f, "invalid ACL configuration: {error}"),
        }
    }
}

impl std::error::Error for ServerBuildError {}

#[cfg(all(test, not(feature = "compat")))]
mod tests {
    use super::*;
    use redis_web_core::config::CompatHiRedisConfig;

    #[test]
    fn compat_config_fails_clearly_when_feature_disabled() {
        let mut config = Config::default();
        config.transport_mode = TransportMode::Rest;
        config.compat_hiredis = Some(CompatHiRedisConfig {
            enabled: true,
            ..CompatHiRedisConfig::default()
        });

        let error = match build_runtime(&config) {
            Ok(_) => panic!("enabled compat_hiredis must fail without the compat feature"),
            Err(error) => error,
        };
        assert!(matches!(error, ServerBuildError::CompatFeatureDisabled));
        assert!(error.to_string().contains("`compat` feature"));
    }
}

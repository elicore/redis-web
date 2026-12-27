//! Compile-time contract tests for the documented embedding API surface.
//!
//! Integration tests only see exported items, so this fails if the supported
//! constructor/builder surface or exported types are accidentally narrowed away.

use redis_web_core::config::Config;
use redis_web_core::interfaces::{
    CommandExecutionError, CommandExecutor, ExecutableCommand, ExecutionFuture,
};
use redis_web_core::request::WebdisRequestParser;
use redis_web_runtime::server::{self, ServerBuilder, ServerDependencies};
use redis_web_runtime::AppState;
use std::sync::Arc;

struct UnusedExecutor;

impl CommandExecutor for UnusedExecutor {
    fn execute<'a>(&'a self, _request: &'a ExecutableCommand) -> ExecutionFuture<'a> {
        Box::pin(async {
            Err(CommandExecutionError::ServiceUnavailable(
                "embedding test executor".to_string(),
            ))
        })
    }
}

fn dependencies() -> ServerDependencies {
    ServerDependencies::new(Arc::new(WebdisRequestParser), Arc::new(UnusedExecutor))
}

#[tokio::test]
async fn documented_embedding_surface_builds_routers_and_state() {
    let config = Config::default();

    let _default_router: axum::Router =
        server::build_router(&config).expect("default router build");
    let _dependency_router: axum::Router =
        server::build_router_with_dependencies(&config, dependencies())
            .expect("dependency router build");
    let _builder_router: axum::Router = ServerBuilder::new(&config, dependencies())
        .expect("builder resources")
        .build_router()
        .expect("builder router build");

    let components = server::build_runtime_with_dependencies(&config, dependencies())
        .expect("runtime components build");
    let _state: Arc<AppState> = components.app_state();
    let _owned_state: Arc<AppState> = components.into_app_state();
}

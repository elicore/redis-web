---
title: Embedding
description: Mount redis-web routing into another Axum service.
---

`redis-web-runtime` exposes router-building APIs for embedding.

Use embedding when you already run an Axum service and want to expose
`redis-web` endpoints alongside your own routes. The runtime returns an
`axum::Router`, so you can `merge` or `nest` it under whatever path makes sense
for your app.

Typical flow:

- Load configuration the same way you would for the standalone binary.
- Build the router from that config.
- Combine it with your existing router.

```rust
use redis_web_core::config::Config;
use redis_web_runtime::server;

let cfg = Config::new("redis-web.json")?;
let router = server::build_router(&cfg)?;
```

For custom parser/executor wiring, construct `ServerDependencies` and pass it
to `build_router_with_dependencies`, `build_runtime_with_dependencies`, or the
`ServerBuilder`:

```rust
use std::sync::Arc;
use redis_web_core::interfaces::CommandExecutor;
use redis_web_core::request::WebdisRequestParser;
use redis_web_runtime::server::{self, ServerBuilder, ServerDependencies};

fn embed(
    cfg: &redis_web_core::config::Config,
    executor: Arc<dyn CommandExecutor>,
) -> Result<axum::Router, server::ServerBuildError> {
    let dependencies = ServerDependencies::new(
        Arc::new(WebdisRequestParser),
        Arc::clone(&executor),
    );
    let router = server::build_router_with_dependencies(cfg, dependencies)?;

    let dependencies = ServerDependencies::new(Arc::new(WebdisRequestParser), executor);
    let _state = ServerBuilder::new(cfg, dependencies)?
        .build_runtime()?
        .into_app_state();
    Ok(router)
}
```

Embedding API notes:

- Only `redis_web_runtime::server`, `redis_web_runtime::AppState`, and the
  feature-gated `redis_web_runtime::grpc` module are public; internal modules
  are private. `ServerDependencies`, `RuntimeComponents`, and `AppState` are
  non-exhaustive so fields can evolve without breaking embedders.
- The builder derives Redis pools, Pub/Sub, and optional compat sessions from
  config, so no internal Redis/pubsub types appear in the embedding signature.
- `redis-web-core` is transport-neutral and does not depend on `axum`.

Optional surfaces are feature-gated so the default REST embedding stays lean:

- Enable `compat` on `redis-web-runtime` (or `redis-web`) to compile the
  `/__compat/*` hiredis session routes.
- Enable `grpc` on `redis-web-runtime` (or `redis-web`) to compile the tonic
  gateway and the `redis-web-grpc` binary.
- Without `compat`, enabling `compat_hiredis` in config returns
  `ServerBuildError::CompatFeatureDisabled` instead of silently ignoring it.

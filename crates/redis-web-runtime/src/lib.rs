#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, unreachable_pub)
)]

//! redis-web runtime.
//!
//! Supported embedding surface:
//! - [`server`]: router/runtime builders and serving helpers (`build_router`,
//!   [`server::ServerBuilder`], `ServerDependencies`, `serve*`).
//! - [`grpc`] (feature `grpc`): gRPC gateway and serving helpers.
//!
//! Every other module is internal. New `pub` items inside internal modules are
//! rejected by `unreachable_pub` unless explicitly re-exported here.

#[cfg(feature = "compat")]
mod compat;
mod executor;
#[cfg(feature = "grpc")]
pub mod grpc;
mod handler;
mod pipeline;
mod pubsub;
mod redis;
pub mod server;
mod websocket;

pub use handler::AppState;

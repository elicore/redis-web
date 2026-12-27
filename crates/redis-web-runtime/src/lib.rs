#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

#[cfg(feature = "compat")]
pub mod compat;
pub mod executor;
#[cfg(feature = "grpc")]
pub mod grpc;
pub mod handler;
pub mod pipeline;
pub mod pubsub;
pub mod redis;
pub mod server;
pub mod websocket;

pub use redis_web_core::{acl, config, format, interfaces, request, resp};

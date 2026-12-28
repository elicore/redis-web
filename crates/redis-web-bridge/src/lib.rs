//! HTTP bridge exposing the zedis-bridge `/v1/*` contract over Redis.
//!
//! This crate is a separate binary (`redis-web-bridge`) so the default
//! `redis-web` surface and dependency tree stay unchanged.

pub mod accounts;
pub mod audit;
pub mod auth;
pub mod auth_routes;
pub mod backend;
pub mod error;
pub mod exec_routes;
pub mod health;
pub mod layout;
pub mod policy;
pub mod policy_routes;
pub mod routes;
pub mod rules;
pub mod secrets;
pub mod server_routes;
pub mod servers;
pub mod session_routes;
pub mod sessions;
pub mod state;
pub mod wire;

pub use error::ApiError;
pub use routes::router;
pub use state::{AppState, BridgeOptions};

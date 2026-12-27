#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

//! redis-web core modules.
//!
//! Shared protocol, parsing, formatting, config, and ACL primitives used by
//! runtime and compatibility layers.

pub mod acl;
pub mod config;
pub mod format;
pub mod interfaces;
pub mod request;
pub mod resp;

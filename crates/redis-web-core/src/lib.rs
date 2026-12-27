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

#[cfg(test)]
mod tests {
    /// Guards against reintroducing transport dependencies into the transport-neutral core.
    #[test]
    fn core_manifest_does_not_depend_on_axum() {
        let manifest = include_str!("../Cargo.toml");
        assert!(
            !manifest
                .lines()
                .any(|line| line.trim_start().starts_with("axum")),
            "redis-web-core must stay independent of axum/HTTP transport types"
        );
    }
}

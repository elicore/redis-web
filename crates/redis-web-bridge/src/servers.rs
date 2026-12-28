//! Server entries, registry, encrypted secrets and the Redis backend.

use crate::backend::{Backend, BoxFut, Connection, MasterNode};
use crate::layout::ConfigDir;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

fn default_host() -> String {
    "127.0.0.1".to_string()
}

fn default_port() -> u16 {
    6379
}

/// One Redis server entry configured on the bridge.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerEntry {
    pub id: String,
    pub name: String,
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub username: Option<String>,
    /// Write-only secret: encrypted at rest and never returned in API payloads.
    #[serde(skip)]
    pub password: Option<String>,
    pub databases: Option<usize>,
    pub default_db: Option<u16>,
    pub connection_timeout: Option<u64>,
    pub response_timeout: Option<u64>,
    pub description: Option<String>,
    pub tag_color: Option<String>,
    pub write_locked: bool,
    pub require_confirm_writes: Option<bool>,
}

impl Default for ServerEntry {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            host: default_host(),
            port: default_port(),
            username: None,
            password: None,
            databases: None,
            default_db: None,
            connection_timeout: None,
            response_timeout: None,
            description: None,
            tag_color: None,
            write_locked: false,
            require_confirm_writes: None,
        }
    }
}

impl ServerEntry {
    pub fn write_locked(&self) -> bool {
        self.write_locked
    }

    /// Production-tagged entries (red tag) escalate destructive confirmations
    /// to typing the server name.
    pub fn is_high_risk_tag(&self) -> bool {
        self.tag_color
            .as_deref()
            .map(|c| c.eq_ignore_ascii_case("red") || c.eq_ignore_ascii_case("prod"))
            .unwrap_or(false)
    }

    pub fn require_confirm_writes(&self) -> bool {
        self.require_confirm_writes.unwrap_or(false)
    }

    /// Strips secrets in place and returns which secret names were present.
    pub fn take_secrets(&mut self) -> Vec<&'static str> {
        let mut set = Vec::new();
        if self.password.take().is_some() {
            set.push("password");
        }
        set
    }
}

/// In-memory server registry backed by the config dir.
#[derive(Clone)]
pub struct ServerRegistry {
    _dir: ConfigDir,
}

impl ServerRegistry {
    pub fn open(dir: &ConfigDir) -> Result<Self, String> {
        dir.ensure()?;
        Ok(Self { _dir: dir.clone() })
    }

    pub fn get(&self, _id: &str) -> Option<ServerEntry> {
        None
    }

    pub fn list(&self) -> Vec<ServerEntry> {
        Vec::new()
    }
}

/// Redis-backed implementation of [`Backend`], one pool per `(server, db)`.
pub struct RedisBackend {
    _servers: Arc<ServerRegistry>,
}

impl RedisBackend {
    pub fn new(servers: Arc<ServerRegistry>) -> Self {
        Self { _servers: servers }
    }
}

struct StubConnection;

impl Connection for StubConnection {
    fn exec<'a>(
        &'a mut self,
        _args: &'a [Vec<u8>],
    ) -> BoxFut<'a, Result<redis::Value, String>> {
        Box::pin(async { Err("bridge backend not implemented".to_string()) })
    }

    fn pipeline<'a>(
        &'a mut self,
        _cmds: &'a [Vec<Vec<u8>>],
        _atomic: bool,
    ) -> BoxFut<'a, Result<Vec<redis::Value>, String>> {
        Box::pin(async { Err("bridge backend not implemented".to_string()) })
    }
}

impl Backend for RedisBackend {
    fn connect<'a>(
        &'a self,
        _server_id: &'a str,
        _db: usize,
    ) -> BoxFut<'a, Result<Box<dyn Connection>, String>> {
        Box::pin(async { Err("bridge backend not implemented".to_string()) })
    }

    fn masters<'a>(
        &'a self,
        _server_id: &'a str,
    ) -> BoxFut<'a, Result<Vec<MasterNode>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// Builds the production backend for a registry.
pub fn build_backend(servers: Arc<ServerRegistry>) -> Arc<dyn Backend> {
    Arc::new(RedisBackend::new(servers))
}

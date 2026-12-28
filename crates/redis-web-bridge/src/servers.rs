//! Server entries, registry, encrypted secrets and the Redis backend.

use crate::backend::{Backend, BoxFut, Connection, MasterNode};
use crate::error::ApiError;
use crate::layout::{atomic_write, read_optional, ConfigDir};
use crate::secrets::SecretStore;
use redis::aio::MultiplexedConnection;
use redis::{
    AsyncConnectionConfig, ConnectionAddr, IntoConnectionInfo, ProtocolVersion, RedisConnectionInfo,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn default_host() -> String {
    "127.0.0.1".to_string()
}

fn default_port() -> u16 {
    6379
}

fn is_false(value: &bool) -> bool {
    !*value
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
    /// When set, [`Backend::masters`] attempts `CLUSTER SLOTS` discovery.
    #[serde(default, skip_serializing_if = "is_false")]
    pub cluster: bool,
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
            cluster: false,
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

    /// Names of the secrets currently set on this entry (never the values).
    pub fn secrets_set(&self) -> Vec<String> {
        let mut set = Vec::new();
        if self.password.is_some() {
            set.push("password".to_string());
        }
        set
    }
}

/// Validates the user-editable fields of a server entry.
pub fn validate_server(entry: &ServerEntry) -> Result<(), ApiError> {
    if entry.name.trim().is_empty() {
        return Err(ApiError::BadRequest("name must not be empty".to_string()));
    }
    if entry.host.trim().is_empty() {
        return Err(ApiError::BadRequest("host must not be empty".to_string()));
    }
    if entry.port == 0 {
        return Err(ApiError::BadRequest(
            "port must be greater than 0".to_string(),
        ));
    }
    Ok(())
}

/// On-disk TOML representation. The password lives only as an encrypted blob.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct StoredServer {
    id: String,
    name: String,
    #[serde(default = "default_host")]
    host: String,
    #[serde(default = "default_port")]
    port: u16,
    username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    password_enc: Option<String>,
    databases: Option<usize>,
    default_db: Option<u16>,
    connection_timeout: Option<u64>,
    response_timeout: Option<u64>,
    description: Option<String>,
    tag_color: Option<String>,
    write_locked: bool,
    require_confirm_writes: Option<bool>,
    #[serde(default, skip_serializing_if = "is_false")]
    cluster: bool,
}

impl Default for StoredServer {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            host: default_host(),
            port: default_port(),
            username: None,
            password_enc: None,
            databases: None,
            default_db: None,
            connection_timeout: None,
            response_timeout: None,
            description: None,
            tag_color: None,
            write_locked: false,
            require_confirm_writes: None,
            cluster: false,
        }
    }
}

impl StoredServer {
    fn from_entry(entry: &ServerEntry, secrets: &SecretStore) -> Result<Self, String> {
        let password_enc = match &entry.password {
            Some(password) => Some(secrets.encrypt(password)?),
            None => None,
        };
        Ok(Self {
            id: entry.id.clone(),
            name: entry.name.clone(),
            host: entry.host.clone(),
            port: entry.port,
            username: entry.username.clone(),
            password_enc,
            databases: entry.databases,
            default_db: entry.default_db,
            connection_timeout: entry.connection_timeout,
            response_timeout: entry.response_timeout,
            description: entry.description.clone(),
            tag_color: entry.tag_color.clone(),
            write_locked: entry.write_locked,
            require_confirm_writes: entry.require_confirm_writes,
            cluster: entry.cluster,
        })
    }

    fn into_entry(self, secrets: &SecretStore) -> Result<ServerEntry, String> {
        let password = match self.password_enc.as_deref() {
            Some(encoded) => Some(
                secrets
                    .decrypt(encoded)
                    .map_err(|e| format!("server '{}': cannot decrypt password: {e}", self.id))?,
            ),
            None => None,
        };
        Ok(ServerEntry {
            id: self.id,
            name: self.name,
            host: self.host,
            port: self.port,
            username: self.username,
            password,
            databases: self.databases,
            default_db: self.default_db,
            connection_timeout: self.connection_timeout,
            response_timeout: self.response_timeout,
            description: self.description,
            tag_color: self.tag_color,
            write_locked: self.write_locked,
            require_confirm_writes: self.require_confirm_writes,
            cluster: self.cluster,
        })
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct ServerFile {
    servers: Vec<StoredServer>,
}

type PoolMap = Arc<Mutex<HashMap<(String, usize), MultiplexedConnection>>>;

/// In-memory server registry backed by the config dir.
#[derive(Clone)]
pub struct ServerRegistry {
    dir: ConfigDir,
    secrets: Arc<SecretStore>,
    entries: Arc<Mutex<Vec<ServerEntry>>>,
    pools: PoolMap,
}

impl ServerRegistry {
    pub fn open(dir: &ConfigDir) -> Result<Self, String> {
        dir.ensure()?;
        let secrets = Arc::new(SecretStore::open(dir)?);
        let entries = match read_optional(&dir.servers_path())? {
            Some(bytes) => {
                let text = String::from_utf8(bytes)
                    .map_err(|_| "redis-servers.toml is not valid UTF-8".to_string())?;
                let file: ServerFile = toml::from_str(&text)
                    .map_err(|e| format!("cannot parse {}: {e}", dir.servers_path().display()))?;
                let mut entries = Vec::with_capacity(file.servers.len());
                for stored in file.servers {
                    entries.push(stored.into_entry(&secrets)?);
                }
                entries
            }
            None => Vec::new(),
        };
        Ok(Self {
            dir: dir.clone(),
            secrets,
            entries: Arc::new(Mutex::new(entries)),
            pools: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn get(&self, id: &str) -> Option<ServerEntry> {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .find(|entry| entry.id == id)
            .cloned()
    }

    pub fn list(&self) -> Vec<ServerEntry> {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Adds a server entry. Empty ids are replaced by a fresh UUID v4.
    pub fn create(&self, mut entry: ServerEntry) -> Result<ServerEntry, ApiError> {
        if entry.id.trim().is_empty() {
            entry.id = uuid::Uuid::new_v4().to_string();
        }
        validate_server(&entry)?;
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        if guard.iter().any(|existing| existing.id == entry.id) {
            return Err(ApiError::Conflict(format!(
                "server id '{}' already exists",
                entry.id
            )));
        }
        if guard
            .iter()
            .any(|existing| existing.name.eq_ignore_ascii_case(&entry.name))
        {
            return Err(ApiError::Conflict(format!(
                "server name '{}' already exists",
                entry.name
            )));
        }
        let mut next = guard.clone();
        next.push(entry.clone());
        self.persist_entries(&next).map_err(ApiError::BadRequest)?;
        *guard = next;
        Ok(entry)
    }

    /// Replaces an existing entry by id, enforcing conflicts and validation.
    pub fn replace(&self, id: &str, mut entry: ServerEntry) -> Result<ServerEntry, ApiError> {
        entry.id = id.to_string();
        validate_server(&entry)?;
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let index = guard
            .iter()
            .position(|existing| existing.id == id)
            .ok_or_else(|| ApiError::NotFound(format!("server '{id}' not found")))?;
        if guard
            .iter()
            .enumerate()
            .any(|(i, existing)| i != index && existing.name.eq_ignore_ascii_case(&entry.name))
        {
            return Err(ApiError::Conflict(format!(
                "server name '{}' already exists",
                entry.name
            )));
        }
        let mut next = guard.clone();
        next[index] = entry.clone();
        self.persist_entries(&next).map_err(ApiError::BadRequest)?;
        *guard = next;
        drop(guard);
        self.close_pools(id);
        Ok(entry)
    }

    /// Removes a server entry and clears its cached connections.
    pub fn delete(&self, id: &str) -> Result<ServerEntry, ApiError> {
        let mut guard = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let index = guard
            .iter()
            .position(|existing| existing.id == id)
            .ok_or_else(|| ApiError::NotFound(format!("server '{id}' not found")))?;
        let mut next = guard.clone();
        let removed = next.remove(index);
        self.persist_entries(&next).map_err(ApiError::BadRequest)?;
        *guard = next;
        drop(guard);
        self.close_pools(id);
        Ok(removed)
    }

    /// Drops every cached shared connection for `server_id`.
    pub fn close_pools(&self, server_id: &str) -> usize {
        let mut pools = self.pools.lock().unwrap_or_else(|p| p.into_inner());
        let before = pools.len();
        pools.retain(|(id, _), _| id != server_id);
        before - pools.len()
    }

    fn persist_entries(&self, entries: &[ServerEntry]) -> Result<(), String> {
        let mut file = ServerFile::default();
        for entry in entries {
            file.servers
                .push(StoredServer::from_entry(entry, &self.secrets)?);
        }
        let text = toml::to_string_pretty(&file)
            .map_err(|e| format!("cannot serialize server registry: {e}"))?;
        atomic_write(&self.dir.servers_path(), text.as_bytes(), Some(0o600))
    }
}

fn connection_info(entry: &ServerEntry, db: usize) -> Result<redis::ConnectionInfo, String> {
    let mut info = ConnectionAddr::Tcp(entry.host.clone(), entry.port)
        .into_connection_info()
        .map_err(|e| format!("cannot build Redis connection info: {e}"))?;
    let mut settings = RedisConnectionInfo::default()
        .set_db(db as i64)
        .set_protocol(ProtocolVersion::RESP2);
    if let Some(username) = entry.username.as_deref() {
        if !username.is_empty() {
            settings = settings.set_username(username);
        }
    }
    if let Some(password) = entry.password.as_deref() {
        settings = settings.set_password(password);
    }
    info = info.set_redis_settings(settings);
    Ok(info)
}

fn async_connection_config(entry: &ServerEntry) -> AsyncConnectionConfig {
    let mut config = AsyncConnectionConfig::new();
    if let Some(seconds) = entry.connection_timeout {
        config = config.set_connection_timeout(Some(Duration::from_secs(seconds.max(1))));
    } else {
        // Keep connection attempts bounded even when the entry omits a timeout.
        config = config.set_connection_timeout(Some(Duration::from_secs(5)));
    }
    if let Some(seconds) = entry.response_timeout {
        config = config.set_response_timeout(Some(Duration::from_secs(seconds.max(1))));
    }
    config
}

async fn open_multiplexed(entry: &ServerEntry, db: usize) -> Result<MultiplexedConnection, String> {
    let info = connection_info(entry, db)?;
    let client =
        redis::Client::open(info).map_err(|e| format!("cannot build Redis client: {e}"))?;
    let config = async_connection_config(entry);
    client
        .get_multiplexed_async_connection_with_config(&config)
        .await
        .map_err(|e| format!("cannot connect to {}:{}: {e}", entry.host, entry.port))
}

/// Opens a fresh, caller-owned connection to `entry`'s `db`.
pub async fn connect_entry_direct(
    entry: &ServerEntry,
    db: usize,
) -> Result<Box<dyn Connection>, String> {
    let conn = open_multiplexed(entry, db).await?;
    Ok(Box::new(RedisConnection { conn }))
}

/// A [`Connection`] backed by a redis-rs multiplexed connection.
pub(crate) struct RedisConnection {
    conn: MultiplexedConnection,
}

fn cmd_from_args(args: &[Vec<u8>]) -> Result<redis::Cmd, String> {
    if args.is_empty() {
        return Err("empty command".to_string());
    }
    let mut cmd = redis::Cmd::new();
    for arg in args {
        cmd.arg(arg.clone());
    }
    Ok(cmd)
}

impl Connection for RedisConnection {
    fn exec<'a>(&'a mut self, args: &'a [Vec<u8>]) -> BoxFut<'a, Result<redis::Value, String>> {
        Box::pin(async move {
            let cmd = cmd_from_args(args)?;
            cmd.query_async::<redis::Value>(&mut self.conn)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn pipeline<'a>(
        &'a mut self,
        cmds: &'a [Vec<Vec<u8>>],
        atomic: bool,
    ) -> BoxFut<'a, Result<Vec<redis::Value>, String>> {
        Box::pin(async move {
            let mut pipe = redis::Pipeline::new();
            if atomic {
                pipe.atomic();
            }
            for command in cmds {
                if command.is_empty() {
                    continue;
                }
                let mut cmd = redis::Cmd::new();
                for arg in command {
                    cmd.arg(arg.clone());
                }
                pipe.add_command(cmd);
            }
            pipe.query_async::<Vec<redis::Value>>(&mut self.conn)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

/// Redis-backed implementation of [`Backend`], one pool per `(server, db)`.
pub struct RedisBackend {
    servers: Arc<ServerRegistry>,
}

impl RedisBackend {
    pub fn new(servers: Arc<ServerRegistry>) -> Self {
        Self { servers }
    }

    /// Drops cached shared connections for one server.
    pub fn close_pools(&self, server_id: &str) -> usize {
        self.servers.close_pools(server_id)
    }
}

impl Backend for RedisBackend {
    fn connect<'a>(
        &'a self,
        server_id: &'a str,
        db: usize,
    ) -> BoxFut<'a, Result<Box<dyn Connection>, String>> {
        Box::pin(async move {
            let entry = self
                .servers
                .get(server_id)
                .ok_or_else(|| format!("unknown server '{server_id}'"))?;
            connect_entry_direct(&entry, db).await
        })
    }

    fn connect_shared<'a>(
        &'a self,
        server_id: &'a str,
        db: usize,
    ) -> BoxFut<'a, Result<Box<dyn Connection>, String>> {
        Box::pin(async move {
            let entry = self
                .servers
                .get(server_id)
                .ok_or_else(|| format!("unknown server '{server_id}'"))?;
            let key = (server_id.to_string(), db);
            {
                let pools = self.servers.pools.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(conn) = pools.get(&key) {
                    return Ok(
                        Box::new(RedisConnection { conn: conn.clone() }) as Box<dyn Connection>
                    );
                }
            }
            let conn = open_multiplexed(&entry, db).await?;
            let mut pools = self.servers.pools.lock().unwrap_or_else(|p| p.into_inner());
            let conn = pools.entry(key).or_insert(conn).clone();
            Ok(Box::new(RedisConnection { conn }) as Box<dyn Connection>)
        })
    }

    fn connect_node<'a>(
        &'a self,
        server_id: &'a str,
        db: usize,
        node: &'a MasterNode,
    ) -> BoxFut<'a, Result<Box<dyn Connection>, String>> {
        Box::pin(async move {
            let mut entry = self
                .servers
                .get(server_id)
                .ok_or_else(|| format!("unknown server '{server_id}'"))?;
            entry.host = node.host.clone();
            entry.port = node.port;
            connect_entry_direct(&entry, db).await
        })
    }

    fn masters<'a>(&'a self, server_id: &'a str) -> BoxFut<'a, Result<Vec<MasterNode>, String>> {
        Box::pin(async move {
            let entry = self
                .servers
                .get(server_id)
                .ok_or_else(|| format!("unknown server '{server_id}'"))?;
            if entry.cluster {
                if let Ok(nodes) = self.discover_cluster(&entry).await {
                    if !nodes.is_empty() {
                        return Ok(nodes);
                    }
                }
            }
            Ok(vec![MasterNode {
                label: format!("{}:{}", entry.host, entry.port),
                host: entry.host,
                port: entry.port,
            }])
        })
    }
}

impl RedisBackend {
    async fn discover_cluster(&self, entry: &ServerEntry) -> Result<Vec<MasterNode>, String> {
        let conn = open_multiplexed(entry, entry.default_db.unwrap_or(0) as usize).await?;
        let mut conn = conn;
        let reply: redis::Value = redis::cmd("CLUSTER")
            .arg("SLOTS")
            .query_async(&mut conn)
            .await
            .map_err(|e| e.to_string())?;
        Ok(parse_cluster_slots(&reply))
    }
}

fn parse_cluster_slots(value: &redis::Value) -> Vec<MasterNode> {
    let redis::Value::Array(slots) = value else {
        return Vec::new();
    };
    let mut nodes = Vec::new();
    for slot in slots {
        let redis::Value::Array(parts) = slot else {
            continue;
        };
        let Some(redis::Value::Array(master)) = parts.get(2) else {
            continue;
        };
        let host = master.first().and_then(value_as_string);
        let port = master.get(1).and_then(value_as_u16);
        if let (Some(host), Some(port)) = (host, port) {
            let label = format!("{host}:{port}");
            if !nodes.iter().any(|n: &MasterNode| n.label == label) {
                nodes.push(MasterNode { label, host, port });
            }
        }
    }
    nodes
}

fn value_as_string(value: &redis::Value) -> Option<String> {
    match value {
        redis::Value::BulkString(bytes) => String::from_utf8(bytes.clone()).ok(),
        redis::Value::SimpleString(text) => Some(text.clone()),
        _ => None,
    }
}

fn value_as_u16(value: &redis::Value) -> Option<u16> {
    match value {
        redis::Value::Int(port) => u16::try_from(*port).ok(),
        _ => None,
    }
}

/// Builds the production backend for a registry.
pub fn build_backend(servers: Arc<ServerRegistry>) -> Arc<dyn Backend> {
    Arc::new(RedisBackend::new(servers))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, name: &str) -> ServerEntry {
        ServerEntry {
            id: id.to_string(),
            name: name.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn validates_required_fields() {
        let mut server = entry("1", "prod");
        assert!(validate_server(&server).is_ok());
        server.name = "  ".to_string();
        assert!(matches!(
            validate_server(&server),
            Err(ApiError::BadRequest(_))
        ));
        server.name = "prod".to_string();
        server.host.clear();
        assert!(matches!(
            validate_server(&server),
            Err(ApiError::BadRequest(_))
        ));
        server.host = "127.0.0.1".to_string();
        server.port = 0;
        assert!(matches!(
            validate_server(&server),
            Err(ApiError::BadRequest(_))
        ));
    }

    #[test]
    fn registry_generates_id_and_encrypts_password() {
        let dir = tempfile::tempdir().unwrap();
        let layout = ConfigDir::at(dir.path());
        let registry = ServerRegistry::open(&layout).unwrap();
        let mut draft = entry("", "prod");
        draft.password = Some("top-secret".to_string());
        let created = registry.create(draft).unwrap();
        assert!(!created.id.is_empty());
        assert_eq!(created.password.as_deref(), Some("top-secret"));

        let disk = std::fs::read_to_string(layout.servers_path()).unwrap();
        assert!(!disk.contains("top-secret"));
        assert!(disk.contains("password_enc"));

        let reopened = ServerRegistry::open(&layout).unwrap();
        let loaded = reopened.get(&created.id).unwrap();
        assert_eq!(loaded.password.as_deref(), Some("top-secret"));
        assert_eq!(loaded.secrets_set(), vec!["password".to_string()]);
    }

    #[test]
    fn parse_cluster_slots_extracts_unique_masters() {
        let value = redis::Value::Array(vec![redis::Value::Array(vec![
            redis::Value::Int(0),
            redis::Value::Int(5460),
            redis::Value::Array(vec![
                redis::Value::BulkString(b"10.0.0.1".to_vec()),
                redis::Value::Int(6379),
                redis::Value::BulkString(b"node-id".to_vec()),
            ]),
        ])]);
        let nodes = parse_cluster_slots(&value);
        assert_eq!(
            nodes,
            vec![MasterNode {
                label: "10.0.0.1:6379".to_string(),
                host: "10.0.0.1".to_string(),
                port: 6379,
            }]
        );
    }
}

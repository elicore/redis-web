//! Server registry CRUD, diagnostics and kill-script routes.

use crate::auth::AuthAccount;
use crate::backend::Connection;
use crate::error::ApiError;
use crate::rules;
use crate::servers::{connect_entry_direct, validate_server, ServerEntry};
use crate::state::AppState;
use crate::wire::{double_option, BridgeRole};
use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::Arc;

fn is_false(value: &bool) -> bool {
    !*value
}

/// Server entry as returned by the API: secrets are never included.
#[derive(Debug, Clone, Serialize)]
pub struct ServerEntryWire {
    #[serde(flatten)]
    pub entry: ServerEntry,
    pub secrets_set: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub account_read_only: bool,
}

impl ServerEntryWire {
    pub fn from_entry(entry: ServerEntry, who: &AuthAccount) -> Self {
        let secrets_set = entry.secrets_set();
        let account_read_only = rules::is_read_only_on(who, &entry);
        Self {
            entry,
            secrets_set,
            account_read_only,
        }
    }
}

/// Request body for creating or updating a server entry.
///
/// Scalar fields are optional on update (omitted keeps the stored value).
/// Nullable fields use the double-option pattern: omitted keeps the stored
/// value, explicit `null` clears it, and a value replaces it.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ServerRequest {
    pub id: Option<String>,
    pub name: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    #[serde(default, deserialize_with = "double_option")]
    pub username: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub password: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub databases: Option<Option<usize>>,
    #[serde(default, deserialize_with = "double_option")]
    pub default_db: Option<Option<u16>>,
    #[serde(default, deserialize_with = "double_option")]
    pub connection_timeout: Option<Option<u64>>,
    #[serde(default, deserialize_with = "double_option")]
    pub response_timeout: Option<Option<u64>>,
    #[serde(default, deserialize_with = "double_option")]
    pub description: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub tag_color: Option<Option<String>>,
    pub write_locked: Option<bool>,
    #[serde(default, deserialize_with = "double_option")]
    pub require_confirm_writes: Option<Option<bool>>,
    pub cluster: Option<bool>,
}

fn entry_from_request(req: &ServerRequest) -> ServerEntry {
    let mut entry = ServerEntry::default();
    if let Some(id) = &req.id {
        entry.id = id.trim().to_string();
    }
    if let Some(name) = &req.name {
        entry.name = name.clone();
    }
    if let Some(host) = &req.host {
        entry.host = host.clone();
    }
    if let Some(port) = req.port {
        entry.port = port;
    }
    entry.username = req.username.clone().unwrap_or(None);
    entry.password = match &req.password {
        Some(Some(password)) => Some(password.clone()),
        _ => None,
    };
    entry.databases = req.databases.unwrap_or(None);
    entry.default_db = req.default_db.unwrap_or(None);
    entry.connection_timeout = req.connection_timeout.unwrap_or(None);
    entry.response_timeout = req.response_timeout.unwrap_or(None);
    entry.description = req.description.clone().unwrap_or(None);
    entry.tag_color = req.tag_color.clone().unwrap_or(None);
    entry.write_locked = req.write_locked.unwrap_or(false);
    entry.require_confirm_writes = req.require_confirm_writes.unwrap_or(None);
    entry.cluster = req.cluster.unwrap_or(false);
    entry
}

fn new_entry_from_request(req: &ServerRequest) -> Result<ServerEntry, ApiError> {
    let entry = entry_from_request(req);
    validate_server(&entry)?;
    Ok(entry)
}

/// Applies an update request to an existing entry.
///
/// Omitting `password` keeps the stored secret, except when host or port
/// changes: then the caller must either send a new password or explicitly
/// clear it.
pub fn apply_update(existing: &ServerEntry, req: &ServerRequest) -> Result<ServerEntry, ApiError> {
    let mut updated = existing.clone();
    if let Some(name) = &req.name {
        updated.name = name.clone();
    }
    if let Some(host) = &req.host {
        updated.host = host.clone();
    }
    if let Some(port) = req.port {
        updated.port = port;
    }
    if let Some(username) = &req.username {
        updated.username = username.clone();
    }
    if let Some(databases) = &req.databases {
        updated.databases = *databases;
    }
    if let Some(default_db) = &req.default_db {
        updated.default_db = *default_db;
    }
    if let Some(connection_timeout) = &req.connection_timeout {
        updated.connection_timeout = *connection_timeout;
    }
    if let Some(response_timeout) = &req.response_timeout {
        updated.response_timeout = *response_timeout;
    }
    if let Some(description) = &req.description {
        updated.description = description.clone();
    }
    if let Some(tag_color) = &req.tag_color {
        updated.tag_color = tag_color.clone();
    }
    if let Some(write_locked) = req.write_locked {
        updated.write_locked = write_locked;
    }
    if let Some(require_confirm_writes) = &req.require_confirm_writes {
        updated.require_confirm_writes = *require_confirm_writes;
    }
    if let Some(cluster) = req.cluster {
        updated.cluster = cluster;
    }

    let endpoint_changed = updated.host != existing.host || updated.port != existing.port;
    if endpoint_changed && existing.password.is_some() && req.password.is_none() {
        return Err(ApiError::BadRequest(
            "password must be provided when changing host or port".to_string(),
        ));
    }
    if let Some(password) = &req.password {
        updated.password = password.clone();
    }

    validate_server(&updated)?;
    Ok(updated)
}

fn require_admin(who: &AuthAccount) -> Result<(), ApiError> {
    if who.role != BridgeRole::Admin {
        return Err(ApiError::Forbidden(
            "administrator account required".to_string(),
        ));
    }
    Ok(())
}

fn visible_server(state: &AppState, who: &AuthAccount, id: &str) -> Result<ServerEntry, ApiError> {
    let entry = state
        .servers
        .get(id)
        .filter(|entry| rules::visible(who, entry))
        .ok_or_else(|| ApiError::UnknownServer(format!("server '{id}' not found")))?;
    Ok(entry)
}

/// Visible servers for `who`, with secrets projected away.
pub fn list_servers_inner(state: &AppState, who: &AuthAccount) -> Vec<ServerEntryWire> {
    state
        .servers
        .list()
        .into_iter()
        .filter(|entry| rules::visible(who, entry))
        .map(|entry| ServerEntryWire::from_entry(entry, who))
        .collect()
}

pub fn add_server_inner(
    state: &AppState,
    who: &AuthAccount,
    req: &ServerRequest,
) -> Result<ServerEntryWire, ApiError> {
    require_admin(who)?;
    let entry = new_entry_from_request(req)?;
    let created = state.servers.create(entry)?;
    Ok(ServerEntryWire::from_entry(created, who))
}

pub fn update_server_inner(
    state: &AppState,
    who: &AuthAccount,
    id: &str,
    req: &ServerRequest,
) -> Result<ServerEntryWire, ApiError> {
    require_admin(who)?;
    let existing = state
        .servers
        .get(id)
        .ok_or_else(|| ApiError::NotFound(format!("server '{id}' not found")))?;
    let updated = apply_update(&existing, req)?;
    let saved = state.servers.replace(id, updated)?;
    Ok(ServerEntryWire::from_entry(saved, who))
}

pub async fn delete_server_inner(
    state: &AppState,
    who: &AuthAccount,
    id: &str,
) -> Result<(), ApiError> {
    require_admin(who)?;
    state.servers.delete(id)?;
    state.sessions.close_server(id).await;
    Ok(())
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DiagnoseDraftRequest {
    pub server: Option<ServerRequest>,
    pub keep_secrets: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiagnoseStage {
    pub stage: String,
    pub status: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiagnoseResponse {
    pub stages: Vec<DiagnoseStage>,
}

fn ok_stage(stage: &str, detail: Option<String>) -> DiagnoseStage {
    DiagnoseStage {
        stage: stage.to_string(),
        status: "ok".to_string(),
        detail,
    }
}

fn error_stage(stage: &str, detail: String) -> DiagnoseStage {
    DiagnoseStage {
        stage: stage.to_string(),
        status: "error".to_string(),
        detail: Some(detail),
    }
}

fn scrub_detail(detail: String, entry: &ServerEntry) -> String {
    let mut out = detail;
    if let Some(password) = entry.password.as_deref() {
        if !password.is_empty() {
            out = out.replace(password, "***");
        }
    }
    out
}

fn value_text(value: &redis::Value) -> Option<String> {
    match value {
        redis::Value::BulkString(bytes) => String::from_utf8(bytes.clone()).ok(),
        redis::Value::SimpleString(text) => Some(text.clone()),
        _ => None,
    }
}

fn parse_info_field(text: &str, field: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == field).then(|| value.trim().to_string())
    })
}

fn parse_databases(value: &redis::Value) -> Option<String> {
    match value {
        redis::Value::Array(items) => {
            for item in items.iter().rev() {
                if let Some(text) = value_text(item) {
                    if !text.is_empty() && text.chars().all(|c| c.is_ascii_digit()) {
                        return Some(text);
                    }
                }
            }
            items.last().and_then(value_text)
        }
        redis::Value::Map(entries) => entries.iter().find_map(|(key, value)| {
            (value_text(key).as_deref() == Some("databases"))
                .then(|| value_text(value))
                .flatten()
        }),
        other => value_text(other),
    }
}

async fn run_diag_command(
    conn: &mut dyn Connection,
    args: &[&[u8]],
) -> Result<redis::Value, String> {
    let owned: Vec<Vec<u8>> = args.iter().map(|arg| arg.to_vec()).collect();
    conn.exec(&owned).await
}

async fn diagnose_entry(entry: &ServerEntry) -> DiagnoseResponse {
    let db = entry.default_db.unwrap_or(0) as usize;
    let mut stages = Vec::new();
    let mut conn = match connect_entry_direct(entry, db).await {
        Ok(conn) => conn,
        Err(error) => {
            stages.push(error_stage("connect", scrub_detail(error, entry)));
            return DiagnoseResponse { stages };
        }
    };
    stages.push(ok_stage("connect", None));

    match run_diag_command(conn.as_mut(), &[b"PING"]).await {
        Ok(reply) => {
            let pong = value_text(&reply)
                .map(|text| text.eq_ignore_ascii_case("PONG"))
                .unwrap_or(false);
            if pong {
                stages.push(ok_stage("auth", None));
            } else {
                stages.push(error_stage(
                    "auth",
                    "unexpected response to PING".to_string(),
                ));
                return DiagnoseResponse { stages };
            }
        }
        Err(error) => {
            stages.push(error_stage("auth", scrub_detail(error, entry)));
            return DiagnoseResponse { stages };
        }
    }

    match run_diag_command(conn.as_mut(), &[b"INFO", b"server"]).await {
        Ok(reply) => {
            let text = value_text(&reply).unwrap_or_default();
            match parse_info_field(&text, "redis_version") {
                Some(version) => stages.push(ok_stage("version", Some(version))),
                None => stages.push(error_stage(
                    "version",
                    "INFO server did not include redis_version".to_string(),
                )),
            }
        }
        Err(error) => stages.push(error_stage("version", scrub_detail(error, entry))),
    }

    match run_diag_command(conn.as_mut(), &[b"CONFIG", b"GET", b"databases"]).await {
        Ok(reply) => match parse_databases(&reply) {
            Some(count) => stages.push(ok_stage("databases", Some(count))),
            None => stages.push(error_stage(
                "databases",
                "CONFIG GET databases returned no value".to_string(),
            )),
        },
        Err(error) => stages.push(error_stage("databases", scrub_detail(error, entry))),
    }

    DiagnoseResponse { stages }
}

pub async fn diagnose_draft_inner(
    state: &AppState,
    req: &DiagnoseDraftRequest,
) -> Result<DiagnoseResponse, ApiError> {
    let server = req
        .server
        .as_ref()
        .ok_or_else(|| ApiError::BadRequest("server is required".to_string()))?;
    let mut entry = entry_from_request(server);
    if entry.host.trim().is_empty() {
        return Err(ApiError::BadRequest("host must not be empty".to_string()));
    }
    if entry.port == 0 {
        return Err(ApiError::BadRequest(
            "port must be greater than 0".to_string(),
        ));
    }
    if server.password.is_none()
        && req
            .keep_secrets
            .iter()
            .any(|name| name.eq_ignore_ascii_case("password"))
    {
        if let Some(id) = server
            .id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            if let Some(existing) = state.servers.get(id) {
                entry.password = existing.password;
            }
        }
    }
    Ok(diagnose_entry(&entry).await)
}

pub async fn diagnose_server_inner(
    state: &AppState,
    who: &AuthAccount,
    id: &str,
) -> Result<DiagnoseResponse, ApiError> {
    let entry = visible_server(state, who, id)?;
    Ok(diagnose_entry(&entry).await)
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct KillScriptRequest {
    pub target: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct KillScriptReply {
    pub target: String,
    pub ok: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct KillScriptResponse {
    pub replies: Vec<KillScriptReply>,
}

pub async fn kill_script_inner(
    state: &AppState,
    who: &AuthAccount,
    id: &str,
    req: &KillScriptRequest,
) -> Result<KillScriptResponse, ApiError> {
    if who.role == BridgeRole::ReadOnly {
        return Err(ApiError::Forbidden(
            "read-only account cannot kill scripts".to_string(),
        ));
    }
    let entry = visible_server(state, who, id)?;
    if rules::is_read_only_on(who, &entry) {
        return Err(ApiError::Forbidden(
            "read-only account cannot kill scripts".to_string(),
        ));
    }
    let target = match req.target.as_deref() {
        Some(raw) => raw.trim().to_ascii_lowercase(),
        None => "script".to_string(),
    };
    let verb = match target.as_str() {
        "script" => "SCRIPT",
        "function" => "FUNCTION",
        _ => {
            return Err(ApiError::BadRequest(
                "target must be 'script' or 'function'".to_string(),
            ))
        }
    };
    let db = entry.default_db.unwrap_or(0) as usize;
    let reply = match state.backend.connect_shared(id, db).await {
        Ok(mut conn) => {
            let args = vec![verb.as_bytes().to_vec(), b"KILL".to_vec()];
            match conn.exec(&args).await {
                Ok(_) => KillScriptReply {
                    target,
                    ok: true,
                    error: None,
                },
                Err(error) => KillScriptReply {
                    target,
                    ok: false,
                    error: Some(error),
                },
            }
        }
        Err(error) => KillScriptReply {
            target,
            ok: false,
            error: Some(error),
        },
    };
    Ok(KillScriptResponse {
        replies: vec![reply],
    })
}

fn parse_json<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    body.map(|Json(value)| value).map_err(|rejection| {
        ApiError::BadRequest(format!("invalid request body: {}", rejection.body_text()))
    })
}

pub async fn list_servers(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Vec<ServerEntryWire>>, ApiError> {
    let who = state.auth.authorize(&headers, Some(peer.ip())).await?;
    Ok(Json(list_servers_inner(&state, &who)))
}

pub async fn add_server(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Json<ServerRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ServerEntryWire>), ApiError> {
    let who = state
        .auth
        .authorize_admin(&headers, Some(peer.ip()))
        .await?;
    let req = parse_json(body)?;
    let created = add_server_inner(&state, &who, &req)?;
    Ok((StatusCode::CREATED, Json(created)))
}

pub async fn update_server(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<ServerRequest>, JsonRejection>,
) -> Result<Json<ServerEntryWire>, ApiError> {
    let who = state
        .auth
        .authorize_admin(&headers, Some(peer.ip()))
        .await?;
    let req = parse_json(body)?;
    let updated = update_server_inner(&state, &who, &id, &req)?;
    Ok(Json(updated))
}

pub async fn delete_server(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let who = state
        .auth
        .authorize_admin(&headers, Some(peer.ip()))
        .await?;
    delete_server_inner(&state, &who, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn diagnose_draft_server(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Result<Json<DiagnoseDraftRequest>, JsonRejection>,
) -> Result<Json<DiagnoseResponse>, ApiError> {
    let _who = state.auth.authorize(&headers, Some(peer.ip())).await?;
    let req = parse_json(body)?;
    Ok(Json(diagnose_draft_inner(&state, &req).await?))
}

pub async fn diagnose_server(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<DiagnoseResponse>, ApiError> {
    let who = state.auth.authorize(&headers, Some(peer.ip())).await?;
    Ok(Json(diagnose_server_inner(&state, &who, &id).await?))
}

pub async fn kill_script(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<KillScriptRequest>, JsonRejection>,
) -> Result<Json<KillScriptResponse>, ApiError> {
    let who = state.auth.authorize(&headers, Some(peer.ip())).await?;
    let req = parse_json(body)?;
    Ok(Json(kill_script_inner(&state, &who, &id, &req).await?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthAccount;
    use crate::wire::BridgeRole;

    fn account(role: BridgeRole, servers: Option<Vec<&str>>) -> AuthAccount {
        AuthAccount {
            name: "alice".to_string(),
            role,
            servers: servers.map(|v| v.iter().map(|s| s.to_string()).collect()),
            proxy: false,
            token: None,
        }
    }

    fn request_from_json(text: &str) -> ServerRequest {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn update_without_endpoint_change_keeps_password() {
        let existing = ServerEntry {
            id: "s1".to_string(),
            name: "prod".to_string(),
            host: "127.0.0.1".to_string(),
            port: 6379,
            password: Some("secret".to_string()),
            ..Default::default()
        };
        let req = request_from_json(r#"{"name":"prod-2"}"#);
        let updated = apply_update(&existing, &req).unwrap();
        assert_eq!(updated.name, "prod-2");
        assert_eq!(updated.password.as_deref(), Some("secret"));
    }

    #[test]
    fn update_host_without_password_is_rejected() {
        let existing = ServerEntry {
            id: "s1".to_string(),
            name: "prod".to_string(),
            host: "127.0.0.1".to_string(),
            port: 6379,
            password: Some("secret".to_string()),
            ..Default::default()
        };
        let req = request_from_json(r#"{"host":"10.0.0.2"}"#);
        let error = apply_update(&existing, &req).unwrap_err();
        assert!(matches!(error, ApiError::BadRequest(ref m) if m.contains("password")));
    }

    #[test]
    fn update_host_with_new_password_or_null_succeeds() {
        let existing = ServerEntry {
            id: "s1".to_string(),
            name: "prod".to_string(),
            host: "127.0.0.1".to_string(),
            port: 6379,
            password: Some("secret".to_string()),
            ..Default::default()
        };
        let with_password = request_from_json(r#"{"host":"10.0.0.2","password":"new"}"#);
        let updated = apply_update(&existing, &with_password).unwrap();
        assert_eq!(updated.host, "10.0.0.2");
        assert_eq!(updated.password.as_deref(), Some("new"));

        let cleared = request_from_json(r#"{"host":"10.0.0.2","password":null}"#);
        let updated = apply_update(&existing, &cleared).unwrap();
        assert_eq!(updated.password, None);
    }

    #[test]
    fn draft_diagnose_reuses_password_and_sanitizes_errors() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::for_tests(dir.path()).unwrap();
        let mut stored = ServerEntry {
            id: "s1".to_string(),
            name: "stored".to_string(),
            host: "127.0.0.1".to_string(),
            port: 1,
            password: Some("super-secret".to_string()),
            connection_timeout: Some(1),
            ..Default::default()
        };
        stored.id = "s1".to_string();
        state.servers.create(stored).unwrap();
        let req = DiagnoseDraftRequest {
            server: Some(request_from_json(
                r#"{"id":"s1","name":"draft","host":"127.0.0.1","port":1,"connection_timeout":1}"#,
            )),
            keep_secrets: vec!["password".to_string()],
        };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let report = runtime
            .block_on(diagnose_draft_inner(&state, &req))
            .unwrap();
        assert_eq!(report.stages[0].stage, "connect");
        assert_eq!(report.stages[0].status, "error");
        assert!(!report
            .stages
            .iter()
            .filter_map(|stage| stage.detail.as_deref())
            .any(|detail| detail.contains("super-secret")));
    }

    #[test]
    fn wire_projection_hides_password_and_marks_read_only() {
        let entry = ServerEntry {
            id: "s1".to_string(),
            name: "prod".to_string(),
            password: Some("secret".to_string()),
            ..Default::default()
        };
        let read_only = account(BridgeRole::Full, Some(vec!["prod:ro"]));
        let wire = ServerEntryWire::from_entry(entry, &read_only);
        let json = serde_json::to_value(&wire).unwrap();
        assert!(json.get("password").is_none());
        assert_eq!(json["secrets_set"], serde_json::json!(["password"]));
        assert_eq!(json["account_read_only"], serde_json::json!(true));

        let writer = account(BridgeRole::Full, None);
        let wire = ServerEntryWire::from_entry(
            ServerEntry {
                id: "s2".to_string(),
                name: "dev".to_string(),
                ..Default::default()
            },
            &writer,
        );
        let json = serde_json::to_value(&wire).unwrap();
        assert!(json.get("account_read_only").is_none());
        assert_eq!(json["secrets_set"], serde_json::json!([]));
    }

    #[test]
    fn handler_helpers_enforce_visibility_and_admin() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::for_tests(dir.path()).unwrap();
        let admin = account(BridgeRole::Admin, None);
        let read_only = account(BridgeRole::ReadOnly, Some(vec!["prod-*"]));
        let full_limited = account(BridgeRole::Full, Some(vec!["prod-*"]));

        let created = add_server_inner(
            &state,
            &admin,
            &request_from_json(r#"{"name":"prod-1","password":"pw"}"#),
        )
        .unwrap();
        add_server_inner(&state, &admin, &request_from_json(r#"{"name":"dev-1"}"#)).unwrap();

        assert_eq!(list_servers_inner(&state, &admin).len(), 2);
        let visible = list_servers_inner(&state, &read_only);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].entry.name, "prod-1");
        assert!(visible[0].account_read_only);

        let forbidden = add_server_inner(
            &state,
            &full_limited,
            &request_from_json(r#"{"name":"prod-2"}"#),
        )
        .unwrap_err();
        assert!(matches!(forbidden, ApiError::Forbidden(_)));

        let updated = update_server_inner(
            &state,
            &admin,
            &created.entry.id,
            &request_from_json(r#"{"description":"updated"}"#),
        )
        .unwrap();
        assert_eq!(updated.entry.description.as_deref(), Some("updated"));
        assert_eq!(updated.entry.password.as_deref(), Some("pw"));
    }

    #[test]
    fn kill_script_denies_read_only_before_connecting() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::for_tests(dir.path()).unwrap();
        let admin = account(BridgeRole::Admin, None);
        let created = add_server_inner(
            &state,
            &admin,
            &request_from_json(r#"{"name":"prod","port":1,"connection_timeout":1}"#),
        )
        .unwrap();
        let read_only = account(BridgeRole::ReadOnly, None);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let error = runtime
            .block_on(kill_script_inner(
                &state,
                &read_only,
                &created.entry.id,
                &KillScriptRequest { target: None },
            ))
            .unwrap_err();
        assert!(matches!(error, ApiError::Forbidden(_)));

        let bad_target = runtime
            .block_on(kill_script_inner(
                &state,
                &admin,
                &created.entry.id,
                &KillScriptRequest {
                    target: Some("nope".to_string()),
                },
            ))
            .unwrap_err();
        assert!(matches!(bad_target, ApiError::BadRequest(_)));
    }
}

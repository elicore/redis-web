//! Integration coverage for the server registry, backend and server handlers
//! (#74, #75, #90, #91).

use redis_web_bridge::auth::AuthAccount;
use redis_web_bridge::backend::Backend;
use redis_web_bridge::layout::ConfigDir;
use redis_web_bridge::server_routes::{
    add_server_inner, apply_update, delete_server_inner, diagnose_draft_inner,
    diagnose_server_inner, kill_script_inner, list_servers_inner, update_server_inner,
    DiagnoseDraftRequest, KillScriptRequest, ServerEntryWire, ServerRequest,
};
use redis_web_bridge::servers::{
    build_backend, connect_entry_direct, RedisBackend, ServerEntry, ServerRegistry,
};
use redis_web_bridge::state::AppState;
use redis_web_bridge::wire::BridgeRole;
use redis_web_bridge::ApiError;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

fn account(role: BridgeRole, servers: Option<Vec<&str>>) -> AuthAccount {
    AuthAccount {
        name: "alice".to_string(),
        role,
        servers: servers.map(|v| v.iter().map(|s| s.to_string()).collect()),
        proxy: false,
        token: None,
    }
}

fn request(json: &str) -> ServerRequest {
    serde_json::from_str(json).unwrap()
}

fn entry(id: &str, name: &str) -> ServerEntry {
    ServerEntry {
        id: id.to_string(),
        name: name.to_string(),
        ..Default::default()
    }
}

fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn registry_crud_persists_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let layout = ConfigDir::at(dir.path());
    let registry = ServerRegistry::open(&layout).unwrap();

    let created = registry
        .create(ServerEntry {
            id: String::new(),
            name: "prod".to_string(),
            host: "10.0.0.5".to_string(),
            port: 6380,
            username: Some("app".to_string()),
            password: Some("secret-value".to_string()),
            databases: Some(16),
            default_db: Some(2),
            connection_timeout: Some(3),
            response_timeout: Some(4),
            description: Some("primary".to_string()),
            tag_color: Some("red".to_string()),
            write_locked: true,
            require_confirm_writes: Some(true),
            cluster: true,
        })
        .unwrap();
    assert!(!created.id.is_empty());

    let reopened = ServerRegistry::open(&layout).unwrap();
    let loaded = reopened.get(&created.id).unwrap();
    assert_eq!(loaded.name, "prod");
    assert_eq!(loaded.host, "10.0.0.5");
    assert_eq!(loaded.port, 6380);
    assert_eq!(loaded.username.as_deref(), Some("app"));
    assert_eq!(loaded.password.as_deref(), Some("secret-value"));
    assert_eq!(loaded.databases, Some(16));
    assert_eq!(loaded.default_db, Some(2));
    assert_eq!(loaded.connection_timeout, Some(3));
    assert_eq!(loaded.response_timeout, Some(4));
    assert_eq!(loaded.description.as_deref(), Some("primary"));
    assert_eq!(loaded.tag_color.as_deref(), Some("red"));
    assert!(loaded.write_locked());
    assert!(loaded.require_confirm_writes());
    assert!(loaded.is_high_risk_tag());
    assert!(loaded.cluster);
    assert_eq!(reopened.list().len(), 1);

    let mut updated = loaded.clone();
    updated.name = "prod-renamed".to_string();
    updated.description = Some("changed".to_string());
    reopened.replace(&created.id, updated).unwrap();

    let reopened_again = ServerRegistry::open(&layout).unwrap();
    let loaded = reopened_again.get(&created.id).unwrap();
    assert_eq!(loaded.name, "prod-renamed");
    assert_eq!(loaded.description.as_deref(), Some("changed"));
    assert_eq!(loaded.password.as_deref(), Some("secret-value"));

    reopened_again.delete(&created.id).unwrap();
    let reopened_after_delete = ServerRegistry::open(&layout).unwrap();
    assert!(reopened_after_delete.get(&created.id).is_none());
    assert!(reopened_after_delete.list().is_empty());
}

#[test]
fn secrets_are_encrypted_at_rest_and_never_in_dto() {
    let dir = tempfile::tempdir().unwrap();
    let layout = ConfigDir::at(dir.path());
    let registry = ServerRegistry::open(&layout).unwrap();
    let created = registry
        .create(ServerEntry {
            id: "s1".to_string(),
            name: "prod".to_string(),
            password: Some("hunter2-very-secret".to_string()),
            ..Default::default()
        })
        .unwrap();

    let toml_text = std::fs::read_to_string(layout.servers_path()).unwrap();
    assert!(!toml_text.contains("hunter2-very-secret"));
    let parsed: toml::Value = toml::from_str(&toml_text).unwrap();
    let stored = &parsed["servers"][0];
    assert!(stored.get("password").is_none());
    assert!(stored["password_enc"].as_str().is_some());
    assert_eq!(mode(&layout.servers_path()), 0o600);
    assert_eq!(mode(&layout.master_key_path()), 0o600);
    assert_eq!(
        std::fs::metadata(layout.master_key_path()).unwrap().len(),
        32
    );

    let reopened = ServerRegistry::open(&layout).unwrap();
    let loaded = reopened.get(&created.id).unwrap();
    assert_eq!(loaded.password.as_deref(), Some("hunter2-very-secret"));
    assert_eq!(loaded.secrets_set(), vec!["password".to_string()]);

    let viewer = account(BridgeRole::Full, None);
    let wire = ServerEntryWire::from_entry(loaded, &viewer);
    let json = serde_json::to_value(&wire).unwrap();
    assert!(json.get("password").is_none());
    assert!(json.get("password_enc").is_none());
    assert_eq!(json["secrets_set"], serde_json::json!(["password"]));
    assert!(json.get("account_read_only").is_none());
    let text = serde_json::to_string(&wire).unwrap();
    assert!(!text.contains("hunter2-very-secret"));

    let corrupt_dir = tempfile::tempdir().unwrap();
    let corrupt_layout = ConfigDir::at(corrupt_dir.path());
    corrupt_layout.ensure().unwrap();
    std::fs::write(corrupt_layout.master_key_path(), b"short").unwrap();
    let error = ServerRegistry::open(&corrupt_layout)
        .err()
        .expect("corrupt master.key must fail open");
    assert!(error.contains("corrupt"));
    assert_eq!(
        std::fs::read(corrupt_layout.master_key_path()).unwrap(),
        b"short"
    );
}

#[test]
fn merge_rules_keep_require_or_replace_password() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::for_tests(dir.path()).unwrap();
    let admin = account(BridgeRole::Admin, None);
    let created = add_server_inner(
        &state,
        &admin,
        &request(r#"{"name":"prod","host":"127.0.0.1","port":6379,"password":"old"}"#),
    )
    .unwrap();
    let id = created.entry.id.clone();

    let updated =
        update_server_inner(&state, &admin, &id, &request(r#"{"name":"prod-renamed"}"#)).unwrap();
    assert_eq!(updated.entry.name, "prod-renamed");
    assert_eq!(
        state.servers.get(&id).unwrap().password.as_deref(),
        Some("old")
    );

    let error =
        update_server_inner(&state, &admin, &id, &request(r#"{"host":"10.0.0.9"}"#)).unwrap_err();
    assert!(matches!(error, ApiError::BadRequest(ref message) if message.contains("password")));
    assert_eq!(state.servers.get(&id).unwrap().host, "127.0.0.1");

    let updated = update_server_inner(
        &state,
        &admin,
        &id,
        &request(r#"{"host":"10.0.0.9","password":"new"}"#),
    )
    .unwrap();
    assert_eq!(updated.entry.host, "10.0.0.9");
    assert_eq!(
        state.servers.get(&id).unwrap().password.as_deref(),
        Some("new")
    );

    let updated = update_server_inner(
        &state,
        &admin,
        &id,
        &request(r#"{"port":6380,"password":null}"#),
    )
    .unwrap();
    assert_eq!(updated.entry.port, 6380);
    assert_eq!(state.servers.get(&id).unwrap().password, None);
    assert!(updated.secrets_set.is_empty());

    let existing = state.servers.get(&id).unwrap();
    let merged =
        apply_update(&existing, &request(r#"{"description":"only description"}"#)).unwrap();
    assert_eq!(merged.description.as_deref(), Some("only description"));
}

#[test]
fn duplicate_id_and_name_conflicts_and_unknown_ids() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::for_tests(dir.path()).unwrap();
    let admin = account(BridgeRole::Admin, None);
    let created =
        add_server_inner(&state, &admin, &request(r#"{"id":"s1","name":"prod"}"#)).unwrap();
    assert_eq!(created.entry.id, "s1");

    let duplicate_id =
        add_server_inner(&state, &admin, &request(r#"{"id":"s1","name":"other"}"#)).unwrap_err();
    assert!(matches!(duplicate_id, ApiError::Conflict(_)));

    let duplicate_name =
        add_server_inner(&state, &admin, &request(r#"{"id":"s2","name":"prod"}"#)).unwrap_err();
    assert!(matches!(duplicate_name, ApiError::Conflict(_)));

    let unknown_update =
        update_server_inner(&state, &admin, "missing", &request(r#"{"name":"nope"}"#)).unwrap_err();
    assert!(matches!(unknown_update, ApiError::NotFound(_)));

    let unknown_delete = state.servers.delete("missing").unwrap_err();
    assert!(matches!(unknown_delete, ApiError::NotFound(_)));
}

#[test]
fn validation_errors_reject_empty_name_host_and_zero_port() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::for_tests(dir.path()).unwrap();
    let admin = account(BridgeRole::Admin, None);

    for body in [
        r#"{"name":"","host":"127.0.0.1","port":6379}"#,
        r#"{"name":"prod","host":"","port":6379}"#,
        r#"{"name":"prod","host":"127.0.0.1","port":0}"#,
    ] {
        let error = add_server_inner(&state, &admin, &request(body)).unwrap_err();
        assert!(matches!(error, ApiError::BadRequest(_)), "body={body}");
    }
    let error = state
        .servers
        .create(entry("x", " "))
        .expect_err("invalid entry must fail");
    assert!(matches!(error, ApiError::BadRequest(_)));
}

#[tokio::test]
async fn delete_removes_from_registry_and_closes_sessions_and_pools() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::for_tests(dir.path()).unwrap();
    let admin = account(BridgeRole::Admin, None);
    let created =
        add_server_inner(&state, &admin, &request(r#"{"id":"s1","name":"prod"}"#)).unwrap();
    let id = created.entry.id.clone();

    delete_server_inner(&state, &admin, &id).await.unwrap();
    assert!(state.servers.get(&id).is_none());
    assert!(list_servers_inner(&state, &admin).is_empty());
    assert_eq!(state.servers.close_pools(&id), 0);
    let reopen = AppState::for_tests(dir.path()).unwrap();
    assert!(reopen.servers.get(&id).is_none());
    let second_delete = delete_server_inner(&state, &admin, &id).await.unwrap_err();
    assert!(matches!(second_delete, ApiError::NotFound(_)));
}

#[tokio::test]
async fn backend_errors_unknown_servers_and_unreachable_host() {
    let dir = tempfile::tempdir().unwrap();
    let layout = ConfigDir::at(dir.path());
    let registry = Arc::new(ServerRegistry::open(&layout).unwrap());
    registry
        .create(ServerEntry {
            id: "s1".to_string(),
            name: "standalone".to_string(),
            host: "127.0.0.1".to_string(),
            port: 6399,
            connection_timeout: Some(1),
            response_timeout: Some(1),
            ..Default::default()
        })
        .unwrap();

    let backend = RedisBackend::new(registry.clone());
    assert!(backend.connect("missing", 0).await.is_err());
    assert!(backend.connect_shared("missing", 0).await.is_err());
    assert!(backend.masters("missing").await.is_err());

    let nodes = backend.masters("s1").await.unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].label, "127.0.0.1:6399");
    assert_eq!(nodes[0].host, "127.0.0.1");
    assert_eq!(nodes[0].port, 6399);
    assert_eq!(backend.close_pools("s1"), 0);

    let error = tokio::time::timeout(Duration::from_secs(5), backend.connect("s1", 0))
        .await
        .expect("connect should finish promptly")
        .err()
        .expect("unreachable server must error");
    assert!(error.contains("cannot connect"));

    let trait_backend = build_backend(registry.clone());
    assert!(trait_backend.connect_shared("missing", 0).await.is_err());

    let mut unreachable = ServerEntry {
        id: "s2".to_string(),
        name: "unreachable".to_string(),
        host: "127.0.0.1".to_string(),
        port: 1,
        connection_timeout: Some(1),
        response_timeout: Some(1),
        ..Default::default()
    };
    unreachable.port = 1;
    let direct = connect_entry_direct(&unreachable, 0).await;
    assert!(direct.is_err());
}

#[test]
fn handler_helpers_filter_visibility_and_mark_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::for_tests(dir.path()).unwrap();
    let admin = account(BridgeRole::Admin, None);
    add_server_inner(
        &state,
        &admin,
        &request(r#"{"name":"prod-1","password":"pw"}"#),
    )
    .unwrap();
    add_server_inner(&state, &admin, &request(r#"{"name":"dev-1"}"#)).unwrap();

    let limited = account(BridgeRole::Full, Some(vec!["prod-*"]));
    let visible = list_servers_inner(&state, &limited);
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].entry.name, "prod-1");
    assert!(!visible[0].account_read_only);
    let json = serde_json::to_value(&visible[0]).unwrap();
    assert!(json.get("password").is_none());
    assert_eq!(json["secrets_set"], serde_json::json!(["password"]));

    let read_only = account(BridgeRole::ReadOnly, Some(vec!["prod-*:ro"]));
    let visible = list_servers_inner(&state, &read_only);
    assert_eq!(visible.len(), 1);
    assert!(visible[0].account_read_only);
    assert_eq!(
        serde_json::to_value(&visible[0]).unwrap()["account_read_only"],
        serde_json::json!(true)
    );

    let forbidden =
        add_server_inner(&state, &limited, &request(r#"{"name":"prod-2"}"#)).unwrap_err();
    assert!(matches!(forbidden, ApiError::Forbidden(_)));

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let hidden = runtime
        .block_on(diagnose_server_inner(&state, &limited, "missing"))
        .unwrap_err();
    assert!(matches!(hidden, ApiError::UnknownServer(_)));
}

// --- Fake RESP server for backend/diagnostics/kill-script tests ------------

async fn read_line(reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line).await.ok()?;
    if line.is_empty() {
        return None;
    }
    if line.ends_with(b"\r\n") {
        line.truncate(line.len() - 2);
    }
    Some(line)
}

async fn read_command(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
) -> Option<Vec<Vec<u8>>> {
    let header = read_line(reader).await?;
    if header.first() != Some(&b'*') {
        return None;
    }
    let count: usize = std::str::from_utf8(&header[1..]).ok()?.parse().ok()?;
    let mut args = Vec::with_capacity(count);
    for _ in 0..count {
        let length_line = read_line(reader).await?;
        if length_line.first() != Some(&b'$') {
            return None;
        }
        let length: usize = std::str::from_utf8(&length_line[1..]).ok()?.parse().ok()?;
        let mut data = vec![0u8; length];
        reader.read_exact(&mut data).await.ok()?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).await.ok()?;
        args.push(data);
    }
    Some(args)
}

async fn handle_connection(stream: TcpStream) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    while let Some(args) = read_command(&mut reader).await {
        let Some(first) = args.first() else {
            continue;
        };
        let name = String::from_utf8_lossy(first).to_ascii_uppercase();
        let response: Vec<u8> = match name.as_str() {
            "PING" => b"+PONG\r\n".to_vec(),
            "CLIENT" | "SELECT" | "AUTH" => b"+OK\r\n".to_vec(),
            "INFO" => b"$19\r\nredis_version:7.2.0\r\n".to_vec(),
            "CONFIG" => b"*2\r\n$9\r\ndatabases\r\n$2\r\n16\r\n".to_vec(),
            "GET" => b"$3\r\nbar\r\n".to_vec(),
            "SET" => b"+OK\r\n".to_vec(),
            "SCRIPT" | "FUNCTION" => b"-NOTBUSY No scripts in execution right now.\r\n".to_vec(),
            _ => b"+OK\r\n".to_vec(),
        };
        if write_half.write_all(&response).await.is_err() {
            break;
        }
        let _ = write_half.flush().await;
    }
}

async fn spawn_fake_redis() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(handle_connection(stream));
        }
    });
    (addr, task)
}

#[tokio::test]
async fn diagnostics_and_kill_script_against_fake_redis() {
    let (addr, server_task) = spawn_fake_redis().await;
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::for_tests(dir.path()).unwrap();
    let admin = account(BridgeRole::Admin, None);
    let created = add_server_inner(
        &state,
        &admin,
        &request(&format!(
            r#"{{"id":"s1","name":"fake","host":"127.0.0.1","port":{},"password":"pw"}}"#,
            addr.port()
        )),
    )
    .unwrap();
    let id = created.entry.id.clone();

    let report = diagnose_server_inner(&state, &admin, &id).await.unwrap();
    let stages: Vec<(&str, &str)> = report
        .stages
        .iter()
        .map(|stage| (stage.stage.as_str(), stage.status.as_str()))
        .collect();
    assert_eq!(
        stages,
        vec![
            ("connect", "ok"),
            ("auth", "ok"),
            ("version", "ok"),
            ("databases", "ok")
        ],
        "report={report:?}"
    );
    let version = report
        .stages
        .iter()
        .find(|stage| stage.stage == "version")
        .unwrap();
    assert_eq!(version.detail.as_deref(), Some("7.2.0"));
    let databases = report
        .stages
        .iter()
        .find(|stage| stage.stage == "databases")
        .unwrap();
    assert_eq!(databases.detail.as_deref(), Some("16"));
    assert!(!serde_json::to_string(&report).unwrap().contains("\"pw\""));

    let draft = diagnose_draft_inner(
        &state,
        &DiagnoseDraftRequest {
            server: Some(request(&format!(
                r#"{{"id":"s1","name":"fake-draft","host":"127.0.0.1","port":{}}}"#,
                addr.port()
            ))),
            keep_secrets: vec!["password".to_string()],
        },
    )
    .await
    .unwrap();
    assert_eq!(draft.stages[0].status, "ok");

    let kill = kill_script_inner(&state, &admin, &id, &KillScriptRequest { target: None })
        .await
        .unwrap();
    assert_eq!(kill.replies.len(), 1);
    assert_eq!(kill.replies[0].target, "script");
    assert!(!kill.replies[0].ok);
    let error = kill.replies[0].error.as_deref().unwrap();
    assert!(
        error.to_ascii_lowercase().contains("notbusy"),
        "error={error}"
    );

    let function_kill = kill_script_inner(
        &state,
        &admin,
        &id,
        &KillScriptRequest {
            target: Some("function".to_string()),
        },
    )
    .await
    .unwrap();
    assert_eq!(function_kill.replies[0].target, "function");
    assert!(!function_kill.replies[0].ok);

    let replies = serde_json::to_value(&kill).unwrap();
    assert_eq!(replies["replies"][0]["target"], serde_json::json!("script"));
    assert_eq!(replies["replies"][0]["ok"], serde_json::json!(false));
    assert!(replies["replies"][0]["error"].is_string());

    // Backend exec and pipeline through the shared connection.
    let backend = state.backend.clone();
    let mut conn = backend.connect_shared(&id, 0).await.unwrap();
    let reply = conn.exec(&[b"PING".to_vec()]).await.unwrap();
    assert_eq!(reply, redis::Value::SimpleString("PONG".to_string()));

    let pipeline = conn
        .pipeline(
            &[
                vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()],
                vec![b"GET".to_vec(), b"k".to_vec()],
            ],
            false,
        )
        .await
        .unwrap();
    assert_eq!(pipeline.len(), 2);

    let mut dedicated = state.backend.connect(&id, 0).await.unwrap();
    let pong = dedicated.exec(&[b"PING".to_vec()]).await.unwrap();
    assert_eq!(pong, redis::Value::SimpleString("PONG".to_string()));

    assert!(state.backend.connect_shared("unknown", 0).await.is_err());

    server_task.abort();
}

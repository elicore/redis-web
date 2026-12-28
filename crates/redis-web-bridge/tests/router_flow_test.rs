//! Cross-module router integration test: setup -> add server -> exec -> sessions
//! -> read-only account -> write lock/unlock -> danger confirmation.
//!
//! Uses an in-memory fake backend so no live Redis is required.

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::Router;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use http_body_util::BodyExt;
use redis_web_bridge::backend::{Backend, BoxFut, Connection, MasterNode};
use redis_web_bridge::layout::ConfigDir;
use redis_web_bridge::state::BridgeOptions;
use redis_web_bridge::{router, AppState};
use redis_web_core::resp::encode_command;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tower::ServiceExt;

const PEER: &str = "127.0.0.1:40100";

#[derive(Default)]
struct FakeDb {
    keys: HashMap<String, Vec<u8>>,
    log: Vec<Vec<Vec<u8>>>,
}

struct FakeConn {
    db: Arc<Mutex<FakeDb>>,
}

impl FakeConn {
    fn exec_sync(&mut self, args: &[Vec<u8>]) -> redis::Value {
        use redis::Value;
        let mut db = self.db.lock().unwrap();
        db.log.push(args.to_vec());
        let name = args
            .first()
            .map(|a| String::from_utf8_lossy(a).to_ascii_uppercase())
            .unwrap_or_default();
        let text = |i: usize| String::from_utf8_lossy(&args[i]).to_string();
        match name.as_str() {
            "SET" => {
                db.keys
                    .insert(text(1), args.get(2).cloned().unwrap_or_default());
                Value::Okay
            }
            "GET" => match db.keys.get(&text(1)) {
                Some(v) => Value::BulkString(v.clone()),
                None => Value::Nil,
            },
            "DEL" => {
                for arg in &args[1..] {
                    db.keys.remove(&String::from_utf8_lossy(arg).to_string());
                }
                Value::Int(1)
            }
            "FLUSHALL" => {
                db.keys.clear();
                Value::Okay
            }
            "PING" => Value::SimpleString("PONG".to_string()),
            "SELECT" => Value::Okay,
            _ => Value::Okay,
        }
    }
}

impl Connection for FakeConn {
    fn exec<'a>(&'a mut self, args: &'a [Vec<u8>]) -> BoxFut<'a, Result<redis::Value, String>> {
        Box::pin(async move { Ok(self.exec_sync(args)) })
    }

    fn pipeline<'a>(
        &'a mut self,
        cmds: &'a [Vec<Vec<u8>>],
        atomic: bool,
    ) -> BoxFut<'a, Result<Vec<redis::Value>, String>> {
        Box::pin(async move {
            use redis::Value;
            let replies: Vec<Value> = cmds.iter().map(|c| self.exec_sync(c)).collect();
            if atomic {
                // Mirrors redis-rs raw pipeline replies: MULTI OK, QUEUEDs, EXEC array.
                let mut raw = vec![Value::Okay];
                raw.extend((0..replies.len()).map(|_| Value::SimpleString("QUEUED".to_string())));
                raw.push(Value::Array(replies));
                Ok(raw)
            } else {
                Ok(replies)
            }
        })
    }
}

struct FakeBackend {
    db: Arc<Mutex<FakeDb>>,
}

impl Backend for FakeBackend {
    fn connect<'a>(
        &'a self,
        _server_id: &'a str,
        _db: usize,
    ) -> BoxFut<'a, Result<Box<dyn Connection>, String>> {
        Box::pin(async move {
            Ok(Box::new(FakeConn {
                db: self.db.clone(),
            }) as Box<dyn Connection>)
        })
    }

    fn connect_shared<'a>(
        &'a self,
        _server_id: &'a str,
        _db: usize,
    ) -> BoxFut<'a, Result<Box<dyn Connection>, String>> {
        Box::pin(async move {
            Ok(Box::new(FakeConn {
                db: self.db.clone(),
            }) as Box<dyn Connection>)
        })
    }

    fn connect_node<'a>(
        &'a self,
        _server_id: &'a str,
        _db: usize,
        _node: &'a MasterNode,
    ) -> BoxFut<'a, Result<Box<dyn Connection>, String>> {
        Box::pin(async move {
            Ok(Box::new(FakeConn {
                db: self.db.clone(),
            }) as Box<dyn Connection>)
        })
    }

    fn masters<'a>(&'a self, _server_id: &'a str) -> BoxFut<'a, Result<Vec<MasterNode>, String>> {
        Box::pin(async move {
            Ok(vec![MasterNode {
                label: "127.0.0.1:6379".to_string(),
                host: "127.0.0.1".to_string(),
                port: 6379,
            }])
        })
    }
}

struct TestApp {
    _dir: TempDir,
    state: Arc<AppState>,
    app: Router,
    db: Arc<Mutex<FakeDb>>,
}

fn test_app() -> TestApp {
    let dir = tempfile::tempdir().unwrap();
    let mut state = AppState::open(
        ConfigDir::at(dir.path()),
        BridgeOptions {
            insecure_cookie: true,
            audit_log: true,
            ..Default::default()
        },
    )
    .unwrap();
    let db = Arc::new(Mutex::new(FakeDb::default()));
    state.backend = Arc::new(FakeBackend { db: db.clone() });
    let state = Arc::new(state);
    let app = router(state.clone());
    TestApp {
        _dir: dir,
        state,
        app,
        db,
    }
}

async fn call(
    app: &Router,
    method: Method,
    uri: &str,
    body: Option<Value>,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let body = match body {
        Some(value) => {
            builder = builder.header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let mut req = builder.body(body).unwrap();
    let addr: SocketAddr = PEER.parse().unwrap();
    req.extensions_mut().insert(ConnectInfo(addr));
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, headers, value)
}

fn cookie_pair(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get("set-cookie")?.to_str().ok()?;
    Some(raw.split(';').next()?.trim().to_string())
}

fn b64_cmd(parts: &[&str]) -> String {
    let args: Vec<Vec<u8>> = parts.iter().map(|p| p.as_bytes().to_vec()).collect();
    B64.encode(encode_command(&args))
}

async fn setup_admin(t: &TestApp) -> Vec<(String, String)> {
    let token = t
        .state
        .auth
        .active_setup_token()
        .expect("setup should be open");
    let (status, headers, _) = call(
        &t.app,
        Method::POST,
        "/v1/setup",
        Some(json!({"token": token, "name": "admin", "password": "admin-password"})),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cookie = cookie_pair(&headers).expect("setup must sign in");
    vec![("cookie".to_string(), cookie)]
}

#[tokio::test]
async fn end_to_end_bridge_flow() {
    let t = test_app();

    // --- setup + login ---
    let (status, _, body) = call(&t.app, Method::GET, "/v1/setup", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["open"], true);
    let token = t.state.auth.active_setup_token().unwrap();
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/setup",
        Some(json!({"token": "wrong", "name": "admin", "password": "admin-password"})),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let admin = setup_admin(&t).await;
    let (status, _, body) = call(&t.app, Method::GET, "/v1/setup", None, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["open"], false);
    // setup token is single-use / closed after admin exists
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/setup",
        Some(json!({"token": token, "name": "other", "password": "another-password"})),
        &[],
    )
    .await;
    assert_ne!(status, StatusCode::OK);

    // --- server registry ---
    let (status, _, server) = call(
        &t.app,
        Method::POST,
        "/v1/servers",
        Some(json!({"name": "local", "host": "127.0.0.1", "port": 6379, "password": "s3cret"})),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "server: {server}");
    let server_id = server["id"].as_str().unwrap().to_string();
    assert_eq!(server["secrets_set"], json!(["password"]));
    assert!(server.get("password").is_none());
    assert!(!server.to_string().contains("s3cret"));

    let (status, _, list) = call(
        &t.app,
        Method::GET,
        "/v1/servers",
        None,
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list.as_array().unwrap().len(), 1);

    // --- exec: SET / GET ---
    let (status, _, body) = call(
        &t.app,
        Method::POST,
        "/v1/exec",
        Some(json!({"server": server_id, "db": 0, "commands": [b64_cmd(&["SET", "k", "hello"])]})),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply = B64.decode(body["replies"][0].as_str().unwrap()).unwrap();
    assert_eq!(reply, b"+OK\r\n");

    let (status, _, body) = call(
        &t.app,
        Method::POST,
        "/v1/exec",
        Some(json!({"server": server_id, "commands": [b64_cmd(&["GET", "k"])]})),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        B64.decode(body["replies"][0].as_str().unwrap()).unwrap(),
        b"$5\r\nhello\r\n"
    );

    // --- pipeline framing ---
    let (status, _, body) = call(
        &t.app,
        Method::POST,
        "/v1/exec",
        Some(json!({
            "server": server_id,
            "commands": [b64_cmd(&["SET", "a", "1"]), b64_cmd(&["GET", "a"])],
            "pipeline": {"offset": 0, "count": 2, "atomic": false}
        })),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["replies"].as_array().unwrap().len(), 2);

    let (status, _, body) = call(
        &t.app,
        Method::POST,
        "/v1/exec",
        Some(json!({
            "server": server_id,
            "commands": [b64_cmd(&["GET", "a"]), b64_cmd(&["GET", "k"])],
            "pipeline": {"offset": 0, "count": 3, "atomic": false}
        })),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "bad_request");

    // --- connection-state guard + sessions ---
    let (status, _, body) = call(
        &t.app,
        Method::POST,
        "/v1/exec",
        Some(json!({"server": server_id, "commands": [b64_cmd(&["SELECT", "1"])]})),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["message"].as_str().unwrap().contains("session"));

    let (status, _, body) = call(
        &t.app,
        Method::POST,
        "/v1/session",
        Some(json!({"server": server_id, "db": 0})),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let session = body["session"].as_str().unwrap().to_string();

    let (status, _, body) = call(
        &t.app,
        Method::POST,
        "/v1/exec",
        Some(json!({"server": server_id, "session": session, "commands": [b64_cmd(&["SELECT", "1"])]})),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, _, _) = call(
        &t.app,
        Method::DELETE,
        &format!("/v1/session/{session}"),
        None,
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/exec",
        Some(json!({"server": server_id, "session": session, "commands": [b64_cmd(&["PING"])]})),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // --- read-only account via invitation ---
    let (status, _, invite) = call(
        &t.app,
        Method::POST,
        "/v1/admin/invites",
        Some(json!({"role": "read_only"})),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{invite}");
    let code = invite["code"].as_str().unwrap().to_string();
    let (status, headers, body) = call(
        &t.app,
        Method::POST,
        "/v1/register",
        Some(json!({"code": code, "name": "viewer", "password": "viewer-password"})),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let viewer_cookie = cookie_pair(&headers).unwrap();

    let (status, _, body) = call(
        &t.app,
        Method::POST,
        "/v1/exec",
        Some(json!({"server": server_id, "commands": [b64_cmd(&["SET", "nope", "1"])]})),
        &[("cookie", &viewer_cookie)],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "forbidden");
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/exec",
        Some(json!({"server": server_id, "commands": [b64_cmd(&["GET", "k"])]})),
        &[("cookie", &viewer_cookie)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // viewer cannot add servers or list accounts
    let (status, _, _) = call(
        &t.app,
        Method::GET,
        "/v1/admin/accounts",
        None,
        &[("cookie", &viewer_cookie)],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/servers",
        Some(json!({"name": "x", "host": "127.0.0.1", "port": 6379})),
        &[("cookie", &viewer_cookie)],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // --- write lock + unlock window ---
    let (status, _, body) = call(
        &t.app,
        Method::PUT,
        &format!("/v1/servers/{server_id}"),
        Some(json!({"write_locked": true})),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["write_locked"], true);

    let (status, _, body) = call(
        &t.app,
        Method::POST,
        "/v1/exec",
        Some(json!({"server": server_id, "commands": [b64_cmd(&["SET", "blocked", "1"])]})),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");
    assert_eq!(body["error"], "confirmation_required");
    assert_eq!(body["kind"], "danger.write_locked");
    assert_eq!(body["strictness"], "click");
    assert!(!t.db.lock().unwrap().keys.contains_key("blocked"));

    let (status, _, body) = call(
        &t.app,
        Method::POST,
        &format!("/v1/servers/{server_id}/unlock"),
        Some(json!({"confirm": "yes"})),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["seconds"], 900);

    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/exec",
        Some(json!({"server": server_id, "commands": [b64_cmd(&["SET", "allowed", "1"])]})),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // dangerous command still needs its own confirmation in an unlock window
    let (status, _, body) = call(
        &t.app,
        Method::POST,
        "/v1/exec",
        Some(json!({"server": server_id, "commands": [b64_cmd(&["FLUSHALL"])]})),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");
    assert_eq!(body["kind"], "danger.flushall");

    // batch smuggling: nothing executes when one command is refused
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/exec",
        Some(json!({
            "server": server_id,
            "commands": [b64_cmd(&["GET", "allowed"]), b64_cmd(&["FLUSHALL"])],
            "pipeline": {"offset": 0, "count": 2, "atomic": false}
        })),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED);

    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/exec",
        Some(json!({"server": server_id, "commands": [b64_cmd(&["FLUSHALL"])], "confirm": "yes"})),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(t.db.lock().unwrap().keys.is_empty());

    let (status, _, _) = call(
        &t.app,
        Method::DELETE,
        &format!("/v1/servers/{server_id}/unlock"),
        None,
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, body) = call(
        &t.app,
        Method::POST,
        "/v1/exec",
        Some(json!({"server": server_id, "commands": [b64_cmd(&["SET", "again", "1"])]})),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::PRECONDITION_REQUIRED, "{body}");

    // --- diagnose on unreachable port returns a report, not 500/leak ---
    let (status, _, body) = call(
        &t.app,
        Method::POST,
        "/v1/servers/diagnose",
        Some(json!({"server": {"host": "127.0.0.1", "port": 1, "connection_timeout": 1}})),
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["stages"][0]["stage"], "connect");
    assert_eq!(body["stages"][0]["status"], "error");
    assert!(!body.to_string().contains("s3cret"));

    // --- Basic auth + logout ---
    let basic = format!("Basic {}", B64.encode("admin:admin-password"));
    let (status, _, _) = call(
        &t.app,
        Method::GET,
        "/v1/servers",
        None,
        &[("authorization", &basic)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/logout",
        None,
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(
        &t.app,
        Method::GET,
        "/v1/account",
        None,
        &[("cookie", &admin[0].1)],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // --- delete server -> 204, then list empty ---
    let (status, _, _) = call(
        &t.app,
        Method::DELETE,
        &format!("/v1/servers/{server_id}"),
        None,
        &[("authorization", &basic)],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, list) = call(
        &t.app,
        Method::GET,
        "/v1/servers",
        None,
        &[("authorization", &basic)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(list.as_array().unwrap().is_empty());
}

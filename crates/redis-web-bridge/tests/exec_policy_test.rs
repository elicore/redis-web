//! Integration tests for `/v1/exec`, sessions, policy and unlock routes.

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use redis::Value;
use redis_web_bridge::accounts::Accounts;
use redis_web_bridge::audit::Audit;
use redis_web_bridge::auth::{AuthAccount, AuthOptions, AuthService};
use redis_web_bridge::backend::{Backend, BoxFut, Connection, MasterNode};
use redis_web_bridge::error::ApiError;
use redis_web_bridge::exec_routes::{
    aim_at_nodes, decode_commands, execute_decoded, execute_on_server,
};
use redis_web_bridge::layout::ConfigDir;
use redis_web_bridge::policy::{
    classify_dangerous, holds_connection, is_read_only_command, reveals_secrets, ConfirmStrictness,
    DangerKind, Unlocks, Verdict, WRITE_UNLOCK_SECS,
};
use redis_web_bridge::policy_routes::{lock_writes_for, unlock_writes_for};
use redis_web_bridge::servers::{ServerEntry, ServerRegistry};
use redis_web_bridge::session_routes::{close_session_for, open_session_for};
use redis_web_bridge::sessions::{SessionRunError, Sessions};
use redis_web_bridge::state::AppState;
use redis_web_bridge::wire::{
    BridgeRole, ExecWireRequest, PipelineSpec, SessionWireRequest, UnlockWireRequest,
    BRIDGE_MAX_REQUEST_BYTES,
};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct FakeState {
    commands: Mutex<Vec<String>>,
    pipeline_calls: Mutex<Vec<(usize, bool)>>,
    masters: Mutex<Vec<MasterNode>>,
    fail_exec: Mutex<Option<String>>,
    fail_connect: Mutex<Option<String>>,
    replies: Mutex<VecDeque<Value>>,
}

struct FakeConnection {
    state: Arc<FakeState>,
}

fn reply_for(args: &[Vec<u8>]) -> Value {
    let name = args
        .first()
        .map(|a| String::from_utf8_lossy(a).to_ascii_uppercase())
        .unwrap_or_default();
    match name.as_str() {
        "PING" => Value::BulkString(b"PONG".to_vec()),
        "SET" => Value::Okay,
        "GET" | "ECHO" => {
            let value = args.get(1).cloned().unwrap_or_default();
            Value::BulkString(value)
        }
        _ => Value::BulkString(
            args.iter()
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect::<Vec<_>>()
                .join(" ")
                .into_bytes(),
        ),
    }
}

fn record_command(state: &FakeState, args: &[Vec<u8>]) {
    state.commands.lock().unwrap().push(
        args.iter()
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect::<Vec<_>>()
            .join(" "),
    );
}

impl Connection for FakeConnection {
    fn exec<'a>(&'a mut self, args: &'a [Vec<u8>]) -> BoxFut<'a, Result<Value, String>> {
        record_command(&self.state, args);
        let failure = self.state.fail_exec.lock().unwrap().clone();
        let scripted = self.state.replies.lock().unwrap().pop_front();
        Box::pin(async move {
            if let Some(message) = failure {
                return Err(message);
            }
            Ok(scripted.unwrap_or_else(|| reply_for(args)))
        })
    }

    fn pipeline<'a>(
        &'a mut self,
        cmds: &'a [Vec<Vec<u8>>],
        atomic: bool,
    ) -> BoxFut<'a, Result<Vec<Value>, String>> {
        for cmd in cmds {
            record_command(&self.state, cmd);
        }
        self.state
            .pipeline_calls
            .lock()
            .unwrap()
            .push((cmds.len(), atomic));
        let failure = self.state.fail_exec.lock().unwrap().clone();
        Box::pin(async move {
            if let Some(message) = failure {
                return Err(message);
            }
            if atomic {
                let mut raw = vec![Value::Okay];
                for _ in cmds {
                    raw.push(Value::BulkString(b"QUEUED".to_vec()));
                }
                raw.push(Value::Array(
                    cmds.iter().map(|cmd| reply_for(cmd)).collect(),
                ));
                Ok(raw)
            } else {
                Ok(cmds.iter().map(|cmd| reply_for(cmd)).collect())
            }
        })
    }
}

struct FakeBackend {
    state: Arc<FakeState>,
}

impl Backend for FakeBackend {
    fn connect<'a>(
        &'a self,
        _server_id: &'a str,
        _db: usize,
    ) -> BoxFut<'a, Result<Box<dyn Connection>, String>> {
        let state = self.state.clone();
        Box::pin(async move {
            if let Some(message) = state.fail_connect.lock().unwrap().clone() {
                return Err(message);
            }
            Ok(Box::new(FakeConnection { state }) as Box<dyn Connection>)
        })
    }

    fn masters<'a>(&'a self, _server_id: &'a str) -> BoxFut<'a, Result<Vec<MasterNode>, String>> {
        let state = self.state.clone();
        Box::pin(async move { Ok(state.masters.lock().unwrap().clone()) })
    }
}

struct Env {
    _dir: tempfile::TempDir,
    state: AppState,
    fake: Arc<FakeState>,
}

fn env(audit: bool) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let layout = ConfigDir::at(dir.path());
    layout.ensure().unwrap();
    let fake = Arc::new(FakeState::default());
    let backend: Arc<dyn Backend> = Arc::new(FakeBackend {
        state: fake.clone(),
    });
    let accounts = Arc::new(Accounts::open(&layout).unwrap());
    let audit_sink = Arc::new(Audit::open(&layout, audit));
    let state = AppState {
        dir: Arc::new(layout.clone()),
        accounts: accounts.clone(),
        auth: Arc::new(
            AuthService::open(
                &layout,
                AuthOptions::default(),
                accounts,
                audit_sink.clone(),
            )
            .unwrap(),
        ),
        servers: Arc::new(ServerRegistry::open(&layout).unwrap()),
        backend,
        sessions: Arc::new(Sessions::new()),
        unlocks: Arc::new(Unlocks::new()),
        audit: audit_sink,
        base_path: String::new(),
        static_dir: None,
        store_probe: None,
    };
    Env {
        _dir: dir,
        state,
        fake,
    }
}

fn who(name: &str, role: BridgeRole, servers: Option<Vec<&str>>) -> AuthAccount {
    AuthAccount {
        name: name.to_string(),
        role,
        servers: servers.map(|items| items.into_iter().map(str::to_string).collect()),
        proxy: false,
        token: None,
    }
}

fn server(id: &str, name: &str) -> ServerEntry {
    ServerEntry {
        id: id.to_string(),
        name: name.to_string(),
        ..Default::default()
    }
}

fn args(parts: &[&str]) -> Vec<Vec<u8>> {
    parts.iter().map(|p| p.as_bytes().to_vec()).collect()
}

fn wire_command(parts: &[&str]) -> String {
    B64.encode(redis_web_core::resp::encode_command(&args(parts)))
}

fn request(server: &str, commands: &[&[&str]]) -> ExecWireRequest {
    ExecWireRequest {
        server: server.to_string(),
        commands: commands.iter().map(|parts| wire_command(parts)).collect(),
        ..Default::default()
    }
}

fn decode_reply(reply: &str) -> Vec<u8> {
    B64.decode(reply.as_bytes()).unwrap()
}

#[test]
fn policy_contract_helpers_are_exposed() {
    for name in [
        "AUTH",
        "SELECT",
        "MULTI",
        "BLPOP",
        "SUBSCRIBE",
        "DEBUG",
        "PSYNC",
    ] {
        assert!(holds_connection(&args(&[name])), "{name}");
    }
    assert!(holds_connection(&args(&["client", "setname", "x"])));
    assert!(!holds_connection(&args(&["CLIENT", "LIST"])));
    assert!(holds_connection(&args(&[
        "xread", "block", "0", "STREAMS", "s", "$"
    ])));
    assert!(!holds_connection(&args(&[
        "XREAD", "STREAMS", "s", "BLOCK"
    ])));
    assert_eq!(
        classify_dangerous("FLUSHALL", &[]),
        Some(DangerKind::FlushAll)
    );
    assert_eq!(
        classify_dangerous("KEYS", &["*".to_string()]),
        Some(DangerKind::KeysGlob)
    );
    assert!(is_read_only_command("GET", &["k"]));
    assert!(!is_read_only_command("SET", &["k", "v"]));
    assert!(reveals_secrets("CONFIG", &["GET", "requirepass"]));
    assert!(!reveals_secrets("CONFIG", &["GET", "maxmemory"]));
    assert_eq!(
        aim_at_nodes(
            &["a:1".into(), "b:2".into()],
            &["b:2".into(), "a:1".into(), "b:2".into()]
        ),
        vec![vec![1], vec![0, 2]]
    );
}

#[tokio::test]
async fn exec_success_encodes_replies_and_audits() {
    let env = env(true);
    let s = server("s1", "plain");
    let who = who("alice", BridgeRole::Full, None);
    let req = request("s1", &[&["SET", "k", "v"]]);
    let decoded = decode_commands(&req.commands).unwrap();
    let response = execute_on_server(
        &env.state,
        &who,
        &s,
        Some("127.0.0.1".parse().unwrap()),
        &req,
        &decoded,
    )
    .await
    .unwrap();
    assert_eq!(response.replies.len(), 1);
    assert_eq!(decode_reply(&response.replies[0]), b"+OK\r\n");
    assert!(response.nodes.is_empty());
    assert_eq!(
        *env.fake.commands.lock().unwrap(),
        vec!["SET k v".to_string()]
    );

    let audit = std::fs::read_to_string(env.state.dir.audit_path()).unwrap();
    let line: serde_json::Value = serde_json::from_str(audit.lines().next().unwrap()).unwrap();
    assert_eq!(line["event"], "command");
    assert_eq!(line["account"], "alice");
    assert_eq!(line["server"], "s1");
    assert_eq!(line["db"], 0);
    assert_eq!(line["desc"], serde_json::json!([]));
}

#[tokio::test]
async fn atomic_pipeline_and_framing_validation() {
    let env = env(false);
    let s = server("s1", "plain");
    let who = who("alice", BridgeRole::Full, None);

    let req = ExecWireRequest {
        server: "s1".into(),
        commands: vec![
            wire_command(&["SET", "k", "v"]),
            wire_command(&["GET", "k"]),
        ],
        pipeline: Some(PipelineSpec {
            offset: 3,
            count: 1,
            atomic: true,
        }),
        ..Default::default()
    };
    let decoded = decode_commands(&req.commands).unwrap();
    let response = execute_on_server(&env.state, &who, &s, None, &req, &decoded)
        .await
        .unwrap();
    assert_eq!(response.replies.len(), 1);
    assert_eq!(
        decode_reply(&response.replies[0]),
        b"*2\r\n+OK\r\n$1\r\nk\r\n"
    );
    assert_eq!(*env.fake.pipeline_calls.lock().unwrap(), vec![(2, true)]);

    env.fake.pipeline_calls.lock().unwrap().clear();
    let req = ExecWireRequest {
        server: "s1".into(),
        commands: vec![
            wire_command(&["SET", "k", "v"]),
            wire_command(&["GET", "k"]),
        ],
        pipeline: Some(PipelineSpec {
            offset: 0,
            count: 2,
            atomic: false,
        }),
        ..Default::default()
    };
    let decoded = decode_commands(&req.commands).unwrap();
    let response = execute_on_server(&env.state, &who, &s, None, &req, &decoded)
        .await
        .unwrap();
    assert_eq!(response.replies.len(), 2);
    assert_eq!(decode_reply(&response.replies[0]), b"+OK\r\n");
    assert_eq!(decode_reply(&response.replies[1]), b"$1\r\nk\r\n");
    assert_eq!(*env.fake.pipeline_calls.lock().unwrap(), vec![(2, false)]);

    // Wrong framing is refused before anything runs.
    env.fake.commands.lock().unwrap().clear();
    let req = ExecWireRequest {
        server: "s1".into(),
        commands: vec![wire_command(&["GET", "k"]), wire_command(&["GET", "k"])],
        pipeline: Some(PipelineSpec {
            offset: 0,
            count: 1,
            atomic: false,
        }),
        ..Default::default()
    };
    let decoded = decode_commands(&req.commands).unwrap();
    let error = execute_on_server(&env.state, &who, &s, None, &req, &decoded)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        ApiError::BadRequest("a pipeline of 2 commands is framed as offset 0, count 1".into())
    );
    assert!(env.fake.commands.lock().unwrap().is_empty());

    // Several commands without pipeline framing.
    let req = request("s1", &[&["GET", "k"], &["GET", "k"]]);
    let decoded = decode_commands(&req.commands).unwrap();
    let error = execute_on_server(&env.state, &who, &s, None, &req, &decoded)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        ApiError::BadRequest("several commands are a pipeline; send them with its framing".into())
    );
}

#[test]
fn decode_rejects_empty_bad_base64_incomplete_trailing_and_oversize() {
    assert_eq!(
        decode_commands(&[]).unwrap_err(),
        ApiError::BadRequest("no commands".into())
    );
    let error = decode_commands(&["not base64!!".to_string()]).unwrap_err();
    assert!(matches!(error, ApiError::BadRequest(m) if m.starts_with("command 0 is not base64:")));

    let bad_resp = B64.encode(b"not-resp\r\n");
    let error = decode_commands(&[bad_resp]).unwrap_err();
    assert!(matches!(error, ApiError::BadRequest(m) if m.starts_with("command 0:")));

    let incomplete = B64.encode(b"*2\r\n$4\r\nECHO\r\n$10\r\nhi");
    let error = decode_commands(&[incomplete]).unwrap_err();
    assert_eq!(
        error,
        ApiError::BadRequest("command 0: incomplete command frame".into())
    );

    let mut frame = redis_web_core::resp::encode_command(&args(&["PING"]));
    frame.extend_from_slice(b"extra");
    let error = decode_commands(&[B64.encode(frame)]).unwrap_err();
    assert_eq!(
        error,
        ApiError::BadRequest("command 0: trailing bytes after command".into())
    );

    let oversized = format!("*2\r\n$4\r\nECHO\r\n${}\r\n", BRIDGE_MAX_REQUEST_BYTES + 1);
    let error = decode_commands(&[B64.encode(oversized)]).unwrap_err();
    assert!(matches!(
        error,
        ApiError::BadRequest(m) if m.starts_with("command 0:") && m.contains("exceeds limit")
    ));
}

#[tokio::test]
async fn batch_refusal_denies_whole_batch_without_executing() {
    let env = env(true);
    let mut s = server("s1", "staging");
    s.write_locked = true;
    let who = who("alice", BridgeRole::Full, None);
    let req = ExecWireRequest {
        server: "s1".into(),
        commands: vec![wire_command(&["GET", "k"]), wire_command(&["FLUSHALL"])],
        pipeline: Some(PipelineSpec {
            offset: 0,
            count: 2,
            atomic: false,
        }),
        ..Default::default()
    };
    let decoded = decode_commands(&req.commands).unwrap();
    let error = execute_on_server(&env.state, &who, &s, None, &req, &decoded)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        ApiError::ConfirmationRequired {
            kind: "danger.flushall".into(),
            strictness: "click",
        }
    );
    assert!(env.fake.commands.lock().unwrap().is_empty());
    let audit = std::fs::read_to_string(env.state.dir.audit_path()).unwrap();
    let lines: Vec<serde_json::Value> = audit
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["event"], "command_refused");
    assert_eq!(lines[0]["command"], "FLUSHALL");
}

#[tokio::test]
async fn read_only_account_is_denied_writes_and_secret_reads() {
    let env = env(false);
    let s = server("s1", "plain");
    let ro = who("reader", BridgeRole::ReadOnly, None);

    for parts in [
        vec!["SET", "k", "v"],
        vec!["DEL", "k"],
        vec!["CONFIG", "GET", "requirepass"],
        vec!["ACL", "GETUSER", "default"],
    ] {
        let req = request("s1", &[&parts]);
        let decoded = decode_commands(&req.commands).unwrap();
        let error = execute_on_server(&env.state, &ro, &s, None, &req, &decoded)
            .await
            .unwrap_err();
        assert_eq!(
            error,
            ApiError::Forbidden("this account is read-only".into())
        );
    }
    assert!(env.fake.commands.lock().unwrap().is_empty());

    let req = request("s1", &[&["GET", "k"]]);
    let decoded = decode_commands(&req.commands).unwrap();
    let response = execute_on_server(&env.state, &ro, &s, None, &req, &decoded)
        .await
        .unwrap();
    assert_eq!(decode_reply(&response.replies[0]), b"$1\r\nk\r\n");

    // Per-server `:ro` rule behaves like the role.
    let ro_rule = who("limited", BridgeRole::Full, Some(vec!["s1:ro"]));
    let req = request("s1", &[&["SET", "k", "v"]]);
    let decoded = decode_commands(&req.commands).unwrap();
    assert_eq!(
        execute_on_server(&env.state, &ro_rule, &s, None, &req, &decoded)
            .await
            .unwrap_err(),
        ApiError::Forbidden("this account is read-only".into())
    );
}

#[tokio::test]
async fn write_locked_confirm_strictness_and_unlock_window() {
    let env = env(false);
    let alice = who("alice", BridgeRole::Full, None);

    let mut plain = server("s1", "staging");
    plain.write_locked = true;
    let req = request("s1", &[&["SET", "k", "v"]]);
    let decoded = decode_commands(&req.commands).unwrap();
    assert_eq!(
        execute_on_server(&env.state, &alice, &plain, None, &req, &decoded)
            .await
            .unwrap_err(),
        ApiError::ConfirmationRequired {
            kind: "danger.write_locked".into(),
            strictness: "click",
        }
    );
    let mut confirmed = req.clone();
    confirmed.confirm = Some("  yes ".into());
    let response = execute_on_server(&env.state, &alice, &plain, None, &confirmed, &decoded)
        .await
        .unwrap();
    assert_eq!(response.replies.len(), 1);

    let mut prod = server("s2", "production");
    prod.write_locked = true;
    prod.tag_color = Some("red".into());
    let req = request("s2", &[&["SET", "k", "v"]]);
    let decoded = decode_commands(&req.commands).unwrap();
    assert_eq!(
        execute_on_server(&env.state, &alice, &prod, None, &req, &decoded)
            .await
            .unwrap_err(),
        ApiError::ConfirmationRequired {
            kind: "danger.write_locked".into(),
            strictness: "type_name",
        }
    );
    let mut wrong = req.clone();
    wrong.confirm = Some("staging".into());
    assert!(matches!(
        execute_on_server(&env.state, &alice, &prod, None, &wrong, &decoded).await,
        Err(ApiError::ConfirmationRequired { .. })
    ));
    let mut right = req.clone();
    right.confirm = Some("production".into());
    execute_on_server(&env.state, &alice, &prod, None, &right, &decoded)
        .await
        .unwrap();

    // Unlock route logic through the core helper.
    let unlocks = &env.state.unlocks;
    let not_locked = server("s3", "plain");
    assert_eq!(
        unlock_writes_for(unlocks, &alice, &not_locked, &UnlockWireRequest::default()).unwrap_err(),
        ApiError::BadRequest("this server's writes are not locked".into())
    );
    assert_eq!(
        unlock_writes_for(
            unlocks,
            &alice,
            &plain,
            &UnlockWireRequest {
                confirm: "   ".into()
            }
        )
        .unwrap_err(),
        ApiError::ConfirmationRequired {
            kind: "danger.write_locked".into(),
            strictness: "click",
        }
    );
    let unlocked = unlock_writes_for(
        unlocks,
        &alice,
        &plain,
        &UnlockWireRequest {
            confirm: "yes".into(),
        },
    )
    .unwrap();
    assert_eq!(unlocked.seconds, WRITE_UNLOCK_SECS);
    assert!(unlocks.active("alice", "s1"));
    // While unlocked, plain writes pass without confirmation.
    assert_eq!(
        execute_on_server(&env.state, &alice, &plain, None, &req, &decoded)
            .await
            .unwrap()
            .replies
            .len(),
        1
    );
    assert!(lock_writes_for(unlocks, &alice, "s1"));
    assert!(!unlocks.active("alice", "s1"));
    assert!(!lock_writes_for(unlocks, &alice, "s1"));

    assert_eq!(
        unlock_writes_for(
            unlocks,
            &alice,
            &prod,
            &UnlockWireRequest {
                confirm: "wrong".into()
            }
        )
        .unwrap_err(),
        ApiError::ConfirmationRequired {
            kind: "danger.write_locked".into(),
            strictness: "type_name",
        }
    );
    assert_eq!(
        unlock_writes_for(
            unlocks,
            &alice,
            &prod,
            &UnlockWireRequest {
                confirm: "production".into()
            }
        )
        .unwrap()
        .seconds,
        WRITE_UNLOCK_SECS
    );

    let reader = who("reader", BridgeRole::ReadOnly, None);
    assert_eq!(
        unlock_writes_for(
            unlocks,
            &reader,
            &plain,
            &UnlockWireRequest {
                confirm: "yes".into()
            }
        )
        .unwrap_err(),
        ApiError::Forbidden("this account is read-only".into())
    );
}

#[tokio::test]
async fn node_and_fanout_ordering_and_nodes_list() {
    let env = env(false);
    let s = server("s1", "plain");
    let alice = who("alice", BridgeRole::Full, None);
    *env.fake.masters.lock().unwrap() = vec![
        MasterNode {
            label: "a:1".into(),
            host: "a".into(),
            port: 1,
        },
        MasterNode {
            label: "b:2".into(),
            host: "b".into(),
            port: 2,
        },
    ];

    // Single node targeting.
    let mut req = request("s1", &[&["ECHO", "one"]]);
    req.node = Some("a:1".into());
    let decoded = decode_commands(&req.commands).unwrap();
    let response = execute_on_server(&env.state, &alice, &s, None, &req, &decoded)
        .await
        .unwrap();
    assert_eq!(response.nodes, vec!["a:1".to_string()]);
    assert_eq!(decode_reply(&response.replies[0]), b"$3\r\none\r\n");

    let mut unknown = req.clone();
    unknown.node = Some("gone:9".into());
    assert_eq!(
        execute_on_server(&env.state, &alice, &s, None, &unknown, &decoded)
            .await
            .unwrap_err(),
        ApiError::BadRequest("unknown node 'gone:9'".into())
    );

    // Fan-out aimed at nodes, replies in original command order.
    env.fake.commands.lock().unwrap().clear();
    let mut req = ExecWireRequest {
        server: "s1".into(),
        commands: vec![
            wire_command(&["ECHO", "one"]),
            wire_command(&["ECHO", "two"]),
        ],
        fanout: Some("masters".into()),
        fanout_nodes: vec!["b:2".into(), "a:1".into()],
        ..Default::default()
    };
    let decoded = decode_commands(&req.commands).unwrap();
    let response = execute_on_server(&env.state, &alice, &s, None, &req, &decoded)
        .await
        .unwrap();
    assert_eq!(response.nodes, vec!["b:2".to_string(), "a:1".to_string()]);
    assert_eq!(decode_reply(&response.replies[0]), b"$3\r\none\r\n");
    assert_eq!(decode_reply(&response.replies[1]), b"$3\r\ntwo\r\n");

    // Unknown labels are dropped, never guessed.
    env.fake.commands.lock().unwrap().clear();
    req.fanout_nodes = vec!["missing:1".into(), "b:2".into()];
    let response = execute_on_server(&env.state, &alice, &s, None, &req, &decoded)
        .await
        .unwrap();
    assert_eq!(response.nodes, vec!["b:2".to_string()]);
    assert_eq!(response.replies.len(), 1);
    assert_eq!(decode_reply(&response.replies[0]), b"$3\r\ntwo\r\n");
    assert_eq!(
        *env.fake.commands.lock().unwrap(),
        vec!["ECHO two".to_string()]
    );

    // All unknown labels -> nothing to fan out to.
    req.fanout_nodes = vec!["missing:1".into(), "gone:2".into()];
    assert_eq!(
        execute_on_server(&env.state, &alice, &s, None, &req, &decoded)
            .await
            .unwrap_err(),
        ApiError::BadRequest("no masters to fan out to".into())
    );

    // Mismatched fanout_nodes length.
    req.fanout_nodes = vec!["b:2".into()];
    assert_eq!(
        execute_on_server(&env.state, &alice, &s, None, &req, &decoded)
            .await
            .unwrap_err(),
        ApiError::BadRequest("fanout_nodes and commands must be the same length".into())
    );

    // Every master gets the first command when none is aimed.
    let req = ExecWireRequest {
        server: "s1".into(),
        commands: vec![wire_command(&["ECHO", "all"])],
        fanout: Some("masters".into()),
        ..Default::default()
    };
    let decoded = decode_commands(&req.commands).unwrap();
    let response = execute_on_server(&env.state, &alice, &s, None, &req, &decoded)
        .await
        .unwrap();
    assert_eq!(response.nodes, vec!["a:1".to_string(), "b:2".to_string()]);
    assert_eq!(response.replies.len(), 2);

    // Fan-out refuses pipeline framing.
    let req = ExecWireRequest {
        server: "s1".into(),
        commands: vec![wire_command(&["ECHO", "all"])],
        fanout: Some("masters".into()),
        pipeline: Some(PipelineSpec {
            offset: 0,
            count: 1,
            atomic: false,
        }),
        ..Default::default()
    };
    let decoded = decode_commands(&req.commands).unwrap();
    assert_eq!(
        execute_on_server(&env.state, &alice, &s, None, &req, &decoded)
            .await
            .unwrap_err(),
        ApiError::BadRequest("a fan-out cannot also be a pipeline".into())
    );

    // Single-node plus fan-out conflict.
    let mut req = request("s1", &[&["ECHO", "x"]]);
    req.node = Some("a:1".into());
    req.fanout = Some("masters".into());
    let decoded = decode_commands(&req.commands).unwrap();
    assert_eq!(
        execute_on_server(&env.state, &alice, &s, None, &req, &decoded)
            .await
            .unwrap_err(),
        ApiError::BadRequest("a single-node call cannot also fan out".into())
    );
}

#[tokio::test]
async fn session_flow_and_connection_state_guard() {
    let env = env(false);
    let s = server("s1", "plain");
    let alice = who("alice", BridgeRole::Full, None);

    // Connection-state commands are refused on a shared connection.
    let req = request("s1", &[&["SELECT", "1"]]);
    let decoded = decode_commands(&req.commands).unwrap();
    let error = execute_on_server(&env.state, &alice, &s, None, &req, &decoded)
        .await
        .unwrap_err();
    assert!(matches!(error, ApiError::BadRequest(m)
            if m == "SELECT changes or holds the connection it runs on, which other callers share; open a session for it"));

    // A session pins a dedicated connection and allows it.
    let conn = env.state.backend.connect("s1", 0).await.unwrap();
    let token = env
        .state
        .sessions
        .open("alice", "s1", 0, conn)
        .await
        .unwrap();
    let mut req = request("s1", &[&["SELECT", "1"]]);
    req.session = Some(token.clone());
    let decoded = decode_commands(&req.commands).unwrap();
    execute_on_server(&env.state, &alice, &s, None, &req, &decoded)
        .await
        .unwrap();

    // Session pipeline (atomic) through the pinned connection.
    let req = ExecWireRequest {
        server: "s1".into(),
        commands: vec![
            wire_command(&["SET", "k", "v"]),
            wire_command(&["GET", "k"]),
        ],
        pipeline: Some(PipelineSpec {
            offset: 3,
            count: 1,
            atomic: true,
        }),
        session: Some(token.clone()),
        ..Default::default()
    };
    let decoded = decode_commands(&req.commands).unwrap();
    let response = execute_on_server(&env.state, &alice, &s, None, &req, &decoded)
        .await
        .unwrap();
    assert_eq!(response.replies.len(), 1);
    assert_eq!(
        decode_reply(&response.replies[0]),
        b"*2\r\n+OK\r\n$1\r\nk\r\n"
    );

    // Unknown / mismatched session token.
    let mut req = request("s1", &[&["ECHO", "x"]]);
    req.session = Some("not-a-token".into());
    let decoded = decode_commands(&req.commands).unwrap();
    assert_eq!(
        execute_on_server(&env.state, &alice, &s, None, &req, &decoded)
            .await
            .unwrap_err(),
        ApiError::BadRequest("unknown or mismatched session".into())
    );
    let mut wrong_db = req.clone();
    wrong_db.session = Some(token.clone());
    wrong_db.db = 4;
    assert_eq!(
        execute_on_server(&env.state, &alice, &s, None, &wrong_db, &decoded)
            .await
            .unwrap_err(),
        ApiError::BadRequest("unknown or mismatched session".into())
    );

    // A fan-out ignores sessions and still refuses connection-state commands.
    let mut req = request("s1", &[&["SELECT", "1"]]);
    req.session = Some(token.clone());
    req.fanout = Some("masters".into());
    let decoded = decode_commands(&req.commands).unwrap();
    assert!(matches!(
        execute_on_server(&env.state, &alice, &s, None, &req, &decoded).await,
        Err(ApiError::BadRequest(m)) if m.starts_with("SELECT changes or holds")
    ));

    // Closing the session makes it unknown.
    assert!(close_session_for(&env.state, &alice, &token).await);
    assert!(!close_session_for(&env.state, &alice, &token).await);
    let req = request("s1", &[&["ECHO", "x"]]);
    let decoded = decode_commands(&req.commands).unwrap();
    let mut with_token = req.clone();
    with_token.session = Some(token);
    assert_eq!(
        execute_on_server(&env.state, &alice, &s, None, &with_token, &decoded)
            .await
            .unwrap_err(),
        ApiError::BadRequest("unknown or mismatched session".into())
    );
}

#[tokio::test]
async fn upstream_errors_and_unknown_server() {
    let env = env(false);
    let s = server("s1", "plain");
    let alice = who("alice", BridgeRole::Full, None);
    let req = request("s1", &[&["PING"]]);
    let decoded = decode_commands(&req.commands).unwrap();

    *env.fake.fail_exec.lock().unwrap() = Some("connection lost".into());
    assert_eq!(
        execute_on_server(&env.state, &alice, &s, None, &req, &decoded)
            .await
            .unwrap_err(),
        ApiError::Upstream("connection lost".into())
    );
    *env.fake.fail_exec.lock().unwrap() = None;
    *env.fake.fail_connect.lock().unwrap() = Some("cannot dial".into());
    assert_eq!(
        execute_on_server(&env.state, &alice, &s, None, &req, &decoded)
            .await
            .unwrap_err(),
        ApiError::Upstream("cannot dial".into())
    );
    *env.fake.fail_connect.lock().unwrap() = None;

    // The stub registry has no servers yet; unknown and invisible both look
    // like UnknownServer.
    assert_eq!(
        execute_decoded(&env.state, &alice, &req, &decoded)
            .await
            .unwrap_err(),
        ApiError::UnknownServer("no server 's1'".into())
    );

    // Session open/close route helper resolves visible servers too.
    let open_req = SessionWireRequest {
        server: "s1".into(),
        db: 0,
    };
    assert_eq!(
        open_session_for(&env.state, &alice, &open_req)
            .await
            .unwrap_err(),
        ApiError::UnknownServer("no server 's1'".into())
    );
    let _ = (
        Sessions::new(),
        SessionRunError::Unknown,
        Verdict::Allow,
        ConfirmStrictness::Click,
    );
}

//! Golden fixtures pinning the zedis-bridge 0.20.0 wire contract (#73).

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use redis_web_bridge::wire::*;
use std::path::PathBuf;

fn fixture(name: &str) -> serde_json::Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap()
}

#[test]
fn exec_request_fixture_round_trips() {
    let value = fixture("exec_request.json");
    let req: ExecWireRequest = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(req.server, "s1");
    assert_eq!(req.db, 2);
    assert_eq!(req.commands.len(), 1);
    assert_eq!(req.desc, vec!["SET k v".to_string()]);
    assert_eq!(
        req.pipeline,
        Some(PipelineSpec {
            offset: 0,
            count: 1,
            atomic: false
        })
    );
    assert!(req.session.is_none());
    assert!(req.confirm.is_none());

    let back = serde_json::to_value(&req).unwrap();
    assert_eq!(back, value);
}

#[test]
fn exec_response_fixture_decodes_base64_resp_reply() {
    let response: ExecWireResponse = serde_json::from_value(fixture("exec_response.json")).unwrap();
    assert_eq!(response.replies.len(), 1);
    let bytes = B64.decode(&response.replies[0]).unwrap();
    assert_eq!(bytes, b"+OK\r\n");
    assert_eq!(response.nodes, vec!["127.0.0.1:6379".to_string()]);
}

#[test]
fn session_and_unlock_fixtures_round_trip() {
    let open: SessionWireRequest = serde_json::from_value(fixture("session_request.json")).unwrap();
    assert_eq!(open.server, "s1");
    assert_eq!(open.db, 0);

    let reply: SessionWireResponse =
        serde_json::from_value(fixture("session_response.json")).unwrap();
    assert_eq!(reply.session, "tok-123");

    let unlock: UnlockWireRequest = serde_json::from_value(fixture("unlock_request.json")).unwrap();
    assert_eq!(unlock.confirm, "production");
    let unlock_reply: UnlockWireResponse =
        serde_json::from_value(fixture("unlock_response.json")).unwrap();
    assert_eq!(unlock_reply.seconds, 900);
}

#[test]
fn error_body_fixture_carries_confirmation_details() {
    let body: ErrorWireBody = serde_json::from_value(fixture("error_confirmation.json")).unwrap();
    assert_eq!(body.error, "confirmation_required");
    assert_eq!(body.kind.as_deref(), Some("danger.flushall"));
    assert_eq!(body.strictness.as_deref(), Some("type_name"));

    let plain: ErrorWireBody = serde_json::from_value(fixture("error_unauthorized.json")).unwrap();
    assert_eq!(plain.error, "unauthorized");
    assert_eq!(plain.message, "");
    assert!(plain.kind.is_none());
    assert!(plain.strictness.is_none());
}

#[test]
fn account_fixtures_round_trip() {
    let account: BridgeAccount = serde_json::from_value(fixture("account.json")).unwrap();
    assert_eq!(account.name, "alice");
    assert_eq!(account.role, BridgeRole::Admin);
    assert!(account.has_password);
    assert_eq!(account.servers, Some(vec!["prod-*:ro".to_string()]));
    assert_eq!(account.tokens[0].name, "ci");

    let change: BridgeAccountChange =
        serde_json::from_value(fixture("account_change.json")).unwrap();
    assert_eq!(change.role, Some(BridgeRole::ReadOnly));
    assert_eq!(change.servers, Some(Some(vec!["staging".to_string()])));
}

#[test]
fn invite_fixture_round_trips_tagged_kind() {
    let invite: BridgeNewInvite = serde_json::from_value(fixture("new_invite.json")).unwrap();
    assert_eq!(invite.code, "inv-code");
    assert_eq!(
        invite.invite.kind,
        BridgeInviteKind::Register {
            role: BridgeRole::Full,
            servers: Some(vec!["staging".to_string()]),
            proxy: false
        }
    );
    let back = serde_json::to_value(&invite).unwrap();
    assert_eq!(back["kind"], "register");
    assert_eq!(back["role"], "full");
}

#[test]
fn request_payload_fixtures_deserialize() {
    let setup: SetupRequest = serde_json::from_value(fixture("setup_request.json")).unwrap();
    assert_eq!(setup.token, "setup-token");
    assert_eq!(setup.name, "admin");
    assert!(!setup.remember);

    let password: PasswordWireRequest = serde_json::from_value(serde_json::json!({
        "current": "old",
        "new": "new-password"
    }))
    .unwrap();
    assert_eq!(password.new_password, "new-password");
    assert_eq!(
        serde_json::to_value(&password).unwrap()["new"],
        "new-password"
    );
}

//! Integration tests for accounts, auth, rules, tokens, setup and admin APIs.

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::Router;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use http_body_util::BodyExt;
use redis_web_bridge::auth::SignupPolicy;
use redis_web_bridge::layout::ConfigDir;
use redis_web_bridge::state::BridgeOptions;
use redis_web_bridge::wire::BridgeRole;
use redis_web_bridge::{router, AppState};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

const PEER: &str = "127.0.0.1:40000";

struct TestApp {
    _dir: TempDir,
    state: Arc<AppState>,
    app: Router,
}

fn test_app_with(opts: BridgeOptions) -> TestApp {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(AppState::open(ConfigDir::at(dir.path()), opts).unwrap());
    let app = router(state.clone());
    TestApp {
        _dir: dir,
        state,
        app,
    }
}

fn test_app() -> TestApp {
    test_app_with(BridgeOptions {
        insecure_cookie: true,
        ..Default::default()
    })
}

async fn call(
    app: &Router,
    method: Method,
    uri: &str,
    body: Option<Value>,
    headers: &[(&str, &str)],
    peer: &str,
) -> (StatusCode, HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request_body = match body {
        Some(value) => {
            builder = builder.header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let mut req = builder.body(request_body).unwrap();
    let addr: SocketAddr = peer.parse().unwrap();
    req.extensions_mut().insert(ConnectInfo(addr));
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let response_headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, response_headers, value)
}

fn cookie_pair(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get("set-cookie")?.to_str().ok()?;
    let pair = raw.split(';').next()?.trim().to_string();
    if pair.ends_with('=') {
        None
    } else {
        Some(pair)
    }
}

fn cookie_header(headers: &HeaderMap) -> Option<Value> {
    let raw = headers.get("set-cookie")?.to_str().ok()?.to_string();
    Some(Value::String(raw))
}

async fn bootstrap_admin(t: &TestApp) -> String {
    let (status, _headers, body) = call(
        &t.app,
        Method::GET,
        "/v1/setup",
        None,
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["open"], true);
    let token = t.state.auth.active_setup_token().unwrap();
    let (status, headers, body) = call(
        &t.app,
        Method::POST,
        "/v1/setup",
        Some(json!({
            "token": token,
            "name": "admin",
            "password": "password123",
            "remember": false
        })),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["name"], "admin");
    assert_eq!(body["role"], "admin");
    let cookie = cookie_pair(&headers).expect("setup sets a cookie");
    assert!(cookie.starts_with("zedis_session="));
    cookie
}

#[tokio::test]
async fn setup_flow_is_single_use_and_admin_routes_are_gated() {
    let t = test_app();

    let (status, _, body) = call(&t.app, Method::GET, "/v1/setup", None, &[], PEER).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"open": true, "signup": false}));

    let token = t.state.auth.active_setup_token().unwrap();
    let (status, _, body) = call(
        &t.app,
        Method::POST,
        "/v1/setup",
        Some(json!({"token": "not-the-token", "name": "admin", "password": "password123"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["message"], "that is not the setup token");

    let (status, headers, body) = call(
        &t.app,
        Method::POST,
        "/v1/setup",
        Some(json!({"token": token, "name": "admin", "password": "password123"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["name"], "admin");
    assert_eq!(body["role"], "admin");
    assert_eq!(body["has_password"], true);
    // Password hash never reaches API payloads.
    let text = body.to_string();
    assert!(!text.contains("argon2"));
    assert!(!text.contains("password_hash"));
    let set_cookie = headers.get("set-cookie").unwrap().to_str().unwrap().to_string();
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Lax"));
    assert!(set_cookie.contains("Path=/"));
    assert!(set_cookie.contains("Max-Age=28800"));
    assert!(!set_cookie.contains("Secure"));
    let admin_cookie = cookie_pair(&headers).unwrap();

    // Setup is now closed and the token is single-use.
    let (_, _, body) = call(&t.app, Method::GET, "/v1/setup", None, &[], PEER).await;
    assert_eq!(body["open"], false);
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/setup",
        Some(json!({"token": token, "name": "evil", "password": "password123"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Admin routes work with the admin cookie.
    let cookie = &admin_cookie;
    let (status, _, body) = call(
        &t.app,
        Method::GET,
        "/v1/admin/accounts",
        None,
        &[("cookie", cookie.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let accounts = body.as_array().unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0]["name"], "admin");
    assert!(accounts[0].get("password_hash").is_none());

    // Unauthenticated admin route is 401.
    let (status, _, _) = call(&t.app, Method::GET, "/v1/admin/accounts", None, &[], PEER).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Create a non-admin via invite and check it gets 403 on admin routes.
    let (status, _, invite) = call(
        &t.app,
        Method::POST,
        "/v1/admin/invites",
        Some(json!({"role": "full"})),
        &[("cookie", cookie.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let code = invite["code"].as_str().unwrap();
    let (status, headers, _) = call(
        &t.app,
        Method::POST,
        "/v1/register",
        Some(json!({"code": code, "name": "alice", "password": "password123"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let alice_cookie = cookie_pair(&headers).unwrap();
    let (status, _, body) = call(
        &t.app,
        Method::GET,
        "/v1/admin/accounts",
        None,
        &[("cookie", alice_cookie.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "forbidden");
}

#[tokio::test]
async fn login_logout_basic_and_bearer_token_flows() {
    let t = test_app();
    let admin_cookie = bootstrap_admin(&t).await;

    // Login with password -> cookie.
    let (status, headers, body) = call(
        &t.app,
        Method::POST,
        "/v1/login",
        Some(json!({"username": "admin", "password": "password123", "remember": true})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["name"], "admin");
    let set_cookie = headers.get("set-cookie").unwrap().to_str().unwrap().to_string();
    assert!(set_cookie.contains("Max-Age=2592000"));
    let login_cookie = cookie_pair(&headers).unwrap();
    let (status, _, body) = call(
        &t.app,
        Method::GET,
        "/v1/account",
        None,
        &[("cookie", login_cookie.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "admin");
    assert_eq!(body["proxy"], false);

    // Logout clears the session.
    let (status, headers, _) = call(
        &t.app,
        Method::POST,
        "/v1/logout",
        None,
        &[("cookie", login_cookie.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let cleared = headers.get("set-cookie").unwrap().to_str().unwrap();
    assert!(cleared.contains("Max-Age=0"));
    let (status, _, _) = call(
        &t.app,
        Method::GET,
        "/v1/account",
        None,
        &[("cookie", login_cookie.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Unknown user and wrong password both 401.
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/login",
        Some(json!({"username": "nobody", "password": "password123"})),
        &[],
        "127.0.0.2:40000",
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/login",
        Some(json!({"username": "admin", "password": "wrong"})),
        &[],
        "127.0.0.2:40000",
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // HTTP Basic.
    let basic = B64.encode("admin:password123");
    let auth_value = format!("Basic {basic}");
    let (status, _, body) = call(
        &t.app,
        Method::GET,
        "/v1/account",
        None,
        &[("authorization", auth_value.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "admin");
    let bad = B64.encode("admin:wrong");
    let bad_value = format!("Basic {bad}");
    let (status, _, _) = call(
        &t.app,
        Method::GET,
        "/v1/account",
        None,
        &[("authorization", bad_value.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Bearer token issue, use, duplicate conflict, revoke.
    let (status, _, body) = call(
        &t.app,
        Method::POST,
        "/v1/account/tokens",
        Some(json!({"name": "ci", "expires": "30d"})),
        &[("cookie", admin_cookie.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let token = body["token"].as_str().unwrap().to_string();
    let bearer = format!("Bearer {token}");
    let (status, _, body) = call(
        &t.app,
        Method::GET,
        "/v1/account",
        None,
        &[("authorization", bearer.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "admin");
    assert_eq!(body["tokens"][0]["name"], "ci");

    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/account/tokens",
        Some(json!({"name": "ci"})),
        &[("cookie", admin_cookie.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, _, _) = call(
        &t.app,
        Method::DELETE,
        "/v1/account/tokens/ci",
        None,
        &[("cookie", admin_cookie.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(
        &t.app,
        Method::GET,
        "/v1/account",
        None,
        &[("authorization", bearer.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Admin issues a token for a named account; absolute expiry in the past fails.
    let (status, _, body) = call(
        &t.app,
        Method::POST,
        "/v1/admin/accounts/admin/tokens",
        Some(json!({"name": "script", "expires": "24h"})),
        &[("cookie", admin_cookie.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let script_token = body["token"].as_str().unwrap().to_string();
    let script_bearer = format!("Bearer {script_token}");
    let (status, _, _) = call(
        &t.app,
        Method::GET,
        "/v1/account",
        None,
        &[("authorization", script_bearer.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, body) = call(
        &t.app,
        Method::POST,
        "/v1/admin/accounts/admin/tokens",
        Some(json!({"name": "expired", "expires": "1000"})),
        &[("cookie", admin_cookie.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let expired_bearer = format!("Bearer {}", body["token"].as_str().unwrap());
    let (status, _, _) = call(
        &t.app,
        Method::GET,
        "/v1/account",
        None,
        &[("authorization", expired_bearer.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _, _) = call(
        &t.app,
        Method::DELETE,
        "/v1/admin/accounts/admin/tokens/script",
        None,
        &[("cookie", admin_cookie.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(
        &t.app,
        Method::GET,
        "/v1/account",
        None,
        &[("authorization", script_bearer.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn login_throttle_blocks_after_five_failures() {
    let t = test_app();
    let _ = bootstrap_admin(&t).await;
    let peer = "10.9.8.7:50000";
    for _ in 0..5 {
        let (status, _, _) = call(
            &t.app,
            Method::POST,
            "/v1/login",
            Some(json!({"username": "admin", "password": "wrong"})),
            &[],
            peer,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let (status, _, body) = call(
        &t.app,
        Method::POST,
        "/v1/login",
        Some(json!({"username": "admin", "password": "password123"})),
        &[],
        peer,
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"], "too_many_attempts");

    // Another peer is unaffected.
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/login",
        Some(json!({"username": "admin", "password": "password123"})),
        &[],
        "10.9.8.8:50000",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn disabled_and_locked_accounts_are_refused() {
    let t = test_app();
    let admin_cookie = bootstrap_admin(&t).await;
    let (_, _, invite) = call(
        &t.app,
        Method::POST,
        "/v1/admin/invites",
        Some(json!({"role": "full"})),
        &[("cookie", admin_cookie.as_str())],
        PEER,
    )
    .await;
    let code = invite["code"].as_str().unwrap();
    let (_, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/register",
        Some(json!({"code": code, "name": "alice", "password": "password123"})),
        &[],
        PEER,
    )
    .await;
    let (status, _, _) = call(
        &t.app,
        Method::PATCH,
        "/v1/admin/accounts/alice",
        Some(json!({"disabled": true})),
        &[("cookie", admin_cookie.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/login",
        Some(json!({"username": "alice", "password": "password123"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _, _) = call(
        &t.app,
        Method::PATCH,
        "/v1/admin/accounts/alice",
        Some(json!({"disabled": false, "locked": true})),
        &[("cookie", admin_cookie.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let basic = B64.encode("alice:password123");
    let auth_value = format!("Basic {basic}");
    let (status, _, _) = call(
        &t.app,
        Method::GET,
        "/v1/account",
        None,
        &[("authorization", auth_value.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn invites_register_reset_and_rules_validation() {
    let t = test_app();
    let admin_cookie = bootstrap_admin(&t).await;
    let admin = [("cookie", admin_cookie.as_str())];

    // Bad rules rejected at invite creation.
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/admin/invites",
        Some(json!({"role": "full", "servers": [""]})),
        &admin,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _, invite) = call(
        &t.app,
        Method::POST,
        "/v1/admin/invites",
        Some(json!({"role": "full", "servers": ["prod-*", "staging:ro"], "days": 7})),
        &admin,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(invite["kind"], "register");
    assert_eq!(invite["role"], "full");
    let code = invite["code"].as_str().unwrap().to_string();
    let invite_id = invite["id"].as_str().unwrap().to_string();

    // List never exposes codes.
    let (status, _, list) = call(
        &t.app,
        Method::GET,
        "/v1/admin/invites",
        None,
        &admin,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert!(list[0].get("code").is_none());
    assert_eq!(list[0]["id"], invite_id.as_str());

    // Public invitation info.
    let (status, _, info) = call(
        &t.app,
        Method::POST,
        "/v1/invitation",
        Some(json!({"code": code})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(info["id"], invite_id.as_str());
    assert_eq!(info["kind"], "register");
    assert_eq!(info["servers"], json!(["prod-*", "staging:ro"]));
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/invitation",
        Some(json!({"code": "bogus"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Weak password rejected and does not consume the invite.
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/register",
        Some(json!({"code": code, "name": "alice", "password": "short"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, headers, body) = call(
        &t.app,
        Method::POST,
        "/v1/register",
        Some(json!({"code": code, "name": "alice", "password": "password123"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["name"], "alice");
    assert_eq!(body["role"], "full");
    assert_eq!(body["servers"], json!(["prod-*", "staging:ro"]));
    let alice_cookie = cookie_pair(&headers).unwrap();

    // Single-use.
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/register",
        Some(json!({"code": code, "name": "bob", "password": "password123"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Login as alice works.
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/login",
        Some(json!({"username": "alice", "password": "password123"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Revoke an invite.
    let (_, _, second) = call(
        &t.app,
        Method::POST,
        "/v1/admin/invites",
        Some(json!({"role": "read_only"})),
        &admin,
        PEER,
    )
    .await;
    let second_id = second["id"].as_str().unwrap();
    let second_code = second["code"].as_str().unwrap();
    let (status, _, _) = call(
        &t.app,
        Method::DELETE,
        &format!("/v1/admin/invites/{second_id}"),
        None,
        &admin,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/invitation",
        Some(json!({"code": second_code})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Reset invitation changes password and invalidates the old session.
    let (status, _, reset) = call(
        &t.app,
        Method::POST,
        "/v1/admin/accounts/alice/reset",
        Some(json!({})),
        &admin,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reset["kind"], "reset");
    assert_eq!(reset["account"], "alice");
    let reset_code = reset["code"].as_str().unwrap();
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/register",
        Some(json!({"code": reset_code, "password": "newpassword1"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call(
        &t.app,
        Method::GET,
        "/v1/account",
        None,
        &[("cookie", alice_cookie.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/login",
        Some(json!({"username": "alice", "password": "password123"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/login",
        Some(json!({"username": "alice", "password": "newpassword1"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn signup_approval_and_rejection_flows() {
    let t = test_app_with(BridgeOptions {
        insecure_cookie: true,
        signup: SignupPolicy::Approval,
        ..Default::default()
    });
    let admin_cookie = bootstrap_admin(&t).await;
    let admin = [("cookie", admin_cookie.as_str())];

    let (status, _, pending) = call(
        &t.app,
        Method::POST,
        "/v1/signup",
        Some(json!({"name": "bob", "password": "password123", "note": "please"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {pending}");
    assert_eq!(pending["name"], "bob");
    assert_eq!(pending["note"], "please");
    let id = pending["id"].as_str().unwrap().to_string();

    // Not created yet.
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/login",
        Some(json!({"username": "bob", "password": "password123"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _, list) = call(
        &t.app,
        Method::GET,
        "/v1/admin/signups",
        None,
        &admin,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["name"], "bob");

    let (status, _, created) = call(
        &t.app,
        Method::POST,
        &format!("/v1/admin/signups/{id}/approve"),
        Some(json!({"role": "read_only", "servers": ["prod-*:ro"]})),
        &admin,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {created}");
    assert_eq!(created["name"], "bob");
    assert_eq!(created["role"], "read_only");
    assert_eq!(created["servers"], json!(["prod-*:ro"]));
    assert_eq!(created["has_password"], true);
    assert!(!created.to_string().contains("argon2"));

    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/login",
        Some(json!({"username": "bob", "password": "password123"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Reject path.
    let (status, _, pending) = call(
        &t.app,
        Method::POST,
        "/v1/signup",
        Some(json!({"name": "carol", "password": "password123"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let carol_id = pending["id"].as_str().unwrap().to_string();
    let (status, _, _) = call(
        &t.app,
        Method::DELETE,
        &format!("/v1/admin/signups/{carol_id}"),
        None,
        &admin,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/login",
        Some(json!({"username": "carol", "password": "password123"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (_, _, list) = call(
        &t.app,
        Method::GET,
        "/v1/admin/signups",
        None,
        &admin,
        PEER,
    )
    .await;
    assert_eq!(list.as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn signup_off_and_open_policies() {
    let off = test_app();
    let (status, _, _) = call(
        &off.app,
        Method::POST,
        "/v1/signup",
        Some(json!({"name": "bob", "password": "password123"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let open = test_app_with(BridgeOptions {
        insecure_cookie: true,
        signup: SignupPolicy::Open,
        ..Default::default()
    });
    let (status, headers, body) = call(
        &open.app,
        Method::POST,
        "/v1/signup",
        Some(json!({"name": "bob", "password": "password123"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["name"], "bob");
    assert_eq!(body["role"], "full");
    assert_eq!(body["signup"], true);
    let cookie = cookie_pair(&headers).unwrap();
    let (status, _, body) = call(
        &open.app,
        Method::GET,
        "/v1/account",
        None,
        &[("cookie", cookie.as_str())],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "bob");
}

#[tokio::test]
async fn password_change_and_last_admin_protection() {
    let t = test_app();
    let admin_cookie = bootstrap_admin(&t).await;
    let admin = [("cookie", admin_cookie.as_str())];

    // Wrong current password.
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/account/password",
        Some(json!({"current": "wrong", "new": "newpassword1"})),
        &admin,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Weak new password.
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/account/password",
        Some(json!({"current": "password123", "new": "short"})),
        &admin,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/account/password",
        Some(json!({"current": "password123", "new": "newpassword1"})),
        &admin,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    // Existing cookie was invalidated.
    let (status, _, _) = call(
        &t.app,
        Method::GET,
        "/v1/account",
        None,
        &admin,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/login",
        Some(json!({"username": "admin", "password": "password123"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, headers, _) = call(
        &t.app,
        Method::POST,
        "/v1/login",
        Some(json!({"username": "admin", "password": "newpassword1"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let admin_cookie = cookie_pair(&headers).unwrap();
    let admin = [("cookie", admin_cookie.as_str())];

    // Last admin cannot be demoted, disabled or deleted.
    for (body, _) in [
        (json!({"role": "full"}), ()),
        (json!({"disabled": true}), ()),
        (json!({"locked": true}), ()),
    ] {
        let (status, _, _) = call(
            &t.app,
            Method::PATCH,
            "/v1/admin/accounts/admin",
            Some(body),
            &admin,
            PEER,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }
    let (status, _, _) = call(
        &t.app,
        Method::DELETE,
        "/v1/admin/accounts/admin",
        None,
        &admin,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Bad rules on account update rejected.
    let (status, _, _) = call(
        &t.app,
        Method::PATCH,
        "/v1/admin/accounts/admin",
        Some(json!({"servers": [":ro"]})),
        &admin,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Add a second admin through an invite.
    let (_, _, invite) = call(
        &t.app,
        Method::POST,
        "/v1/admin/invites",
        Some(json!({"role": "admin"})),
        &admin,
        PEER,
    )
    .await;
    let code = invite["code"].as_str().unwrap();
    let (status, headers, _) = call(
        &t.app,
        Method::POST,
        "/v1/register",
        Some(json!({"code": code, "name": "admin2", "password": "password123"})),
        &[],
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let admin2_cookie = cookie_pair(&headers).unwrap();
    let admin2 = [("cookie", admin2_cookie.as_str())];

    // Now admin can be demoted/disabled.
    let (status, _, body) = call(
        &t.app,
        Method::PATCH,
        "/v1/admin/accounts/admin",
        Some(json!({"role": "full"})),
        &admin,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["role"], "full");

    // double-option servers semantics.
    let (status, _, body) = call(
        &t.app,
        Method::PATCH,
        "/v1/admin/accounts/admin",
        Some(json!({"servers": ["staging"]})),
        &admin2,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["servers"], json!(["staging"]));
    let (status, _, body) = call(
        &t.app,
        Method::PATCH,
        "/v1/admin/accounts/admin",
        Some(json!({"servers": null})),
        &admin2,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["servers"], Value::Null);

    // admin2 is now the last enabled admin.
    let (status, _, _) = call(
        &t.app,
        Method::PATCH,
        "/v1/admin/accounts/admin2",
        Some(json!({"disabled": true})),
        &admin2,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Owned/orphans endpoints.
    let (status, _, body) = call(
        &t.app,
        Method::GET,
        "/v1/admin/accounts/admin/owned",
        None,
        &admin2,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"servers": [], "scripts": []}));
    let (status, _, body) = call(
        &t.app,
        Method::GET,
        "/v1/admin/orphans",
        None,
        &admin2,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!([]));
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/admin/orphans/admin",
        None,
        &admin2,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Delete account with optional handover body accepted.
    let (status, _, _) = call(
        &t.app,
        Method::DELETE,
        "/v1/admin/accounts/admin",
        None,
        &admin2,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(
        &t.app,
        Method::DELETE,
        "/v1/admin/accounts/admin2",
        Some(json!({"action": "delete"})),
        &admin2,
        PEER,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn trusted_proxy_identity_and_audit_lines() {
    let t = test_app_with(BridgeOptions {
        insecure_cookie: true,
        audit_log: true,
        trusted_header: Some("X-Forwarded-User".to_string()),
        trusted_proxy: Some(vec!["10.0.0.0/8".to_string()]),
        ..Default::default()
    });
    let _admin_cookie = bootstrap_admin(&t).await;
    t.state
        .accounts
        .create("alice", Some("password123"), BridgeRole::Full, None)
        .unwrap();

    // Trusted peer: header authenticates existing account.
    let (status, _, body) = call(
        &t.app,
        Method::GET,
        "/v1/account",
        None,
        &[("x-forwarded-user", "alice")],
        "10.1.2.3:40000",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "alice");
    assert_eq!(body["proxy"], true);

    // Untrusted peer: header ignored, no other credentials -> 401.
    let (status, _, _) = call(
        &t.app,
        Method::GET,
        "/v1/account",
        None,
        &[("x-forwarded-user", "alice")],
        "192.168.1.9:40000",
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Trusted peer asserting unknown account -> 403.
    let (status, _, body) = call(
        &t.app,
        Method::GET,
        "/v1/account",
        None,
        &[("x-forwarded-user", "nobody")],
        "10.1.2.3:40000",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "forbidden");

    // Audit file has setup, refused and no_account lines.
    let audit = std::fs::read_to_string(t.state.dir.audit_path()).unwrap();
    let events: Vec<Value> = audit
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(events.iter().any(|e| e["event"] == "setup_completed"));
    assert!(events
        .iter()
        .any(|e| e["event"] == "no_account" && e["account"] == "nobody"));
    assert!(events.iter().any(|e| e["event"] == "refused"));

    // Login and failed login audit lines.
    let before = events.len();
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/login",
        Some(json!({"username": "alice", "password": "password123"})),
        &[],
        "10.1.2.3:40000",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call(
        &t.app,
        Method::POST,
        "/v1/login",
        Some(json!({"username": "alice", "password": "wrong"})),
        &[],
        "10.1.2.3:40000",
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let audit = std::fs::read_to_string(t.state.dir.audit_path()).unwrap();
    let events: Vec<Value> = audit
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(events.len() >= before + 2);
    assert!(events
        .iter()
        .any(|e| e["event"] == "login" && e["account"] == "alice"));
    assert!(events
        .iter()
        .any(|e| e["event"] == "login_failed" && e["account"] == "alice"));
}

#[test]
fn cookie_header_helper_in_scope() {
    // Sanity check that helper stays usable in tests.
    let mut headers = HeaderMap::new();
    headers.insert("set-cookie", "a=b; Path=/".parse().unwrap());
    assert!(cookie_header(&headers).is_some());
    assert_eq!(cookie_pair(&headers).as_deref(), Some("a=b"));
}

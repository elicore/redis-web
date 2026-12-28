//! Account, login, setup, invitation, signup and admin routes.

use crate::accounts::{
    now_secs, validate_account_name, validate_password, validate_rules, AccountRecord,
};
use crate::audit::AuditOrigin;
use crate::auth::{AuthAccount, AuthService, SignupPolicy};
use crate::error::ApiError;
use crate::state::AppState;
use crate::wire::{
    ApproveSignupWireRequest, BridgeAccount, BridgeAccountChange, BridgeInvite, BridgeInviteKind,
    BridgeNewInvite, BridgeOwnAccount, BridgeOwned, BridgeOrphans, BridgeRole, BridgeSignup,
    CodeRequest, CreateInviteWireRequest, IssueTokenWireRequest, IssueTokenWireResponse,
    PasswordWireRequest, RegisterRequest, ResetDaysWireRequest, SetupRequest, SignupRequest,
};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    #[serde(default, alias = "name")]
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    remember: bool,
}

fn peer_of(addr: &SocketAddr) -> IpAddr {
    addr.ip()
}

fn json_with_cookie<T: serde::Serialize>(value: T, cookie: Option<String>) -> Response {
    let mut headers = HeaderMap::new();
    if let Some(cookie) = cookie {
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            headers.insert(header::SET_COOKIE, value);
        }
    }
    (headers, Json(value)).into_response()
}

fn no_content_with_cookie(cookie: Option<String>) -> Response {
    let mut headers = HeaderMap::new();
    if let Some(cookie) = cookie {
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            headers.insert(header::SET_COOKIE, value);
        }
    }
    (StatusCode::NO_CONTENT, headers).into_response()
}

fn no_content() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

fn own_account_wire(
    state: &AppState,
    record: &AccountRecord,
    who: Option<&AuthAccount>,
) -> BridgeOwnAccount {
    BridgeOwnAccount {
        account: record.to_bridge(),
        proxy: who.is_some_and(|w| w.proxy),
        signup: state.auth.options().signup.is_enabled(),
    }
}

fn audit_origin(peer: IpAddr, headers: &HeaderMap, who: &AuthAccount) -> AuditOrigin {
    AuditOrigin::new(
        Some(peer),
        Some(AuthService::auth_method(headers, who)),
    )
}

/// Parses `IssueTokenWireRequest.expires`: unix seconds, or simple
/// `30d`/`24h`/`60m`/`30s` durations relative to now.
pub fn parse_token_expiry(input: Option<&str>) -> Result<Option<u64>, ApiError> {
    let Some(raw) = input.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let lower = raw.to_ascii_lowercase();
    if matches!(lower.as_str(), "never" | "none") {
        return Ok(None);
    }
    if raw.chars().all(|c| c.is_ascii_digit()) {
        let seconds: u64 = raw
            .parse()
            .map_err(|_| ApiError::BadRequest(format!("invalid token expiry '{raw}'")))?;
        return Ok(Some(seconds));
    }
    let (digits, unit) = raw.split_at(raw.len().saturating_sub(1));
    let count: u64 = digits
        .parse()
        .map_err(|_| ApiError::BadRequest(format!("invalid token expiry '{raw}'")))?;
    let unit_secs = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        _ => return Err(ApiError::BadRequest(format!("invalid token expiry '{raw}'"))),
    };
    Ok(Some(now_secs() + count.saturating_mul(unit_secs)))
}

// --- login / logout ----------------------------------------------------------

pub async fn login(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    Json(req): Json<LoginRequest>,
) -> Result<Response, ApiError> {
    let peer = peer_of(&peer_info);
    match state
        .auth
        .attempt_login(&req.username, &req.password, Some(peer))
        .await
    {
        Ok(record) => {
            let token = state.auth.create_login(&record.name, req.remember)?;
            state.audit.record(
                &record.name,
                &AuditOrigin::new(Some(peer), Some("cookie")),
                "login",
                json!({}),
            );
            let body = own_account_wire(&state, &record, None);
            let cookie = state.auth.login_cookie_header(&token, req.remember);
            Ok(json_with_cookie(body, Some(cookie)))
        }
        Err(error) => {
            state.audit.record(
                &req.username,
                &AuditOrigin::new(Some(peer), None),
                "login_failed",
                json!({ "error": error.describe() }),
            );
            Err(error)
        }
    }
}

pub async fn logout(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let peer = peer_of(&peer_info);
    if let Some(token) = state.auth.cookie_token(&headers) {
        let account = state
            .auth
            .authorize(&headers, Some(peer))
            .await
            .ok()
            .map(|who| who.name)
            .unwrap_or_default();
        state.auth.delete_login(&token);
        state.audit.record(
            &account,
            &AuditOrigin::new(Some(peer), Some("cookie")),
            "logout",
            json!({}),
        );
    }
    Ok(no_content_with_cookie(Some(state.auth.clear_cookie_header())))
}

// --- setup -------------------------------------------------------------------

pub async fn setup_state(State(state): State<Arc<AppState>>) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!({
        "open": state.auth.setup_is_open(),
        "signup": state.auth.options().signup.is_enabled(),
    })))
}

pub async fn setup(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    Json(req): Json<SetupRequest>,
) -> Result<Response, ApiError> {
    let peer = peer_of(&peer_info);
    if !state.auth.validate_setup_token(&req.token) {
        return Err(ApiError::Forbidden(
            "that is not the setup token".to_string(),
        ));
    }
    validate_account_name(&req.name)?;
    validate_password(&req.password)?;
    if let Some(existing) = state.accounts.get(&req.name) {
        if let Some(hash) = existing.password_hash.as_deref() {
            if !AuthService::verify_password_async(hash.to_string(), req.password.clone()).await {
                return Err(ApiError::Forbidden(
                    "password does not match the existing account".to_string(),
                ));
            }
        }
    }
    let hash = AuthService::hash_password_async(req.password.clone()).await?;
    let record = state.accounts.promote_to_admin(&req.name, hash)?;
    state.auth.consume_setup_token();
    let token = state.auth.create_login(&record.name, req.remember)?;
    state.audit.record(
        &record.name,
        &AuditOrigin::new(Some(peer), Some("cookie")),
        "setup_completed",
        json!({}),
    );
    let body = own_account_wire(&state, &record, None);
    let cookie = state.auth.login_cookie_header(&token, req.remember);
    Ok(json_with_cookie(body, Some(cookie)))
}

// --- invitations and registration --------------------------------------------

pub async fn invitation(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CodeRequest>,
) -> Result<Json<Value>, ApiError> {
    let invite = state.auth.peek_invite(&req.code)?;
    let mut value = serde_json::to_value(&invite)
        .map_err(|e| ApiError::Upstream(format!("cannot encode invitation: {e}")))?;
    if matches!(
        invite.kind,
        BridgeInviteKind::Register { proxy: true, .. }
    ) {
        if let Some(obj) = value.as_object_mut() {
            obj.insert("proxy_name".to_string(), Value::Null);
        }
    }
    Ok(Json(value))
}

pub async fn register(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    Json(req): Json<RegisterRequest>,
) -> Result<Response, ApiError> {
    let peer = peer_of(&peer_info);
    let invite = state.auth.peek_invite(&req.code)?;
    match &invite.kind {
        BridgeInviteKind::Register { .. } => {
            validate_account_name(&req.name)?;
            validate_password(&req.password)?;
            if state.accounts.exists(&req.name) {
                return Err(ApiError::Conflict(format!(
                    "account '{}' already exists",
                    req.name
                )));
            }
        }
        BridgeInviteKind::Reset { account } => {
            validate_password(&req.password)?;
            let Some(existing) = state.accounts.get(account) else {
                return Err(ApiError::NotFound(format!("no account named '{account}'")));
            };
            if existing.disabled {
                return Err(ApiError::Forbidden("account is disabled".to_string()));
            }
            if existing.locked {
                return Err(ApiError::Forbidden("account is locked".to_string()));
            }
        }
    }
    let invite = state.auth.consume_invite(&req.code)?;
    let record = match invite.kind.clone() {
        BridgeInviteKind::Register { role, servers, .. } => {
            let hash = AuthService::hash_password_async(req.password.clone()).await?;
            let record = state
                .accounts
                .create_with_hash(&req.name, Some(hash), role, servers)?;
            state.audit.record(
                &record.name,
                &AuditOrigin::new(Some(peer), Some("cookie")),
                "account_created",
                json!({ "invite": invite.id }),
            );
            record
        }
        BridgeInviteKind::Reset { account } => {
            let hash = AuthService::hash_password_async(req.password.clone()).await?;
            let record = state.accounts.set_password_hash(&account, Some(hash))?;
            state.auth.invalidate_account_sessions(&account);
            state.audit.record(
                &record.name,
                &AuditOrigin::new(Some(peer), Some("cookie")),
                "account_updated",
                json!({ "password_reset": true }),
            );
            record
        }
    };
    let token = state.auth.create_login(&record.name, req.remember)?;
    let body = own_account_wire(&state, &record, None);
    let cookie = state.auth.login_cookie_header(&token, req.remember);
    Ok(json_with_cookie(body, Some(cookie)))
}

// --- signup ------------------------------------------------------------------

pub async fn signup(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    Json(req): Json<SignupRequest>,
) -> Result<Response, ApiError> {
    let peer = peer_of(&peer_info);
    match state.auth.options().signup {
        SignupPolicy::Off => Err(ApiError::Forbidden("signups are not enabled".to_string())),
        SignupPolicy::Open => {
            validate_account_name(&req.name)?;
            validate_password(&req.password)?;
            if state.accounts.exists(&req.name) {
                return Err(ApiError::Conflict(format!(
                    "account '{}' already exists",
                    req.name
                )));
            }
            let hash = AuthService::hash_password_async(req.password.clone()).await?;
            let record = state.accounts.create_with_hash(
                &req.name,
                Some(hash),
                BridgeRole::Full,
                None,
            )?;
            state.audit.record(
                &record.name,
                &AuditOrigin::new(Some(peer), Some("cookie")),
                "account_created",
                json!({ "signup": "open" }),
            );
            let token = state.auth.create_login(&record.name, false)?;
            let body = own_account_wire(&state, &record, None);
            let cookie = state.auth.login_cookie_header(&token, false);
            Ok(json_with_cookie(body, Some(cookie)))
        }
        SignupPolicy::Approval => {
            validate_account_name(&req.name)?;
            validate_password(&req.password)?;
            let hash = AuthService::hash_password_async(req.password.clone()).await?;
            let now = now_secs();
            let signup = BridgeSignup {
                id: uuid::Uuid::new_v4().to_string(),
                name: req.name.clone(),
                note: req.note.clone(),
                peer: Some(peer.to_string()),
                requested_at: now,
                expires_at: 0,
                name_taken: state.accounts.exists(&req.name),
            };
            let signup = state.auth.add_signup(signup, hash)?;
            Ok(Json(signup).into_response())
        }
    }
}

// --- own account -------------------------------------------------------------

pub async fn own_account(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<BridgeOwnAccount>, ApiError> {
    let peer = peer_of(&peer_info);
    let who = state.auth.authorize(&headers, Some(peer)).await?;
    let Some(record) = state.accounts.get(&who.name) else {
        return Err(ApiError::Unauthorized);
    };
    Ok(Json(own_account_wire(&state, &record, Some(&who))))
}

pub async fn change_password(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<PasswordWireRequest>,
) -> Result<Response, ApiError> {
    let peer = peer_of(&peer_info);
    let who = state.auth.authorize(&headers, Some(peer)).await?;
    let Some(record) = state.accounts.get(&who.name) else {
        return Err(ApiError::Unauthorized);
    };
    let Some(hash) = record.password_hash.clone() else {
        return Err(ApiError::BadRequest(
            "account has no password to change".to_string(),
        ));
    };
    if !AuthService::verify_password_async(hash, req.current.clone()).await {
        return Err(ApiError::Forbidden(
            "current password is incorrect".to_string(),
        ));
    }
    validate_password(&req.new_password)?;
    let new_hash =
        AuthService::hash_password_async(req.new_password.clone()).await?;
    state
        .accounts
        .set_password_hash(&who.name, Some(new_hash))?;
    state.auth.invalidate_account_sessions(&who.name);
    state.audit.record(
        &who.name,
        &audit_origin(peer, &headers, &who),
        "account_updated",
        json!({ "password_changed": true }),
    );
    Ok(no_content())
}

// --- tokens ------------------------------------------------------------------

pub async fn issue_own_token(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<IssueTokenWireRequest>,
) -> Result<Json<IssueTokenWireResponse>, ApiError> {
    let peer = peer_of(&peer_info);
    let who = state.auth.authorize(&headers, Some(peer)).await?;
    let expires_at = parse_token_expiry(req.expires.as_deref())?;
    let (token, _record) =
        state
            .accounts
            .issue_token(&who.name, &req.name, expires_at)?;
    state.audit.record(
        &who.name,
        &audit_origin(peer, &headers, &who),
        "token_issued",
        json!({ "token": req.name }),
    );
    Ok(Json(IssueTokenWireResponse { token }))
}

pub async fn revoke_own_token(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Result<Response, ApiError> {
    let peer = peer_of(&peer_info);
    let who = state.auth.authorize(&headers, Some(peer)).await?;
    state.accounts.revoke_token(&who.name, &token)?;
    state.audit.record(
        &who.name,
        &audit_origin(peer, &headers, &who),
        "token_revoked",
        json!({ "token": token }),
    );
    Ok(no_content())
}

// --- admin accounts ----------------------------------------------------------

pub async fn list_accounts(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Vec<BridgeAccount>>, ApiError> {
    let peer = peer_of(&peer_info);
    let _admin = state.auth.authorize_admin(&headers, Some(peer)).await?;
    Ok(Json(
        state
            .accounts
            .list()
            .iter()
            .map(|record| record.to_bridge())
            .collect(),
    ))
}

pub async fn update_account(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(change): Json<BridgeAccountChange>,
) -> Result<Json<BridgeAccount>, ApiError> {
    let peer = peer_of(&peer_info);
    let admin = state.auth.authorize_admin(&headers, Some(peer)).await?;
    if let Some(Some(rules)) = &change.servers {
        validate_rules(rules)?;
    }
    let change_ref = &change;
    let updated = state.accounts.update(&name, |record| {
        if let Some(role) = change_ref.role {
            record.role = role;
        }
        if let Some(servers) = &change_ref.servers {
            record.servers = servers.clone();
        }
        if let Some(disabled) = change_ref.disabled {
            record.disabled = disabled;
        }
        if let Some(locked) = change_ref.locked {
            record.locked = locked;
        }
        Ok(())
    })?;
    if updated.disabled || updated.locked {
        state.auth.invalidate_account_sessions(&name);
    }
    state.audit.record(
        &name,
        &audit_origin(peer, &headers, &admin),
        "account_updated",
        json!({ "by": admin.name }),
    );
    Ok(Json(updated.to_bridge()))
}

pub async fn delete_account(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let peer = peer_of(&peer_info);
    let admin = state.auth.authorize_admin(&headers, Some(peer)).await?;
    if !body.is_empty() {
        // Handover request is accepted (and currently ignored: no owned items).
        let _: Option<crate::wire::HandoverWireRequest> =
            serde_json::from_slice(&body).ok();
    }
    state.accounts.delete(&name)?;
    state.auth.invalidate_account_sessions(&name);
    state.audit.record(
        &name,
        &audit_origin(peer, &headers, &admin),
        "account_deleted",
        json!({ "by": admin.name }),
    );
    Ok(no_content())
}

pub async fn owned_of(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Result<Json<BridgeOwned>, ApiError> {
    let peer = peer_of(&peer_info);
    let _admin = state.auth.authorize_admin(&headers, Some(peer)).await?;
    if !state.accounts.exists(&name) {
        return Err(ApiError::NotFound(format!("no account named '{name}'")));
    }
    Ok(Json(BridgeOwned::default()))
}

pub async fn list_orphans(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Vec<BridgeOrphans>>, ApiError> {
    let peer = peer_of(&peer_info);
    let _admin = state.auth.authorize_admin(&headers, Some(peer)).await?;
    Ok(Json(Vec::new()))
}

pub async fn settle_orphans(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    Path(_owner): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let peer = peer_of(&peer_info);
    let _admin = state.auth.authorize_admin(&headers, Some(peer)).await?;
    Ok(no_content())
}

pub async fn reset_link(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(req): Json<ResetDaysWireRequest>,
) -> Result<Json<BridgeNewInvite>, ApiError> {
    let peer = peer_of(&peer_info);
    let admin = state.auth.authorize_admin(&headers, Some(peer)).await?;
    if !state.accounts.exists(&name) {
        return Err(ApiError::NotFound(format!("no account named '{name}'")));
    }
    let days = req.days.unwrap_or(7);
    let invite = state.auth.create_invite(
        BridgeInviteKind::Reset {
            account: name.clone(),
        },
        days,
        &admin.name,
    )?;
    state.audit.record(
        &name,
        &audit_origin(peer, &headers, &admin),
        "invite_created",
        json!({ "invite": invite.invite.id, "kind": "reset", "by": admin.name }),
    );
    Ok(Json(invite))
}

pub async fn issue_token_for(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(req): Json<IssueTokenWireRequest>,
) -> Result<Json<IssueTokenWireResponse>, ApiError> {
    let peer = peer_of(&peer_info);
    let admin = state.auth.authorize_admin(&headers, Some(peer)).await?;
    let expires_at = parse_token_expiry(req.expires.as_deref())?;
    let (token, _record) = state.accounts.issue_token(&name, &req.name, expires_at)?;
    state.audit.record(
        &name,
        &audit_origin(peer, &headers, &admin),
        "token_issued",
        json!({ "token": req.name, "by": admin.name }),
    );
    Ok(Json(IssueTokenWireResponse { token }))
}

pub async fn revoke_token_of(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    Path((name, token)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let peer = peer_of(&peer_info);
    let admin = state.auth.authorize_admin(&headers, Some(peer)).await?;
    state.accounts.revoke_token(&name, &token)?;
    state.audit.record(
        &name,
        &audit_origin(peer, &headers, &admin),
        "token_revoked",
        json!({ "token": token, "by": admin.name }),
    );
    Ok(no_content())
}

// --- admin invites -----------------------------------------------------------

pub async fn list_invites(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Vec<BridgeInvite>>, ApiError> {
    let peer = peer_of(&peer_info);
    let _admin = state.auth.authorize_admin(&headers, Some(peer)).await?;
    Ok(Json(state.auth.list_invites()))
}

pub async fn create_invite(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<CreateInviteWireRequest>,
) -> Result<Json<BridgeNewInvite>, ApiError> {
    let peer = peer_of(&peer_info);
    let admin = state.auth.authorize_admin(&headers, Some(peer)).await?;
    let days = req.days.unwrap_or(7);
    let invite = state.auth.create_invite(
        BridgeInviteKind::Register {
            role: req.role,
            servers: req.servers,
            proxy: req.proxy,
        },
        days,
        &admin.name,
    )?;
    state.audit.record(
        &admin.name,
        &audit_origin(peer, &headers, &admin),
        "invite_created",
        json!({ "invite": invite.invite.id, "kind": "register" }),
    );
    Ok(Json(invite))
}

pub async fn revoke_invite(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let peer = peer_of(&peer_info);
    let _admin = state.auth.authorize_admin(&headers, Some(peer)).await?;
    state.auth.revoke_invite(&id)?;
    Ok(no_content())
}

// --- admin signups -----------------------------------------------------------

pub async fn list_signups(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Vec<BridgeSignup>>, ApiError> {
    let peer = peer_of(&peer_info);
    let _admin = state.auth.authorize_admin(&headers, Some(peer)).await?;
    Ok(Json(state.auth.list_signups()))
}

pub async fn reject_signup(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let peer = peer_of(&peer_info);
    let _admin = state.auth.authorize_admin(&headers, Some(peer)).await?;
    state.auth.reject_signup(&id)?;
    Ok(no_content())
}

pub async fn approve_signup(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer_info): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<ApproveSignupWireRequest>,
) -> Result<Json<BridgeAccount>, ApiError> {
    let peer = peer_of(&peer_info);
    let admin = state.auth.authorize_admin(&headers, Some(peer)).await?;
    if let Some(rules) = &req.servers {
        validate_rules(rules)?;
    }
    let pending = state
        .auth
        .list_signups()
        .into_iter()
        .find(|s| s.id == id)
        .ok_or_else(|| ApiError::NotFound(format!("no signup request '{id}'")))?;
    if state.accounts.exists(&pending.name) {
        return Err(ApiError::Conflict(format!(
            "account '{}' already exists",
            pending.name
        )));
    }
    let stored = state.auth.take_signup(&id)?;
    let record = state.accounts.create_with_hash(
        &stored.signup.name,
        Some(stored.password_hash),
        req.role,
        req.servers,
    )?;
    state.audit.record(
        &record.name,
        &audit_origin(peer, &headers, &admin),
        "account_created",
        json!({ "by": admin.name, "signup": stored.signup.id }),
    );
    Ok(Json(record.to_bridge()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_expiry_parses_absolute_and_durations() {
        assert_eq!(parse_token_expiry(None).unwrap(), None);
        assert_eq!(parse_token_expiry(Some("")).unwrap(), None);
        assert_eq!(parse_token_expiry(Some("never")).unwrap(), None);
        assert_eq!(parse_token_expiry(Some("12345")).unwrap(), Some(12345));
        let before = now_secs();
        let expires = parse_token_expiry(Some("30d")).unwrap().unwrap();
        assert!(expires >= before + 30 * 24 * 3600);
        assert!(expires <= now_secs() + 30 * 24 * 3600);
        let expires = parse_token_expiry(Some("24h")).unwrap().unwrap();
        assert!(expires >= before + 24 * 3600);
        assert!(expires < before + 24 * 3600 + 60);
        assert!(matches!(
            parse_token_expiry(Some("soon")).unwrap_err(),
            ApiError::BadRequest(_)
        ));
        assert!(parse_token_expiry(Some("5w")).is_err());
    }
}

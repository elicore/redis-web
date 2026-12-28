//! Authentication: cookie logins, HTTP Basic, trusted proxy identity,
//! throttle and admin gating.

use crate::accounts::{
    hash_password, hash_token, now_secs, random_token, validate_rules, verify_password,
    AccountRecord, Accounts, LoginSession, SetupTokenRecord, StoredInvite, StoredSignup,
};
use crate::audit::{Audit, AuditOrigin};
use crate::error::ApiError;
use crate::layout::{atomic_write, ConfigDir};
use crate::wire::{BridgeInvite, BridgeInviteKind, BridgeNewInvite, BridgeRole};
use axum::http::{header, HeaderMap};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use ipnet::IpNet;
use serde_json::json;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

/// Name of the httpOnly login cookie.
pub const COOKIE_NAME: &str = "zedis_session";
/// Idle timeout for normal logins (8 hours).
pub const SESSION_IDLE_SECS: u64 = 8 * 60 * 60;
/// Idle timeout for "remember me" logins (30 days).
pub const SESSION_REMEMBER_SECS: u64 = 30 * 24 * 60 * 60;
/// Login failures allowed per (peer, tried name) before blocking.
pub const LOGIN_MAX_FAILURES: u32 = 5;
/// Block duration after too many login failures (15 minutes).
pub const LOGIN_BLOCK_SECS: u64 = 15 * 60;

/// The authenticated caller for a `/v1/*` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthAccount {
    pub name: String,
    pub role: BridgeRole,
    /// Server rules (`None` = every server).
    pub servers: Option<Vec<String>>,
    /// Signed in by the trusted reverse proxy.
    pub proxy: bool,
    /// Token name when authenticated by an API token.
    pub token: Option<String>,
}

impl AuthAccount {
    pub fn from_record(record: &AccountRecord, proxy: bool, token: Option<String>) -> Self {
        Self {
            name: record.name.clone(),
            role: record.role,
            servers: record.servers.clone(),
            proxy,
            token,
        }
    }
}

/// Whether anyone may request an account, and whether it needs approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SignupPolicy {
    #[default]
    Off,
    Open,
    Approval,
}

impl SignupPolicy {
    pub fn from_setting(setting: Option<&str>) -> Result<Self, String> {
        match setting.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") | Some("off") | Some("closed") => Ok(Self::Off),
            Some("open") => Ok(Self::Open),
            Some("approval") => Ok(Self::Approval),
            Some(other) => Err(format!(
                "invalid signup setting '{other}': expected off, open or approval"
            )),
        }
    }

    pub fn is_enabled(self) -> bool {
        self != Self::Off
    }
}

/// Startup options for auth.
#[derive(Debug, Clone)]
pub struct AuthOptions {
    pub insecure_cookie: bool,
    pub base_path: String,
    pub trusted_header: Option<String>,
    pub trusted_proxy: Option<Vec<String>>,
    pub signup: SignupPolicy,
}

impl Default for AuthOptions {
    fn default() -> Self {
        Self {
            insecure_cookie: false,
            base_path: String::new(),
            trusted_header: None,
            trusted_proxy: None,
            signup: SignupPolicy::Off,
        }
    }
}

#[derive(Debug, Clone)]
struct ThrottleEntry {
    failures: u32,
    blocked_until: Option<u64>,
}

/// Auth service: accounts, logins, throttles, setup, invites and signups.
pub struct AuthService {
    dir: ConfigDir,
    options: AuthOptions,
    accounts: Arc<Accounts>,
    audit: Arc<Audit>,
    trusted_nets: Option<Vec<IpNet>>,
    logins: Mutex<Vec<LoginSession>>,
    throttle: Mutex<HashMap<(String, String), ThrottleEntry>>,
    setup_token_hash: Mutex<Option<String>>,
    setup_token_raw: Mutex<Option<String>>,
    invites: Mutex<Vec<StoredInvite>>,
    signups: Mutex<Vec<StoredSignup>>,
}

impl AuthService {
    pub fn open(
        dir: &ConfigDir,
        options: AuthOptions,
        accounts: Arc<Accounts>,
        audit: Arc<Audit>,
    ) -> Result<Self, String> {
        if options.trusted_header.is_some() != options.trusted_proxy.is_some() {
            return Err("--trusted-header and --trusted-proxy must be given together".to_string());
        }
        let trusted_nets = match &options.trusted_proxy {
            Some(list) => {
                let mut nets = Vec::new();
                for entry in list {
                    let trimmed = entry.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let net: IpNet = trimmed
                        .parse()
                        .map_err(|e| format!("invalid trusted proxy CIDR '{trimmed}': {e}"))?;
                    nets.push(net);
                }
                if nets.is_empty() {
                    return Err("--trusted-proxy needs at least one CIDR".to_string());
                }
                Some(nets)
            }
            None => None,
        };
        let logins = crate::accounts::load_list::<LoginSession>(&dir.logins_path())
            .map_err(|e| format!("cannot load logins: {e}"))?;
        let invites = crate::accounts::load_list::<StoredInvite>(&dir.invites_path())
            .map_err(|e| format!("cannot load invites: {e}"))?;
        let signups = crate::accounts::load_list::<StoredSignup>(&dir.signups_path())
            .map_err(|e| format!("cannot load signups: {e}"))?;

        let mut setup_hash = None;
        let mut setup_raw = None;
        if !accounts.has_admin() {
            let token = random_token();
            let record = SetupTokenRecord {
                token_hash: hash_token(&token),
                created_at: now_secs(),
            };
            let bytes = serde_json::to_vec_pretty(&record)
                .map_err(|e| format!("cannot encode setup token: {e}"))?;
            atomic_write(&dir.setup_path(), &bytes, None)?;
            tracing::info!(setup_token = %token, "setup token");
            setup_hash = Some(record.token_hash);
            setup_raw = Some(token);
        } else if dir.setup_path().exists() {
            let _ = std::fs::remove_file(dir.setup_path());
        }

        Ok(Self {
            dir: dir.clone(),
            options,
            accounts,
            audit,
            trusted_nets,
            logins: Mutex::new(logins),
            throttle: Mutex::new(HashMap::new()),
            setup_token_hash: Mutex::new(setup_hash),
            setup_token_raw: Mutex::new(setup_raw),
            invites: Mutex::new(invites),
            signups: Mutex::new(signups),
        })
    }

    pub fn options(&self) -> &AuthOptions {
        &self.options
    }

    pub fn dir(&self) -> &ConfigDir {
        &self.dir
    }

    pub fn accounts(&self) -> &Arc<Accounts> {
        &self.accounts
    }

    pub fn audit(&self) -> &Arc<Audit> {
        &self.audit
    }

    // --- setup -----------------------------------------------------------

    /// (Re)generates and persists the setup token. Used on first open.
    pub fn setup_is_open(&self) -> bool {
        !self.accounts.has_admin()
    }

    /// Raw setup token generated on this process start, if setup is open.
    pub fn active_setup_token(&self) -> Option<String> {
        if !self.setup_is_open() {
            return None;
        }
        self.setup_token_raw
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn validate_setup_token(&self, token: &str) -> bool {
        if !self.setup_is_open() {
            return false;
        }
        let guard = self
            .setup_token_hash
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard
            .as_deref()
            .is_some_and(|expected| expected == hash_token(token))
    }

    pub fn consume_setup_token(&self) {
        let _ = std::fs::remove_file(self.dir.setup_path());
        *self
            .setup_token_hash
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        *self
            .setup_token_raw
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
    }

    // --- cookie sessions -------------------------------------------------

    fn persist_logins(&self, sessions: &[LoginSession]) -> Result<(), ApiError> {
        crate::accounts::save_list(&self.dir.logins_path(), sessions)
    }

    /// Creates a login session and returns the plaintext cookie token.
    pub fn create_login(&self, account: &str, remember: bool) -> Result<String, ApiError> {
        let token = random_token();
        let now = now_secs();
        let session = LoginSession {
            token_hash: hash_token(&token),
            account: account.to_string(),
            created_at: now,
            last_seen: now,
            remember,
        };
        let mut logins = self.logins.lock().unwrap_or_else(|p| p.into_inner());
        logins.push(session);
        self.persist_logins(&logins)?;
        Ok(token)
    }

    pub fn delete_login(&self, token: &str) {
        let hash = hash_token(token);
        let mut logins = self.logins.lock().unwrap_or_else(|p| p.into_inner());
        let before = logins.len();
        logins.retain(|s| s.token_hash != hash);
        if logins.len() != before {
            let _ = self.persist_logins(&logins);
        }
    }

    pub fn invalidate_account_sessions(&self, account: &str) {
        let mut logins = self.logins.lock().unwrap_or_else(|p| p.into_inner());
        let before = logins.len();
        logins.retain(|s| s.account != account);
        if logins.len() != before {
            let _ = self.persist_logins(&logins);
        }
    }

    fn cookie_path(&self) -> String {
        let trimmed = self.options.base_path.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            "/".to_string()
        } else {
            trimmed.to_string()
        }
    }

    /// `Set-Cookie` value that starts a login session.
    pub fn login_cookie_header(&self, token: &str, remember: bool) -> String {
        let max_age = if remember {
            SESSION_REMEMBER_SECS
        } else {
            SESSION_IDLE_SECS
        };
        let secure = if self.options.insecure_cookie {
            ""
        } else {
            "; Secure"
        };
        format!(
            "{COOKIE_NAME}={token}; Path={}; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}",
            self.cookie_path()
        )
    }

    /// `Set-Cookie` value that clears the login cookie.
    pub fn clear_cookie_header(&self) -> String {
        let secure = if self.options.insecure_cookie {
            ""
        } else {
            "; Secure"
        };
        format!(
            "{COOKIE_NAME}=; Path={}; HttpOnly; SameSite=Lax; Max-Age=0{secure}",
            self.cookie_path()
        )
    }

    pub fn cookie_token(&self, headers: &HeaderMap) -> Option<String> {
        for value in headers.get_all(header::COOKIE) {
            let Ok(text) = value.to_str() else {
                continue;
            };
            for pair in text.split(';') {
                if let Some((name, val)) = pair.trim().split_once('=') {
                    if name.trim() == COOKIE_NAME {
                        return Some(val.trim().to_string());
                    }
                }
            }
        }
        None
    }

    fn session_account(&self, token: &str) -> Option<AccountRecord> {
        let hash = hash_token(token);
        let now = now_secs();
        let mut logins = self.logins.lock().unwrap_or_else(|p| p.into_inner());
        let index = logins.iter().position(|s| s.token_hash == hash)?;
        let idle = if logins[index].remember {
            SESSION_REMEMBER_SECS
        } else {
            SESSION_IDLE_SECS
        };
        if now.saturating_sub(logins[index].last_seen) > idle {
            logins.remove(index);
            let _ = self.persist_logins(&logins);
            return None;
        }
        logins[index].last_seen = now;
        let account = logins[index].account.clone();
        let _ = self.persist_logins(&logins);
        drop(logins);
        self.accounts.get(&account)
    }

    // --- login throttle --------------------------------------------------

    fn throttle_key(peer: Option<IpAddr>, name: &str) -> (String, String) {
        let peer = peer
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        (peer, name.to_string())
    }

    pub fn check_throttle(&self, peer: Option<IpAddr>, name: &str) -> Result<(), ApiError> {
        let key = Self::throttle_key(peer, name);
        let now = now_secs();
        let mut map = self.throttle.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = map.get(&key) {
            if let Some(until) = entry.blocked_until {
                if until > now {
                    return Err(ApiError::TooManyAttempts);
                }
                map.remove(&key);
            }
        }
        Ok(())
    }

    pub fn record_login_failure(&self, peer: Option<IpAddr>, name: &str) {
        let key = Self::throttle_key(peer, name);
        let now = now_secs();
        let mut map = self.throttle.lock().unwrap_or_else(|p| p.into_inner());
        let entry = map.entry(key).or_insert(ThrottleEntry {
            failures: 0,
            blocked_until: None,
        });
        entry.failures += 1;
        if entry.failures >= LOGIN_MAX_FAILURES {
            entry.failures = 0;
            entry.blocked_until = Some(now + LOGIN_BLOCK_SECS);
        }
    }

    pub fn clear_login_failures(&self, peer: Option<IpAddr>, name: &str) {
        let key = Self::throttle_key(peer, name);
        self.throttle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&key);
    }

    /// Checks whether `name`/`password` is a valid, active login.
    pub fn verify_credentials(
        &self,
        name: &str,
        password: &str,
    ) -> Result<AccountRecord, ApiError> {
        let Some(record) = self.accounts.get(name) else {
            return Err(ApiError::Unauthorized);
        };
        let Some(hash) = record.password_hash.as_deref() else {
            return Err(ApiError::Unauthorized);
        };
        if !verify_password(hash, password) {
            return Err(ApiError::Unauthorized);
        }
        if record.disabled {
            return Err(ApiError::Forbidden("account is disabled".to_string()));
        }
        if record.locked {
            return Err(ApiError::Forbidden("account is locked".to_string()));
        }
        Ok(record)
    }

    /// Throttled password login used by `POST /v1/login`.
    pub async fn attempt_login(
        &self,
        name: &str,
        password: &str,
        peer: Option<IpAddr>,
    ) -> Result<AccountRecord, ApiError> {
        self.check_throttle(peer, name)?;
        let accounts = self.accounts.clone();
        let lookup_name = name.to_string();
        let password = password.to_string();
        let result = tokio::task::spawn_blocking(move || {
            let Some(record) = accounts.get(&lookup_name) else {
                return Err(ApiError::Unauthorized);
            };
            let Some(hash) = record.password_hash.as_deref() else {
                return Err(ApiError::Unauthorized);
            };
            if !verify_password(hash, &password) {
                return Err(ApiError::Unauthorized);
            }
            if record.disabled {
                return Err(ApiError::Forbidden("account is disabled".to_string()));
            }
            if record.locked {
                return Err(ApiError::Forbidden("account is locked".to_string()));
            }
            Ok(record)
        })
        .await
        .map_err(|e| ApiError::Upstream(format!("login task failed: {e}")))?;

        match &result {
            Ok(_) => self.clear_login_failures(peer, name),
            Err(ApiError::Unauthorized) => self.record_login_failure(peer, name),
            Err(_) => {}
        }
        result
    }

    /// Hashes a password off the async runtime.
    pub async fn hash_password_async(password: String) -> Result<String, ApiError> {
        tokio::task::spawn_blocking(move || hash_password(&password))
            .await
            .map_err(|e| ApiError::Upstream(format!("password task failed: {e}")))?
            .map_err(ApiError::Upstream)
    }

    /// Verifies a password off the async runtime.
    pub async fn verify_password_async(hash: String, password: String) -> bool {
        tokio::task::spawn_blocking(move || verify_password(&hash, &password))
            .await
            .unwrap_or(false)
    }

    /// HTTP Basic credentials (`Authorization: Basic base64(user:pass)`).
    pub async fn verify_basic(&self, headers: &HeaderMap) -> Result<AccountRecord, ApiError> {
        let raw = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .ok_or(ApiError::Unauthorized)?;
        let Some(encoded) = raw
            .split_once(' ')
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("basic"))
            .map(|(_, value)| value.trim())
        else {
            return Err(ApiError::Unauthorized);
        };
        let decoded = B64.decode(encoded).map_err(|_| ApiError::Unauthorized)?;
        let decoded = String::from_utf8(decoded).map_err(|_| ApiError::Unauthorized)?;
        let (name, password) = decoded.split_once(':').ok_or(ApiError::Unauthorized)?;
        self.verify_credentials(name, password)
            .map_err(|e| match e {
                ApiError::Forbidden(_) => e,
                _ => ApiError::Unauthorized,
            })
    }

    fn parse_basic_name(headers: &HeaderMap) -> Option<String> {
        let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
        let (scheme, encoded) = raw.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("basic") {
            return None;
        }
        let decoded = B64.decode(encoded.trim()).ok()?;
        let decoded = String::from_utf8(decoded).ok()?;
        decoded.split_once(':').map(|(name, _)| name.to_string())
    }

    fn bearer_token(headers: &HeaderMap) -> Option<String> {
        let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
        let (scheme, rest) = raw.split_once(' ')?;
        if scheme.eq_ignore_ascii_case("bearer") && !rest.trim().is_empty() {
            Some(rest.trim().to_string())
        } else {
            None
        }
    }

    fn is_trusted_peer(&self, peer: Option<IpAddr>) -> bool {
        let (Some(ip), Some(nets)) = (peer, &self.trusted_nets) else {
            return false;
        };
        nets.iter().any(|net| net.contains(&ip))
    }

    /// Resolves the caller from trusted proxy header, HTTP Basic, login
    /// cookie or bearer token, in that order.
    pub async fn authorize(
        &self,
        headers: &HeaderMap,
        peer: Option<IpAddr>,
    ) -> Result<AuthAccount, ApiError> {
        // 1. Trusted proxy-asserted identity.
        if let Some(header_name) = self.options.trusted_header.as_deref() {
            if self.is_trusted_peer(peer) {
                if let Some(value) = headers
                    .get(header_name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    let Some(record) = self.accounts.get(value) else {
                        self.audit.record(
                            value,
                            &AuditOrigin::new(peer, Some("proxy")),
                            "no_account",
                            json!({}),
                        );
                        return Err(ApiError::Forbidden(format!("no account named '{value}'")));
                    };
                    if record.disabled {
                        self.audit_refused(value, peer, "proxy", "account is disabled");
                        return Err(ApiError::Forbidden("account is disabled".to_string()));
                    }
                    if record.locked {
                        self.audit_refused(value, peer, "proxy", "account is locked");
                        return Err(ApiError::Forbidden("account is locked".to_string()));
                    }
                    return Ok(AuthAccount::from_record(&record, true, None));
                }
            }
        }

        // 2. HTTP Basic.
        let auth_header = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        if let Some(raw) = auth_header.as_deref() {
            if raw
                .split_once(' ')
                .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("basic"))
            {
                return match self.verify_basic(headers).await {
                    Ok(record) => Ok(AuthAccount::from_record(&record, false, None)),
                    Err(error) => {
                        let name = Self::parse_basic_name(headers).unwrap_or_default();
                        if error != ApiError::Unauthorized {
                            self.audit_refused(&name, peer, "basic", &error.describe());
                        }
                        Err(error)
                    }
                };
            }
        }

        // 3. Login cookie.
        if let Some(token) = self.cookie_token(headers) {
            if let Some(record) = self.session_account(&token) {
                if record.disabled {
                    self.audit_refused(&record.name, peer, "cookie", "account is disabled");
                    return Err(ApiError::Forbidden("account is disabled".to_string()));
                }
                if record.locked {
                    self.audit_refused(&record.name, peer, "cookie", "account is locked");
                    return Err(ApiError::Forbidden("account is locked".to_string()));
                }
                return Ok(AuthAccount::from_record(&record, false, None));
            }
        }

        // 4. Bearer token.
        if let Some(token) = Self::bearer_token(headers) {
            return match self.accounts.find_token(&token) {
                Some((record, token_record)) => {
                    if record.disabled {
                        self.audit_refused(&record.name, peer, "token", "account is disabled");
                        return Err(ApiError::Forbidden("account is disabled".to_string()));
                    }
                    if record.locked {
                        self.audit_refused(&record.name, peer, "token", "account is locked");
                        return Err(ApiError::Forbidden("account is locked".to_string()));
                    }
                    Ok(AuthAccount::from_record(
                        &record,
                        false,
                        Some(token_record.name),
                    ))
                }
                None => {
                    self.audit.record(
                        "",
                        &AuditOrigin::new(peer, Some("token")),
                        "refused",
                        json!({"error": "unauthorized"}),
                    );
                    Err(ApiError::Unauthorized)
                }
            };
        }

        // Nothing accepted.
        self.audit.record(
            "",
            &AuditOrigin::new(peer, None),
            "refused",
            json!({"error": "unauthorized"}),
        );
        Err(ApiError::Unauthorized)
    }

    fn audit_refused(&self, account: &str, peer: Option<IpAddr>, auth: &str, error: &str) {
        self.audit.record(
            account,
            &AuditOrigin::new(peer, Some(auth)),
            "refused",
            json!({ "error": error }),
        );
    }

    /// Guesses the auth method used for an already-authenticated caller.
    pub fn auth_method(headers: &HeaderMap, who: &AuthAccount) -> &'static str {
        if who.proxy {
            return "proxy";
        }
        if who.token.is_some() {
            return "token";
        }
        if let Some(raw) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
        {
            if raw
                .split_once(' ')
                .is_some_and(|(s, _)| s.eq_ignore_ascii_case("basic"))
            {
                return "basic";
            }
        }
        "cookie"
    }

    /// Same as `authorize`, plus the caller must be an administrator.
    pub async fn authorize_admin(
        &self,
        headers: &HeaderMap,
        peer: Option<IpAddr>,
    ) -> Result<AuthAccount, ApiError> {
        let who = self.authorize(headers, peer).await?;
        if who.role != BridgeRole::Admin {
            self.audit_refused(
                &who.name,
                peer,
                Self::auth_method(headers, &who),
                "administrator account required",
            );
            return Err(ApiError::Forbidden(
                "administrator account required".to_string(),
            ));
        }
        Ok(who)
    }
}

impl AuthService {
    // --- invitations -----------------------------------------------------

    fn persist_invites(&self, invites: &[StoredInvite]) -> Result<(), ApiError> {
        crate::accounts::save_list(&self.dir.invites_path(), invites)
    }

    fn persist_signups(&self, signups: &[StoredSignup]) -> Result<(), ApiError> {
        crate::accounts::save_list(&self.dir.signups_path(), signups)
    }

    /// Creates an invitation and returns its one-time code.
    pub fn create_invite(
        &self,
        kind: BridgeInviteKind,
        days: u64,
        created_by: &str,
    ) -> Result<BridgeNewInvite, ApiError> {
        if let BridgeInviteKind::Register {
            servers: Some(rules),
            ..
        } = &kind
        {
            validate_rules(rules)?;
        }
        let code = random_token();
        let now = now_secs();
        let invite = BridgeInvite {
            id: uuid::Uuid::new_v4().to_string(),
            kind,
            expires_at: now + days.saturating_mul(24 * 60 * 60),
            created_by: created_by.to_string(),
            created_at: now,
        };
        let stored = StoredInvite {
            invite: invite.clone(),
            code_hash: hash_token(&code),
        };
        let mut invites = self.invites.lock().unwrap_or_else(|p| p.into_inner());
        invites.push(stored);
        self.persist_invites(&invites)?;
        Ok(BridgeNewInvite { invite, code })
    }

    /// Lists open (unexpired) invitations, never their codes.
    pub fn list_invites(&self) -> Vec<BridgeInvite> {
        let now = now_secs();
        let mut invites = self.invites.lock().unwrap_or_else(|p| p.into_inner());
        let before = invites.len();
        invites.retain(|stored| stored.invite.expires_at > now);
        if invites.len() != before {
            let _ = self.persist_invites(&invites);
        }
        let mut list: Vec<_> = invites.iter().map(|stored| stored.invite.clone()).collect();
        list.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(a.id.cmp(&b.id)));
        list
    }

    pub fn revoke_invite(&self, id: &str) -> Result<(), ApiError> {
        let mut invites = self.invites.lock().unwrap_or_else(|p| p.into_inner());
        let before = invites.len();
        invites.retain(|stored| stored.invite.id != id);
        if invites.len() == before {
            return Err(ApiError::NotFound(format!("no invitation '{id}'")));
        }
        self.persist_invites(&invites)
    }

    /// Looks up an invitation by its plaintext code without consuming it.
    pub fn peek_invite(&self, code: &str) -> Result<BridgeInvite, ApiError> {
        let hash = hash_token(code);
        let now = now_secs();
        let invites = self.invites.lock().unwrap_or_else(|p| p.into_inner());
        let Some(stored) = invites.iter().find(|s| s.code_hash == hash) else {
            return Err(ApiError::NotFound("invitation not found".to_string()));
        };
        if stored.invite.expires_at <= now {
            return Err(ApiError::BadRequest("invitation has expired".to_string()));
        }
        Ok(stored.invite.clone())
    }

    /// Consumes an invitation by code; expired invites are rejected.
    pub fn consume_invite(&self, code: &str) -> Result<BridgeInvite, ApiError> {
        let hash = hash_token(code);
        let now = now_secs();
        let mut invites = self.invites.lock().unwrap_or_else(|p| p.into_inner());
        let Some(index) = invites.iter().position(|s| s.code_hash == hash) else {
            return Err(ApiError::NotFound("invitation not found".to_string()));
        };
        let stored = invites[index].clone();
        if stored.invite.expires_at <= now {
            invites.remove(index);
            let _ = self.persist_invites(&invites);
            return Err(ApiError::BadRequest("invitation has expired".to_string()));
        }
        invites.remove(index);
        self.persist_invites(&invites)?;
        Ok(stored.invite)
    }

    // --- signups ---------------------------------------------------------

    pub fn add_signup(
        &self,
        mut signup: crate::wire::BridgeSignup,
        password_hash: String,
    ) -> Result<crate::wire::BridgeSignup, ApiError> {
        signup.expires_at = now_secs() + 7 * 24 * 60 * 60;
        let stored = StoredSignup {
            signup: signup.clone(),
            password_hash,
        };
        let mut signups = self.signups.lock().unwrap_or_else(|p| p.into_inner());
        signups.push(stored);
        self.persist_signups(&signups)?;
        Ok(signup)
    }

    /// Lists pending signups with `name_taken` computed against live accounts.
    pub fn list_signups(&self) -> Vec<crate::wire::BridgeSignup> {
        let now = now_secs();
        let mut signups = self.signups.lock().unwrap_or_else(|p| p.into_inner());
        let before = signups.len();
        signups.retain(|s| s.signup.expires_at > now);
        if signups.len() != before {
            let _ = self.persist_signups(&signups);
        }
        let mut list: Vec<_> = signups
            .iter()
            .map(|stored| {
                let mut signup = stored.signup.clone();
                signup.name_taken = self.accounts.exists(&signup.name);
                signup
            })
            .collect();
        list.sort_by(|a, b| a.requested_at.cmp(&b.requested_at).then(a.id.cmp(&b.id)));
        list
    }

    pub fn take_signup(&self, id: &str) -> Result<StoredSignup, ApiError> {
        let mut signups = self.signups.lock().unwrap_or_else(|p| p.into_inner());
        let Some(index) = signups.iter().position(|s| s.signup.id == id) else {
            return Err(ApiError::NotFound(format!("no signup request '{id}'")));
        };
        let stored = signups.remove(index);
        self.persist_signups(&signups)?;
        Ok(stored)
    }

    pub fn reject_signup(&self, id: &str) -> Result<(), ApiError> {
        self.take_signup(id).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::ConfigDir;

    fn service(dir: &tempfile::TempDir) -> (Arc<Accounts>, AuthService) {
        let layout = ConfigDir::at(dir.path());
        let accounts = Arc::new(Accounts::open(&layout).unwrap());
        let audit = Arc::new(Audit::open(&layout, false));
        let auth =
            AuthService::open(&layout, AuthOptions::default(), accounts.clone(), audit).unwrap();
        (accounts, auth)
    }

    #[test]
    fn signup_policy_parses() {
        assert_eq!(SignupPolicy::from_setting(None).unwrap(), SignupPolicy::Off);
        assert_eq!(
            SignupPolicy::from_setting(Some("open")).unwrap(),
            SignupPolicy::Open
        );
        assert_eq!(
            SignupPolicy::from_setting(Some("approval")).unwrap(),
            SignupPolicy::Approval
        );
        assert!(SignupPolicy::from_setting(Some("bogus")).is_err());
    }

    #[test]
    fn trusted_header_and_proxy_must_both_be_set() {
        let dir = tempfile::tempdir().unwrap();
        let layout = ConfigDir::at(dir.path());
        let accounts = Arc::new(Accounts::open(&layout).unwrap());
        let audit = Arc::new(Audit::open(&layout, false));
        let opts = AuthOptions {
            trusted_header: Some("X-User".to_string()),
            ..Default::default()
        };
        assert!(AuthService::open(&layout, opts, accounts.clone(), audit.clone()).is_err());
        let opts = AuthOptions {
            trusted_proxy: Some(vec!["10.0.0.0/8".to_string()]),
            ..Default::default()
        };
        assert!(AuthService::open(&layout, opts, accounts, audit).is_err());
    }

    #[test]
    fn cookie_headers_follow_options() {
        let dir = tempfile::tempdir().unwrap();
        let layout = ConfigDir::at(dir.path());
        let accounts = Arc::new(Accounts::open(&layout).unwrap());
        let audit = Arc::new(Audit::open(&layout, false));
        let opts = AuthOptions {
            insecure_cookie: false,
            base_path: "/bridge".to_string(),
            ..Default::default()
        };
        let auth = AuthService::open(&layout, opts, accounts, audit).unwrap();
        let start = auth.login_cookie_header("tok", true);
        assert!(start.contains("zedis_session=tok"));
        assert!(start.contains("Path=/bridge"));
        assert!(start.contains("HttpOnly"));
        assert!(start.contains("SameSite=Lax"));
        assert!(start.contains("Secure"));
        assert!(start.contains("Max-Age=2592000"));
        let clear = auth.clear_cookie_header();
        assert!(clear.contains("Max-Age=0"));
    }

    #[test]
    fn setup_token_is_generated_and_hashed() {
        let dir = tempfile::tempdir().unwrap();
        let layout = ConfigDir::at(dir.path());
        let accounts = Arc::new(Accounts::open(&layout).unwrap());
        let audit = Arc::new(Audit::open(&layout, false));
        let auth =
            AuthService::open(&layout, AuthOptions::default(), accounts.clone(), audit).unwrap();
        let token = auth.active_setup_token().unwrap();
        assert!(auth.validate_setup_token(&token));
        assert!(!auth.validate_setup_token("wrong"));
        let file = std::fs::read_to_string(layout.setup_path()).unwrap();
        assert!(!file.contains(&token));
        assert!(file.contains(&hash_token(&token)));
        accounts
            .create("admin", Some("password123"), BridgeRole::Admin, None)
            .unwrap();
        assert!(!auth.setup_is_open());
        assert!(!auth.validate_setup_token(&token));
    }

    #[tokio::test]
    async fn authorize_precedence_and_proxy_rules() {
        let dir = tempfile::tempdir().unwrap();
        let layout = ConfigDir::at(dir.path());
        let accounts = Arc::new(Accounts::open(&layout).unwrap());
        accounts
            .create("alice", Some("password123"), BridgeRole::Full, None)
            .unwrap();
        let audit = Arc::new(Audit::open(&layout, false));
        let opts = AuthOptions {
            trusted_header: Some("X-Forwarded-User".to_string()),
            trusted_proxy: Some(vec!["10.0.0.0/8".to_string()]),
            ..Default::default()
        };
        let auth = AuthService::open(&layout, opts, accounts, audit).unwrap();

        let mut headers = HeaderMap::new();
        headers.insert("X-Forwarded-User", "alice".parse().unwrap());
        let trusted: IpAddr = "10.1.2.3".parse().unwrap();
        let untrusted: IpAddr = "192.168.1.5".parse().unwrap();
        let who = auth.authorize(&headers, Some(trusted)).await.unwrap();
        assert!(who.proxy);
        assert_eq!(who.name, "alice");
        assert!(matches!(
            auth.authorize(&headers, Some(untrusted)).await,
            Err(ApiError::Unauthorized)
        ));

        let mut unknown = HeaderMap::new();
        unknown.insert("X-Forwarded-User", "nobody".parse().unwrap());
        assert!(matches!(
            auth.authorize(&unknown, Some(trusted)).await,
            Err(ApiError::Forbidden(_))
        ));

        // Basic auth.
        let mut basic = HeaderMap::new();
        let encoded = B64.encode("alice:password123");
        basic.insert(
            header::AUTHORIZATION,
            format!("Basic {encoded}").parse().unwrap(),
        );
        let who = auth.authorize(&basic, Some(untrusted)).await.unwrap();
        assert_eq!(who.name, "alice");
        assert!(!who.proxy);

        // Login cookie.
        let token = auth.create_login("alice", false).unwrap();
        let mut cookie = HeaderMap::new();
        cookie.insert(
            header::COOKIE,
            format!("{COOKIE_NAME}={token}").parse().unwrap(),
        );
        let who = auth.authorize(&cookie, Some(untrusted)).await.unwrap();
        assert_eq!(who.name, "alice");

        // Bearer token.
        let (plaintext, _) = auth.accounts().issue_token("alice", "ci", None).unwrap();
        let mut bearer = HeaderMap::new();
        bearer.insert(
            header::AUTHORIZATION,
            format!("Bearer {plaintext}").parse().unwrap(),
        );
        let who = auth.authorize(&bearer, Some(untrusted)).await.unwrap();
        assert_eq!(who.token.as_deref(), Some("ci"));
    }

    #[tokio::test]
    async fn login_throttle_blocks_after_five_failures() {
        let dir = tempfile::tempdir().unwrap();
        let (accounts, auth) = service(&dir);
        accounts
            .create("alice", Some("password123"), BridgeRole::Full, None)
            .unwrap();
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        for _ in 0..5 {
            let err = auth
                .attempt_login("alice", "wrong", Some(peer))
                .await
                .unwrap_err();
            assert_eq!(err, ApiError::Unauthorized);
        }
        let err = auth
            .attempt_login("alice", "password123", Some(peer))
            .await
            .unwrap_err();
        assert_eq!(err, ApiError::TooManyAttempts);
        // A different peer is unaffected.
        let other: IpAddr = "127.0.0.2".parse().unwrap();
        assert!(auth
            .attempt_login("alice", "password123", Some(other))
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn disabled_and_locked_accounts_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (accounts, auth) = service(&dir);
        accounts
            .create("alice", Some("password123"), BridgeRole::Full, None)
            .unwrap();
        accounts
            .update("alice", |r| {
                r.disabled = true;
                Ok(())
            })
            .unwrap();
        let err = auth.verify_credentials("alice", "password123").unwrap_err();
        assert!(matches!(err, ApiError::Forbidden(_)));
        let err = auth
            .attempt_login("alice", "password123", None)
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::Forbidden(_)));
        accounts
            .update("alice", |r| {
                r.disabled = false;
                r.locked = true;
                Ok(())
            })
            .unwrap();
        let err = auth.verify_credentials("alice", "password123").unwrap_err();
        assert!(matches!(err, ApiError::Forbidden(_)));
    }

    #[tokio::test]
    async fn expired_token_is_unauthorized() {
        let dir = tempfile::tempdir().unwrap();
        let (accounts, auth) = service(&dir);
        accounts
            .create("alice", Some("password123"), BridgeRole::Full, None)
            .unwrap();
        let (expired, _) = accounts
            .issue_token("alice", "old", Some(now_secs().saturating_sub(10)))
            .unwrap();
        let mut bearer = HeaderMap::new();
        bearer.insert(
            header::AUTHORIZATION,
            format!("Bearer {expired}").parse().unwrap(),
        );
        assert_eq!(
            auth.authorize(&bearer, None).await.unwrap_err(),
            ApiError::Unauthorized
        );
    }
}

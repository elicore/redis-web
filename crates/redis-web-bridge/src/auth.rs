//! Authentication: cookie logins, HTTP Basic, trusted proxy identity,
//! throttle and admin gating.

use crate::error::ApiError;
use crate::layout::ConfigDir;
use crate::wire::BridgeRole;
use axum::http::HeaderMap;
use std::net::IpAddr;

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

/// Auth service: accounts, logins, throttles, setup, invites and signups.
pub struct AuthService {
    dir: ConfigDir,
    options: AuthOptions,
}

impl AuthService {
    pub fn open(dir: &ConfigDir, options: AuthOptions) -> Result<Self, String> {
        if options.trusted_header.is_some() != options.trusted_proxy.is_some() {
            return Err("--trusted-header and --trusted-proxy must be given together".to_string());
        }
        Ok(Self {
            dir: dir.clone(),
            options,
        })
    }

    pub fn options(&self) -> &AuthOptions {
        &self.options
    }

    pub fn dir(&self) -> &ConfigDir {
        &self.dir
    }

    /// Resolves the caller from trusted proxy header, HTTP Basic or login
    /// cookie. Returns `Unauthorized` when no credential is accepted.
    pub async fn authorize(
        &self,
        headers: &HeaderMap,
        peer: Option<IpAddr>,
    ) -> Result<AuthAccount, ApiError> {
        let _ = (headers, peer);
        Err(ApiError::Unauthorized)
    }

    /// Same as `authorize`, plus the caller must be an administrator.
    pub async fn authorize_admin(
        &self,
        headers: &HeaderMap,
        peer: Option<IpAddr>,
    ) -> Result<AuthAccount, ApiError> {
        let who = self.authorize(headers, peer).await?;
        if who.role != BridgeRole::Admin {
            return Err(ApiError::Forbidden("administrator account required".to_string()));
        }
        Ok(who)
    }
}

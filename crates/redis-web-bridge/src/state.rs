//! Shared application state for the bridge router.

use crate::accounts::Accounts;
use crate::audit::Audit;
use crate::auth::{AuthOptions, AuthService, SignupPolicy};
use crate::backend::Backend;
use crate::health::StoreProbe;
use crate::layout::ConfigDir;
use crate::policy::Unlocks;
use crate::servers::{build_backend, ServerRegistry};
use crate::sessions::Sessions;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn normalize_base_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if !trimmed.starts_with('/') {
        return Err(format!("base_path '{raw}' must start with '/'"));
    }
    Ok(trimmed.to_string())
}

/// Process-level options (CLI flags).
#[derive(Debug, Clone, Default)]
pub struct BridgeOptions {
    pub base_path: String,
    pub static_dir: Option<PathBuf>,
    pub audit_log: bool,
    pub insecure_cookie: bool,
    pub trusted_header: Option<String>,
    pub trusted_proxy: Option<Vec<String>>,
    pub signup: SignupPolicy,
    pub listen: String,
}

pub struct AppState {
    pub dir: Arc<ConfigDir>,
    pub accounts: Arc<Accounts>,
    pub auth: Arc<AuthService>,
    pub servers: Arc<ServerRegistry>,
    pub backend: Arc<dyn Backend>,
    pub sessions: Arc<Sessions>,
    pub unlocks: Arc<Unlocks>,
    pub audit: Arc<Audit>,
    pub base_path: String,
    pub static_dir: Option<PathBuf>,
    pub store_probe: Option<Arc<dyn StoreProbe>>,
}

impl AppState {
    /// Opens all persistent state under `dir` and builds the backend.
    pub fn open(dir: ConfigDir, opts: BridgeOptions) -> Result<Self, String> {
        dir.ensure()?;
        let base_path = normalize_base_path(&opts.base_path)?;
        let accounts = Arc::new(Accounts::open(&dir)?);
        let audit = Arc::new(Audit::open(&dir, opts.audit_log));
        let auth = Arc::new(AuthService::open(
            &dir,
            AuthOptions {
                insecure_cookie: opts.insecure_cookie,
                base_path: base_path.clone(),
                trusted_header: opts.trusted_header.clone(),
                trusted_proxy: opts.trusted_proxy.clone(),
                signup: opts.signup,
            },
            accounts.clone(),
            audit.clone(),
        )?);
        let servers = Arc::new(ServerRegistry::open(&dir)?);
        let backend = build_backend(servers.clone());
        Ok(Self {
            dir: Arc::new(dir),
            accounts,
            auth,
            servers,
            backend,
            sessions: Arc::new(Sessions::new()),
            unlocks: Arc::new(Unlocks::new()),
            audit,
            base_path,
            static_dir: opts.static_dir,
            store_probe: None,
        })
    }

    /// Builds state rooted at a temporary/test directory with defaults.
    pub fn for_tests(root: &Path) -> Result<Self, String> {
        Self::open(ConfigDir::at(root), BridgeOptions::default())
    }
}

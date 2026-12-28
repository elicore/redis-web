//! Account records, Argon2id password hashing, roles and API tokens.

use crate::error::ApiError;
use crate::layout::{atomic_write, read_optional, ConfigDir};
use crate::rules::ServerRule;
use crate::wire::{BridgeAccount, BridgeRole, BridgeToken};
use argon2::password_hash::{
    rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString,
};
use argon2::Argon2;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Minimum password length accepted for new passwords.
pub const MIN_PASSWORD_LEN: usize = 8;

/// Unix timestamp in seconds.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Generates a random opaque token (URL-safe hex, 256 bits).
pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// SHA-256 hex digest, used to store tokens without keeping plaintext.
pub fn hash_token(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Hashes a password with Argon2id and a fresh random salt.
pub fn hash_password(password: &str) -> Result<String, String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|e| format!("password hash failed: {e}"))
}

/// Verifies a password against a stored Argon2id PHC string.
pub fn verify_password(hash: &str, password: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// Validates a new password (length and non-empty).
pub fn validate_password(password: &str) -> Result<(), ApiError> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(ApiError::BadRequest(format!(
            "password must be at least {MIN_PASSWORD_LEN} characters"
        )));
    }
    Ok(())
}

/// Validates a names list and account name.
pub fn validate_account_name(name: &str) -> Result<(), ApiError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(ApiError::BadRequest("account name is required".to_string()));
    }
    if trimmed != name || trimmed.contains('/') || trimmed.chars().any(char::is_control) {
        return Err(ApiError::BadRequest("invalid account name".to_string()));
    }
    Ok(())
}

/// Validates every server rule in a list, returning 400 on a bad rule.
pub fn validate_rules(rules: &[String]) -> Result<(), ApiError> {
    for rule in rules {
        ServerRule::parse(rule).map_err(ApiError::BadRequest)?;
    }
    Ok(())
}

/// Stored account record (persisted; never serialized to API responses).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountRecord {
    pub name: String,
    pub role: BridgeRole,
    #[serde(default)]
    pub password_hash: Option<String>,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub servers: Option<Vec<String>>,
    #[serde(default)]
    pub tokens: Vec<TokenRecord>,
    #[serde(default)]
    pub created_at: u64,
}

impl AccountRecord {
    /// Whether this account may sign in.
    pub fn is_active(&self) -> bool {
        !self.disabled && !self.locked
    }

    /// Whether this account is an enabled administrator.
    pub fn is_enabled_admin(&self) -> bool {
        self.role == BridgeRole::Admin && self.is_active()
    }

    /// Public API view; never includes the password hash or token hashes.
    pub fn to_bridge(&self) -> BridgeAccount {
        BridgeAccount {
            name: self.name.clone(),
            role: self.role,
            disabled: self.disabled,
            locked: self.locked,
            has_password: self.password_hash.is_some(),
            servers: self.servers.clone(),
            tokens: self
                .tokens
                .iter()
                .map(|t| BridgeToken {
                    name: t.name.clone(),
                    expires_at: t.expires_at,
                    created_at: t.created_at,
                })
                .collect(),
            created_at: self.created_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenRecord {
    pub name: String,
    pub token_hash: String,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub created_at: u64,
}

impl TokenRecord {
    pub fn is_expired(&self, now: u64) -> bool {
        self.expires_at.is_some_and(|exp| exp <= now)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetupTokenRecord {
    pub token_hash: String,
    #[serde(default)]
    pub created_at: u64,
}

#[derive(Clone)]
pub struct Accounts {
    dir: ConfigDir,
    records: Arc<Mutex<HashMap<String, AccountRecord>>>,
}

impl Accounts {
    pub fn open(dir: &ConfigDir) -> Result<Self, String> {
        dir.ensure()?;
        let records = match read_optional(&dir.accounts_path())? {
            Some(bytes) if !bytes.is_empty() => serde_json::from_slice(&bytes)
                .map_err(|e| format!("cannot parse {}: {e}", dir.accounts_path().display()))?,
            _ => HashMap::new(),
        };
        Ok(Self {
            dir: dir.clone(),
            records: Arc::new(Mutex::new(records)),
        })
    }

    pub fn dir(&self) -> &ConfigDir {
        &self.dir
    }

    fn save_locked(&self, records: &HashMap<String, AccountRecord>) -> Result<(), ApiError> {
        let bytes = serde_json::to_vec_pretty(records)
            .map_err(|e| ApiError::Upstream(format!("cannot encode accounts: {e}")))?;
        atomic_write(&self.dir.accounts_path(), &bytes, None)
            .map_err(|e| ApiError::Upstream(format!("cannot save accounts: {e}")))
    }

    pub fn get(&self, name: &str) -> Option<AccountRecord> {
        self.records
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(name)
            .cloned()
    }

    pub fn exists(&self, name: &str) -> bool {
        self.records
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(name)
    }

    pub fn count(&self) -> usize {
        self.records.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn list(&self) -> Vec<AccountRecord> {
        let mut records: Vec<_> = self
            .records
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect();
        records.sort_by(|a, b| a.name.cmp(&b.name));
        records
    }

    /// Whether any administrator account exists (setup is closed when true).
    pub fn has_admin(&self) -> bool {
        self.records
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .any(|record| record.role == BridgeRole::Admin)
    }

    /// Count of administrators that are neither disabled nor locked.
    pub fn enabled_admin_count(&self) -> usize {
        self.records
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .filter(|record| record.is_enabled_admin())
            .count()
    }

    /// Verifies `password` against the account's stored Argon2id hash.
    pub fn check_password(&self, name: &str, password: &str) -> bool {
        self.get(name)
            .and_then(|record| record.password_hash)
            .is_some_and(|hash| verify_password(&hash, password))
    }

    pub fn create(
        &self,
        name: &str,
        password: Option<&str>,
        role: BridgeRole,
        servers: Option<Vec<String>>,
    ) -> Result<AccountRecord, ApiError> {
        let password_hash = match password {
            Some(password) => Some(hash_password(password).map_err(ApiError::Upstream)?),
            None => None,
        };
        self.create_with_hash(name, password_hash, role, servers)
    }

    pub fn create_with_hash(
        &self,
        name: &str,
        password_hash: Option<String>,
        role: BridgeRole,
        servers: Option<Vec<String>>,
    ) -> Result<AccountRecord, ApiError> {
        validate_account_name(name)?;
        if let Some(rules) = &servers {
            validate_rules(rules)?;
        }
        let mut guard = self.records.lock().unwrap_or_else(|p| p.into_inner());
        if guard.contains_key(name) {
            return Err(ApiError::Conflict(format!(
                "account '{name}' already exists"
            )));
        }
        let record = AccountRecord {
            name: name.to_string(),
            role,
            password_hash,
            disabled: false,
            locked: false,
            servers,
            tokens: Vec::new(),
            created_at: now_secs(),
        };
        guard.insert(name.to_string(), record.clone());
        self.save_locked(&guard)?;
        Ok(record)
    }

    /// Applies an admin change to an existing account with last-admin protection.
    pub fn update<F>(&self, name: &str, mutate: F) -> Result<AccountRecord, ApiError>
    where
        F: FnOnce(&mut AccountRecord) -> Result<(), ApiError>,
    {
        let mut guard = self.records.lock().unwrap_or_else(|p| p.into_inner());
        let Some(current) = guard.get(name).cloned() else {
            return Err(ApiError::NotFound(format!("no account named '{name}'")));
        };
        let was_enabled_admin = current.is_enabled_admin();
        let mut updated = current;
        mutate(&mut updated)?;
        updated.name = name.to_string();
        if updated.servers.is_some() {
            // Validation is performed by callers; re-check here as a guard.
            let rules = updated.servers.clone().unwrap_or_default();
            validate_rules(&rules)?;
        }
        if was_enabled_admin && !updated.is_enabled_admin() {
            let admins = guard.values().filter(|r| r.is_enabled_admin()).count();
            if admins <= 1 {
                return Err(ApiError::Conflict(
                    "cannot remove the last enabled administrator".to_string(),
                ));
            }
        }
        guard.insert(name.to_string(), updated.clone());
        self.save_locked(&guard)?;
        Ok(updated)
    }

    pub fn delete(&self, name: &str) -> Result<AccountRecord, ApiError> {
        let mut guard = self.records.lock().unwrap_or_else(|p| p.into_inner());
        let Some(current) = guard.get(name).cloned() else {
            return Err(ApiError::NotFound(format!("no account named '{name}'")));
        };
        if current.is_enabled_admin() {
            let admins = guard.values().filter(|r| r.is_enabled_admin()).count();
            if admins <= 1 {
                return Err(ApiError::Conflict(
                    "cannot delete the last enabled administrator".to_string(),
                ));
            }
        }
        guard.remove(name);
        self.save_locked(&guard)?;
        Ok(current)
    }

    /// Sets a new Argon2id password hash for an account.
    pub fn set_password_hash(
        &self,
        name: &str,
        hash: Option<String>,
    ) -> Result<AccountRecord, ApiError> {
        self.update(name, |record| {
            record.password_hash = hash;
            Ok(())
        })
    }

    /// Promotes/updates an account during setup.
    pub fn promote_to_admin(
        &self,
        name: &str,
        password_hash: String,
    ) -> Result<AccountRecord, ApiError> {
        let mut guard = self.records.lock().unwrap_or_else(|p| p.into_inner());
        let record = if let Some(existing) = guard.get_mut(name) {
            existing.role = BridgeRole::Admin;
            existing.password_hash = Some(password_hash);
            existing.disabled = false;
            existing.locked = false;
            existing.servers = None;
            existing.clone()
        } else {
            validate_account_name(name)?;
            let record = AccountRecord {
                name: name.to_string(),
                role: BridgeRole::Admin,
                password_hash: Some(password_hash),
                disabled: false,
                locked: false,
                servers: None,
                tokens: Vec::new(),
                created_at: now_secs(),
            };
            guard.insert(name.to_string(), record.clone());
            record
        };
        self.save_locked(&guard)?;
        Ok(record)
    }

    /// Issues a new API token for `account`, storing only its SHA-256 hash.
    /// Returns the plaintext token and the token metadata.
    pub fn issue_token(
        &self,
        account: &str,
        token_name: &str,
        expires_at: Option<u64>,
    ) -> Result<(String, TokenRecord), ApiError> {
        let token_name = token_name.trim();
        if token_name.is_empty() {
            return Err(ApiError::BadRequest("token name is required".to_string()));
        }
        let mut guard = self.records.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = guard.get_mut(account) else {
            return Err(ApiError::NotFound(format!("no account named '{account}'")));
        };
        if record.tokens.iter().any(|t| t.name == token_name) {
            return Err(ApiError::Conflict(format!(
                "token '{token_name}' already exists"
            )));
        }
        let plaintext = format!("zbt_{}", random_token());
        let token = TokenRecord {
            name: token_name.to_string(),
            token_hash: hash_token(&plaintext),
            expires_at,
            created_at: now_secs(),
        };
        record.tokens.push(token.clone());
        self.save_locked(&guard)?;
        Ok((plaintext, token))
    }

    /// Revokes an account's token by its name.
    pub fn revoke_token(&self, account: &str, token_name: &str) -> Result<(), ApiError> {
        let mut guard = self.records.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = guard.get_mut(account) else {
            return Err(ApiError::NotFound(format!("no account named '{account}'")));
        };
        let before = record.tokens.len();
        record.tokens.retain(|t| t.name != token_name);
        if record.tokens.len() == before {
            return Err(ApiError::NotFound(format!(
                "no token named '{token_name}' on account '{account}'"
            )));
        }
        self.save_locked(&guard)?;
        Ok(())
    }

    /// Finds the account and token matching a plaintext bearer token.
    pub fn find_token(&self, plaintext: &str) -> Option<(AccountRecord, TokenRecord)> {
        let hash = hash_token(plaintext);
        let now = now_secs();
        let guard = self.records.lock().unwrap_or_else(|p| p.into_inner());
        for record in guard.values() {
            if let Some(token) = record
                .tokens
                .iter()
                .find(|t| t.token_hash == hash && !t.is_expired(now))
            {
                return Some((record.clone(), token.clone()));
            }
        }
        None
    }
}

// --- persisted state helpers shared by invites and signups --------------------

/// A persisted login session. Only the SHA-256 hash of the cookie token is stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginSession {
    pub token_hash: String,
    pub account: String,
    pub created_at: u64,
    pub last_seen: u64,
    #[serde(default)]
    pub remember: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredInvite {
    pub invite: crate::wire::BridgeInvite,
    pub code_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredSignup {
    pub signup: crate::wire::BridgeSignup,
    pub password_hash: String,
}

pub fn load_list<T: for<'de> Deserialize<'de>>(path: &std::path::Path) -> Result<Vec<T>, String> {
    match read_optional(path)? {
        Some(bytes) if !bytes.is_empty() => serde_json::from_slice(&bytes)
            .map_err(|e| format!("cannot parse {}: {e}", path.display())),
        _ => Ok(Vec::new()),
    }
}

pub fn save_list<T: Serialize>(path: &std::path::Path, items: &[T]) -> Result<(), ApiError> {
    let bytes = serde_json::to_vec_pretty(items)
        .map_err(|e| ApiError::Upstream(format!("cannot encode state: {e}")))?;
    atomic_write(path, &bytes, None)
        .map_err(|e| ApiError::Upstream(format!("cannot save state: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argon2_hash_and_verify_round_trip() {
        let hash = hash_password("correct horse battery").unwrap();
        assert!(hash.starts_with("$argon2id$"));
        assert!(verify_password(&hash, "correct horse battery"));
        assert!(!verify_password(&hash, "wrong password"));
        assert!(!verify_password("not-a-hash", "whatever"));
    }

    #[test]
    fn create_persists_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let layout = ConfigDir::at(dir.path());
        let accounts = Accounts::open(&layout).unwrap();
        assert_eq!(accounts.count(), 0);
        let record = accounts
            .create("alice", Some("password123"), BridgeRole::Admin, None)
            .unwrap();
        assert!(record
            .password_hash
            .as_deref()
            .unwrap()
            .starts_with("$argon2id$"));
        assert!(accounts.check_password("alice", "password123"));
        assert!(!accounts.check_password("alice", "nope"));
        assert!(!accounts.check_password("nobody", "password123"));

        let reopened = Accounts::open(&layout).unwrap();
        assert_eq!(reopened.count(), 1);
        assert!(reopened.exists("alice"));
        assert!(reopened.get("alice").unwrap().is_enabled_admin());
    }

    #[test]
    fn duplicate_create_is_conflict_and_bad_rules_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let layout = ConfigDir::at(dir.path());
        let accounts = Accounts::open(&layout).unwrap();
        accounts
            .create("alice", Some("password123"), BridgeRole::Full, None)
            .unwrap();
        let err = accounts
            .create("alice", Some("password123"), BridgeRole::Full, None)
            .unwrap_err();
        assert!(matches!(err, ApiError::Conflict(_)));
        let err = accounts
            .create(
                "bob",
                Some("password123"),
                BridgeRole::Full,
                Some(vec![":ro".to_string()]),
            )
            .unwrap_err();
        assert!(matches!(err, ApiError::BadRequest(_)));
    }

    #[test]
    fn tokens_store_only_hash_and_detect_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let layout = ConfigDir::at(dir.path());
        let accounts = Accounts::open(&layout).unwrap();
        accounts
            .create("alice", Some("password123"), BridgeRole::Full, None)
            .unwrap();
        let (token, record) = accounts.issue_token("alice", "ci", None).unwrap();
        assert!(!record.token_hash.contains(&token));
        let stored = accounts.get("alice").unwrap();
        assert_eq!(stored.tokens[0].token_hash, hash_token(&token));
        assert!(accounts.find_token(&token).is_some());

        let dup = accounts.issue_token("alice", "ci", None).unwrap_err();
        assert!(matches!(dup, ApiError::Conflict(_)));

        let (expired, _) = accounts
            .issue_token("alice", "old", Some(now_secs().saturating_sub(1)))
            .unwrap();
        assert!(accounts.find_token(&expired).is_none());

        accounts.revoke_token("alice", "ci").unwrap();
        assert!(accounts.find_token(&token).is_none());
        assert!(matches!(
            accounts.revoke_token("alice", "ci").unwrap_err(),
            ApiError::NotFound(_)
        ));
    }

    #[test]
    fn bridge_account_never_contains_hash() {
        let dir = tempfile::tempdir().unwrap();
        let layout = ConfigDir::at(dir.path());
        let accounts = Accounts::open(&layout).unwrap();
        let record = accounts
            .create("alice", Some("password123"), BridgeRole::Admin, None)
            .unwrap();
        let wire = serde_json::to_value(record.to_bridge()).unwrap();
        assert_eq!(wire["has_password"], true);
        assert!(wire.get("password_hash").is_none());
        assert!(!serde_json::to_string(&wire).unwrap().contains("argon2"));
    }

    #[test]
    fn last_enabled_admin_cannot_be_demoted_or_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let layout = ConfigDir::at(dir.path());
        let accounts = Accounts::open(&layout).unwrap();
        accounts
            .create("admin", Some("password123"), BridgeRole::Admin, None)
            .unwrap();
        let err = accounts
            .update("admin", |r| {
                r.role = BridgeRole::Full;
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(err, ApiError::Conflict(_)));
        let err = accounts.delete("admin").unwrap_err();
        assert!(matches!(err, ApiError::Conflict(_)));

        accounts
            .create("admin2", Some("password123"), BridgeRole::Admin, None)
            .unwrap();
        accounts
            .update("admin", |r| {
                r.role = BridgeRole::Full;
                Ok(())
            })
            .unwrap();
        assert_eq!(accounts.enabled_admin_count(), 1);
    }

    #[test]
    fn setup_token_file_helper_hashes() {
        assert_eq!(hash_token("abc").len(), 64);
        assert_ne!(random_token(), random_token());
    }
}

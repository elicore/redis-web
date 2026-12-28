//! Account records, Argon2id password hashing, roles and API tokens.
//!
//! Stub contract replaced by the accounts/auth worker.

use crate::error::ApiError;
use crate::layout::ConfigDir;
use crate::wire::BridgeRole;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenRecord {
    pub name: String,
    pub token_hash: String,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub created_at: u64,
}

#[derive(Clone)]
pub struct Accounts {
    _dir: ConfigDir,
    records: std::sync::Arc<Mutex<HashMap<String, AccountRecord>>>,
}

impl Accounts {
    pub fn open(dir: &ConfigDir) -> Result<Self, String> {
        dir.ensure()?;
        Ok(Self {
            _dir: dir.clone(),
            records: std::sync::Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn get(&self, name: &str) -> Option<AccountRecord> {
        self.records.lock().unwrap().get(name).cloned()
    }

    pub fn exists(&self, name: &str) -> bool {
        self.records.lock().unwrap().contains_key(name)
    }

    pub fn count(&self) -> usize {
        self.records.lock().unwrap().len()
    }

    pub fn check_password(&self, _name: &str, _password: &str) -> bool {
        false
    }

    pub fn create(
        &self,
        _name: &str,
        _password: Option<&str>,
        _role: BridgeRole,
        _servers: Option<Vec<String>>,
    ) -> Result<AccountRecord, ApiError> {
        Err(ApiError::NotFound("accounts not implemented".to_string()))
    }
}

//! Pinned per-caller Redis sessions with idle timeout and limits.

use crate::backend::Connection;
use std::time::Duration;

/// Idle timeout for a session connection.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Maximum sessions one account may hold.
pub const MAX_PER_ACCOUNT: usize = 8;
/// Maximum sessions across all accounts.
pub const MAX_TOTAL: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionsError {
    TooMany(String),
    Upstream(String),
}

#[derive(Clone, Default)]
pub struct Sessions;

impl Sessions {
    pub fn new() -> Self {
        Self
    }

    pub async fn open(
        &self,
        _account: &str,
        _server_id: &str,
        _db: usize,
        _conn: Box<dyn Connection>,
    ) -> Result<String, SessionsError> {
        Err(SessionsError::Upstream("sessions not implemented".to_string()))
    }

    pub async fn close(&self, _token: &str, _account: &str) -> bool {
        false
    }

    pub async fn close_server(&self, _server_id: &str) -> usize {
        0
    }

    pub async fn sweep(&self) -> usize {
        0
    }
}

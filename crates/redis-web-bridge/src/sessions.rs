//! Pinned per-caller Redis sessions with idle timeout and limits.

use crate::backend::Connection;
use redis::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionRunError {
    Unknown,
    Upstream(String),
}

struct Entry {
    account: String,
    server_id: String,
    db: usize,
    last_used: Instant,
    conn: Arc<Mutex<Box<dyn Connection>>>,
}

#[derive(Clone)]
pub struct Sessions {
    entries: Arc<Mutex<HashMap<String, Entry>>>,
    idle_timeout: Duration,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            idle_timeout: IDLE_TIMEOUT,
        }
    }
}

impl Sessions {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn with_idle_timeout(idle_timeout: Duration) -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            idle_timeout,
        }
    }

    pub fn check_counts(total: usize, mine: usize) -> Result<(), SessionsError> {
        if total >= MAX_TOTAL {
            return Err(SessionsError::TooMany(
                "too many active terminal sessions on this bridge; try again shortly".to_string(),
            ));
        }
        if mine >= MAX_PER_ACCOUNT {
            return Err(SessionsError::TooMany(
                "at most 8 terminal sessions at once; close one first".to_string(),
            ));
        }
        Ok(())
    }

    fn check_limits(guard: &HashMap<String, Entry>, account: &str) -> Result<(), SessionsError> {
        let mine = guard
            .values()
            .filter(|entry| entry.account == account)
            .count();
        Self::check_counts(guard.len(), mine)
    }

    pub async fn open(
        &self,
        account: &str,
        server_id: &str,
        db: usize,
        conn: Box<dyn Connection>,
    ) -> Result<String, SessionsError> {
        let mut guard = self.entries.lock().await;
        guard.retain(|_, entry| entry.last_used.elapsed() < self.idle_timeout);
        Self::check_limits(&guard, account)?;
        let token = uuid::Uuid::new_v4().simple().to_string();
        guard.insert(
            token.clone(),
            Entry {
                account: account.to_string(),
                server_id: server_id.to_string(),
                db,
                last_used: Instant::now(),
                conn: Arc::new(Mutex::new(conn)),
            },
        );
        Ok(token)
    }

    pub async fn close(&self, token: &str, account: &str) -> bool {
        let mut guard = self.entries.lock().await;
        let Some(entry) = guard.get(token) else {
            return false;
        };
        if entry.account != account {
            return false;
        }
        if entry.last_used.elapsed() >= self.idle_timeout {
            guard.remove(token);
            return false;
        }
        guard.remove(token).is_some()
    }

    pub async fn close_server(&self, server_id: &str) -> usize {
        let mut guard = self.entries.lock().await;
        let before = guard.len();
        guard.retain(|_, entry| entry.server_id != server_id);
        before - guard.len()
    }

    pub async fn sweep(&self) -> usize {
        let mut guard = self.entries.lock().await;
        let before = guard.len();
        guard.retain(|_, entry| entry.last_used.elapsed() < self.idle_timeout);
        before - guard.len()
    }

    pub async fn len(&self) -> usize {
        self.entries.lock().await.len()
    }

    pub async fn is_empty(&self) -> bool {
        self.entries.lock().await.is_empty()
    }

    async fn connection(
        &self,
        token: &str,
        account: &str,
        server_id: &str,
        db: usize,
    ) -> Option<Arc<Mutex<Box<dyn Connection>>>> {
        let mut guard = self.entries.lock().await;
        let entry = guard.get_mut(token)?;
        if entry.account != account || entry.server_id != server_id || entry.db != db {
            return None;
        }
        if entry.last_used.elapsed() >= self.idle_timeout {
            guard.remove(token);
            return None;
        }
        entry.last_used = Instant::now();
        Some(entry.conn.clone())
    }

    pub async fn exec(
        &self,
        token: &str,
        account: &str,
        server_id: &str,
        db: usize,
        args: &[Vec<u8>],
    ) -> Result<Value, SessionRunError> {
        let conn = self
            .connection(token, account, server_id, db)
            .await
            .ok_or(SessionRunError::Unknown)?;
        let mut guard = conn.lock().await;
        guard.exec(args).await.map_err(SessionRunError::Upstream)
    }

    pub async fn pipeline(
        &self,
        token: &str,
        account: &str,
        server_id: &str,
        db: usize,
        cmds: &[Vec<Vec<u8>>],
        atomic: bool,
    ) -> Result<Vec<Value>, SessionRunError> {
        let conn = self
            .connection(token, account, server_id, db)
            .await
            .ok_or(SessionRunError::Unknown)?;
        let mut guard = conn.lock().await;
        guard
            .pipeline(cmds, atomic)
            .await
            .map_err(SessionRunError::Upstream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::BoxFut;

    type Calls = Arc<std::sync::Mutex<Vec<Vec<String>>>>;

    struct EchoConnection {
        calls: Calls,
    }

    impl Connection for EchoConnection {
        fn exec<'a>(&'a mut self, args: &'a [Vec<u8>]) -> BoxFut<'a, Result<Value, String>> {
            let joined = args
                .iter()
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect::<Vec<_>>()
                .join(" ");
            self.calls.lock().unwrap().push(vec![joined]);
            Box::pin(async { Ok(Value::Okay) })
        }

        fn pipeline<'a>(
            &'a mut self,
            cmds: &'a [Vec<Vec<u8>>],
            _atomic: bool,
        ) -> BoxFut<'a, Result<Vec<Value>, String>> {
            for cmd in cmds {
                let joined = cmd
                    .iter()
                    .map(|a| String::from_utf8_lossy(a).into_owned())
                    .collect::<Vec<_>>()
                    .join(" ");
                self.calls.lock().unwrap().push(vec![joined]);
            }
            Box::pin(async { Ok(vec![Value::Okay; cmds.len()]) })
        }
    }

    fn echo_conn() -> (Box<dyn Connection>, Calls) {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            Box::new(EchoConnection {
                calls: calls.clone(),
            }),
            calls,
        )
    }

    #[tokio::test]
    async fn limits_per_account_and_total() {
        let sessions = Sessions::new();
        for _ in 0..MAX_PER_ACCOUNT {
            let (conn, _) = echo_conn();
            sessions.open("alice", "s1", 0, conn).await.unwrap();
        }
        let (conn, _) = echo_conn();
        assert!(matches!(
            sessions.open("alice", "s1", 0, conn).await,
            Err(SessionsError::TooMany(_))
        ));
        // Another account still has room.
        let (conn, _) = echo_conn();
        sessions.open("bob", "s1", 0, conn).await.unwrap();
        assert_eq!(sessions.len().await, MAX_PER_ACCOUNT + 1);
    }

    #[tokio::test]
    async fn total_limit_across_accounts() {
        let sessions = Sessions::new();
        for index in 0..MAX_TOTAL {
            let (conn, _) = echo_conn();
            sessions
                .open(&format!("user{index}"), "s1", 0, conn)
                .await
                .unwrap();
        }
        let (conn, _) = echo_conn();
        assert!(matches!(
            sessions.open("extra", "s1", 0, conn).await,
            Err(SessionsError::TooMany(_))
        ));
    }

    #[tokio::test]
    async fn close_requires_owner_and_is_idempotent() {
        let sessions = Sessions::new();
        let (conn, _) = echo_conn();
        let token = sessions.open("alice", "s1", 0, conn).await.unwrap();
        assert!(!sessions.close(&token, "bob").await);
        assert_eq!(sessions.len().await, 1);
        assert!(sessions.close(&token, "alice").await);
        assert!(!sessions.close(&token, "alice").await);
        assert!(!sessions.close("nope", "alice").await);
    }

    #[tokio::test]
    async fn close_server_drops_only_that_server() {
        let sessions = Sessions::new();
        let (c1, _) = echo_conn();
        let (c2, _) = echo_conn();
        let (c3, _) = echo_conn();
        sessions.open("alice", "s1", 0, c1).await.unwrap();
        sessions.open("alice", "s1", 1, c2).await.unwrap();
        sessions.open("bob", "s2", 0, c3).await.unwrap();
        assert_eq!(sessions.close_server("s1").await, 2);
        assert_eq!(sessions.len().await, 1);
        assert_eq!(sessions.close_server("s1").await, 0);
    }

    #[tokio::test]
    async fn idle_sessions_are_swept_and_refused() {
        let sessions = Sessions::with_idle_timeout(Duration::from_millis(30));
        let (conn, _) = echo_conn();
        let token = sessions.open("alice", "s1", 0, conn).await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        let (conn2, _) = echo_conn();
        let token2 = sessions.open("alice", "s1", 0, conn2).await.unwrap();
        // Opening swept the idle one.
        assert_eq!(sessions.len().await, 1);
        assert!(!sessions.close(&token, "alice").await);
        assert!(sessions.close(&token2, "alice").await);
        let (conn3, _) = echo_conn();
        sessions.open("alice", "s1", 0, conn3).await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(sessions.sweep().await, 1);
    }

    #[tokio::test]
    async fn exec_and_pipeline_check_owner_server_and_db() {
        let sessions = Sessions::new();
        let (conn, calls) = echo_conn();
        let token = sessions.open("alice", "s1", 2, conn).await.unwrap();
        let args = vec![b"GET".to_vec(), b"k".to_vec()];
        assert_eq!(
            sessions.exec(&token, "alice", "s1", 2, &args).await,
            Ok(Value::Okay)
        );
        let cmds = vec![
            args.clone(),
            vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()],
        ];
        assert_eq!(
            sessions
                .pipeline(&token, "alice", "s1", 2, &cmds, false)
                .await,
            Ok(vec![Value::Okay, Value::Okay])
        );
        assert_eq!(calls.lock().unwrap().len(), 3);
        assert_eq!(
            sessions.exec(&token, "bob", "s1", 2, &args).await,
            Err(SessionRunError::Unknown)
        );
        assert_eq!(
            sessions.exec(&token, "alice", "s2", 2, &args).await,
            Err(SessionRunError::Unknown)
        );
        assert_eq!(
            sessions.exec(&token, "alice", "s1", 0, &args).await,
            Err(SessionRunError::Unknown)
        );
        assert_eq!(
            sessions.exec("missing", "alice", "s1", 2, &args).await,
            Err(SessionRunError::Unknown)
        );
    }

    #[tokio::test]
    async fn running_an_expired_session_is_unknown_and_removes_it() {
        let sessions = Sessions::with_idle_timeout(Duration::from_millis(30));
        let (conn, _) = echo_conn();
        let token = sessions.open("alice", "s1", 0, conn).await.unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            sessions
                .exec(&token, "alice", "s1", 0, &[b"PING".to_vec()])
                .await,
            Err(SessionRunError::Unknown)
        );
        assert_eq!(sessions.len().await, 0);
    }
}

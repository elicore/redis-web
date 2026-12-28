//! Command danger classification, read-only enforcement, connection-state
//! guards and per-account write-unlock windows.

use crate::servers::ServerEntry;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long one unlock of a locked entry's writes lasts.
pub const WRITE_UNLOCK_SECS: u64 = 15 * 60;

/// What kind of confirmation dialog to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmStrictness {
    Click,
    TypeName,
}

impl ConfirmStrictness {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Click => "click",
            Self::TypeName => "type_name",
        }
    }
}

/// Categorical risk classification for a Redis command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DangerKind {
    FlushAll,
    FlushDb,
    ConfigSet,
    ConfigResetStat,
    ConfigRewrite,
    Debug,
    Shutdown,
    ScriptFlush,
    FunctionDelete,
    MemoryPurge,
    SwapDb,
    ClusterReset,
    Replication,
    KeysGlob,
    BatchDelete { count: usize },
    GenericWrite,
    WriteLocked,
    Script,
}

impl DangerKind {
    pub fn i18n_key(&self) -> &'static str {
        match self {
            Self::FlushAll => "danger.flushall",
            Self::FlushDb => "danger.flushdb",
            Self::ConfigSet => "danger.config_set",
            Self::ConfigResetStat => "danger.config_resetstat",
            Self::ConfigRewrite => "danger.config_rewrite",
            Self::Debug => "danger.debug",
            Self::Shutdown => "danger.shutdown",
            Self::ScriptFlush => "danger.script_flush",
            Self::FunctionDelete => "danger.function_delete",
            Self::MemoryPurge => "danger.memory_purge",
            Self::SwapDb => "danger.swapdb",
            Self::ClusterReset => "danger.cluster_reset",
            Self::Replication => "danger.replication",
            Self::KeysGlob => "danger.keys_glob",
            Self::BatchDelete { .. } => "danger.batch_delete",
            Self::GenericWrite => "danger.generic_write",
            Self::WriteLocked => "danger.write_locked",
            Self::Script => "danger.script",
        }
    }

    pub fn is_destructive(&self) -> bool {
        matches!(
            self,
            Self::FlushAll
                | Self::FlushDb
                | Self::Shutdown
                | Self::ClusterReset
                | Self::Replication
                | Self::Debug
                | Self::ScriptFlush
                | Self::FunctionDelete
                | Self::SwapDb
                | Self::Script
        )
    }
}

/// Result of judging one command before forwarding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Deny,
    Confirm {
        kind: DangerKind,
        strictness: ConfirmStrictness,
    },
    Confirmed {
        kind: DangerKind,
        strictness: ConfirmStrictness,
    },
}

/// Open write windows: `(account, server_id)` until when.
#[derive(Default)]
pub struct Unlocks {
    windows: Mutex<HashMap<(String, String), Instant>>,
}

impl Unlocks {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn unlock(&self, account: &str, server_id: &str) -> Duration {
        let window = Duration::from_secs(WRITE_UNLOCK_SECS);
        self.windows
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert((account.to_string(), server_id.to_string()), Instant::now() + window);
        window
    }

    pub fn lock(&self, account: &str, server_id: &str) -> bool {
        self.windows
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&(account.to_string(), server_id.to_string()))
            .is_some_and(|until| until > Instant::now())
    }

    pub fn active(&self, account: &str, server_id: &str) -> bool {
        self.windows
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&(account.to_string(), server_id.to_string()))
            .is_some_and(|until| *until > Instant::now())
    }

    pub fn sweep(&self) -> usize {
        let mut windows = self.windows.lock().unwrap_or_else(|p| p.into_inner());
        let before = windows.len();
        let now = Instant::now();
        windows.retain(|_, until| *until > now);
        before - windows.len()
    }
}

/// Whether `args` would change or hold the connection it runs on.
pub fn holds_connection(_args: &[Vec<u8>]) -> bool {
    false
}

/// Judges a single decoded command for `server`.
pub fn check(
    _server: &ServerEntry,
    _args: &[Vec<u8>],
    _confirm: Option<&str>,
    _read_only: bool,
    _unlocked: bool,
    _typed: bool,
) -> Verdict {
    Verdict::Allow
}

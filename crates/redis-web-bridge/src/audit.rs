//! Minimal audit sink: appends JSON lines to an optional audit file.
//!
//! Full event taxonomy, retention and webhook delivery arrive with issue #97;
//! this keeps auth/policy call sites functional and testable before then.

use crate::layout::ConfigDir;
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Debug, Clone)]
pub struct AuditOrigin {
    pub peer: String,
    pub auth: Option<String>,
}

impl AuditOrigin {
    pub fn new(peer: Option<std::net::IpAddr>, auth: Option<&str>) -> Self {
        Self {
            peer: peer.map(|p| p.to_string()).unwrap_or_default(),
            auth: auth.map(str::to_string),
        }
    }
}

#[derive(Debug)]
pub struct Audit {
    path: Option<PathBuf>,
    lock: Mutex<()>,
}

impl Audit {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    pub fn open(dir: &ConfigDir, enabled: bool) -> Self {
        if enabled {
            Self::new(Some(dir.audit_path()))
        } else {
            Self::new(None)
        }
    }

    pub fn enabled(&self) -> bool {
        self.path.is_some()
    }

    /// Records an event. Failures are logged and never fail the request.
    pub fn record(&self, account: &str, origin: &AuditOrigin, event: &str, extra: Value) {
        let Some(path) = &self.path else {
            return;
        };
        let mut line = json!({
            "ts": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            "event": event,
            "account": account,
            "peer": origin.peer,
        });
        if let Some(auth) = &origin.auth {
            line["auth"] = Value::String(auth.clone());
        }
        if let (Some(obj), Some(extra_obj)) = (line.as_object_mut(), extra.as_object()) {
            for (k, v) in extra_obj {
                obj.insert(k.clone(), v.clone());
            }
        }
        let _guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let result = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut file| writeln!(file, "{}", line));
        if let Err(error) = result {
            tracing::warn!(path = %path.display(), %error, "audit write failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_audit_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let layout = ConfigDir::at(dir.path());
        let audit = Audit::open(&layout, false);
        audit.record(
            "alice",
            &AuditOrigin::new(None, Some("cookie")),
            "login",
            json!({}),
        );
        assert!(!layout.audit_path().exists());
    }

    #[test]
    fn enabled_audit_appends_json_lines() {
        let dir = tempfile::tempdir().unwrap();
        let layout = ConfigDir::at(dir.path());
        let audit = Audit::open(&layout, true);
        audit.record(
            "alice",
            &AuditOrigin::new(Some("127.0.0.1".parse().unwrap()), Some("basic")),
            "login",
            json!({"ok": true}),
        );
        audit.record(
            "bob",
            &AuditOrigin::new(None, None),
            "login_failed",
            json!({}),
        );
        let content = std::fs::read_to_string(layout.audit_path()).unwrap();
        let lines: Vec<Value> = content
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["account"], "alice");
        assert_eq!(lines[0]["auth"], "basic");
        assert_eq!(lines[1]["event"], "login_failed");
    }
}

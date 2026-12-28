//! Local storage layout for the bridge.
//!
//! Mirrors zedis-bridge's config directory conventions: state lives in
//! `ZEDIS_CONFIG_DIR` (or `~/.config/zedis-bridge`), with atomic writes and
//! private permissions for secret-bearing files.

use std::fs;
use std::path::{Path, PathBuf};

/// Resolved config/state directory.
#[derive(Debug, Clone)]
pub struct ConfigDir {
    root: PathBuf,
}

impl ConfigDir {
    pub fn from_env() -> Result<Self, String> {
        if let Ok(dir) = std::env::var("ZEDIS_CONFIG_DIR") {
            if dir.trim().is_empty() {
                return Err("ZEDIS_CONFIG_DIR is empty".to_string());
            }
            return Ok(Self {
                root: PathBuf::from(dir),
            });
        }
        let home = std::env::var("HOME")
            .map_err(|_| "HOME is not set and ZEDIS_CONFIG_DIR is unset".to_string())?;
        Ok(Self {
            root: PathBuf::from(home).join(".config").join("zedis-bridge"),
        })
    }

    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Ensures the directory exists with 0700 permissions on Unix.
    pub fn ensure(&self) -> Result<(), String> {
        fs::create_dir_all(&self.root)
            .map_err(|e| format!("cannot create config dir {}: {e}", self.root.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700));
        }
        Ok(())
    }

    pub fn master_key_path(&self) -> PathBuf {
        self.root.join("master.key")
    }

    pub fn servers_path(&self) -> PathBuf {
        self.root.join("redis-servers.toml")
    }

    pub fn accounts_path(&self) -> PathBuf {
        self.root.join("accounts.json")
    }

    pub fn invites_path(&self) -> PathBuf {
        self.root.join("invites.json")
    }

    pub fn signups_path(&self) -> PathBuf {
        self.root.join("signups.json")
    }

    pub fn setup_path(&self) -> PathBuf {
        self.root.join("setup.json")
    }

    pub fn logins_path(&self) -> PathBuf {
        self.root.join("logins.json")
    }

    pub fn audit_path(&self) -> PathBuf {
        self.root.join("audit.jsonl")
    }
}

/// Writes `bytes` to `path` atomically (temp file in the same directory, then
/// rename) with the requested permission bits (default 0600).
pub fn atomic_write(path: &Path, bytes: &[u8], mode: Option<u32>) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("path {} has no parent directory", path.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("cannot create directory {}: {e}", parent.display()))?;
    let tmp = temp_path(path);
    fs::write(&tmp, bytes).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = mode.unwrap_or(0o600);
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))
            .map_err(|e| format!("cannot set permissions on {}: {e}", tmp.display()))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    fs::rename(&tmp, path).map_err(|e| format!("cannot replace {}: {e}", path.display()))?;
    Ok(())
}

fn temp_path(path: &Path) -> PathBuf {
    let extension = format!(
        "{}.tmp-{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("state"),
        uuid::Uuid::new_v4()
    );
    path.with_file_name(extension)
}

/// Reads a file if present, returning `Ok(None)` when it does not exist.
pub fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("cannot read {}: {error}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at_uses_given_root_and_paths_are_under_it() {
        let dir = tempfile::tempdir().unwrap();
        let layout = ConfigDir::at(dir.path());
        assert!(layout.servers_path().starts_with(dir.path()));
        assert_eq!(
            layout.servers_path().file_name().unwrap(),
            "redis-servers.toml"
        );
        assert_eq!(layout.master_key_path().file_name().unwrap(), "master.key");
    }

    #[test]
    fn env_override_wins() {
        std::env::set_var("ZEDIS_CONFIG_DIR", "/tmp/zedis-bridge-test-dir");
        let layout = ConfigDir::from_env().unwrap();
        assert_eq!(layout.root(), Path::new("/tmp/zedis-bridge-test-dir"));
        std::env::remove_var("ZEDIS_CONFIG_DIR");
    }

    #[test]
    fn atomic_write_round_trips_and_sets_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        atomic_write(&path, b"{\"a\":1}", None).unwrap();
        assert_eq!(read_optional(&path).unwrap().unwrap(), b"{\"a\":1}");
        atomic_write(&path, b"{\"a\":2}", None).unwrap();
        assert_eq!(read_optional(&path).unwrap().unwrap(), b"{\"a\":2}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn read_optional_missing_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_optional(&dir.path().join("missing"))
            .unwrap()
            .is_none());
    }

    #[test]
    fn ensure_creates_directory() {
        let dir = tempfile::tempdir().unwrap();
        let nested = ConfigDir::at(dir.path().join("nested/deep"));
        nested.ensure().unwrap();
        assert!(nested.root().is_dir());
    }
}

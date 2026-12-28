//! Per-account server visibility rules (`name`, glob, `id:<id>`, `:ro`).

use crate::auth::AuthAccount;
use crate::servers::ServerEntry;

/// One rule from an account's `servers` list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRule {
    target: String,
    read_only: bool,
}

impl ServerRule {
    /// Parses `"prod-*"`, `"staging"`, `"id:<id>"`, with optional `:ro` suffix.
    pub fn parse(text: &str) -> Result<Self, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("empty server rule".to_string());
        }
        let (target, read_only) = match trimmed.strip_suffix(":ro") {
            Some(rest) => (rest.trim(), true),
            None => (trimmed, false),
        };
        if target.is_empty() {
            return Err(format!("invalid server rule '{text}'"));
        }
        if let Some(id) = target.strip_prefix("id:") {
            if id.trim().is_empty() {
                return Err(format!("invalid server rule '{text}': empty id"));
            }
        }
        Ok(Self {
            target: target.to_string(),
            read_only,
        })
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Matches a server entry by id (`id:<id>`) or by name/glob.
    pub fn matches(&self, server: &ServerEntry) -> bool {
        if let Some(id) = self.target.strip_prefix("id:") {
            return server.id == id.trim();
        }
        glob_match(&self.target, &server.name)
    }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    // Simple `*` wildcard match; no other metacharacters.
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let mut rest = text;
    if let Some(first) = parts.first() {
        if !first.is_empty() {
            if let Some(after) = rest.strip_prefix(first) {
                rest = after;
            } else {
                return false;
            }
        }
    }
    for (index, part) in parts.iter().enumerate().skip(1) {
        if part.is_empty() {
            continue;
        }
        let is_last = index == parts.len() - 1;
        if is_last {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(pos) => rest = &rest[pos + part.len()..],
            None => return false,
        }
    }
    true
}

/// Whether `account` may see `server`. `servers: None` means every server.
pub fn visible(account: &AuthAccount, server: &ServerEntry) -> bool {
    let Some(rules) = &account.servers else {
        return true;
    };
    if rules.is_empty() {
        return true;
    }
    rules.iter().any(|text| {
        ServerRule::parse(text)
            .map(|rule| rule.matches(server))
            .unwrap_or(false)
    })
}

/// Whether writes are refused for `account` on `server`. Role `read_only`
/// always refuses; a matching `:ro` rule refuses unless another matching rule
/// grants write access (write wins).
pub fn is_read_only_on(account: &AuthAccount, server: &ServerEntry) -> bool {
    if account.role == crate::wire::BridgeRole::ReadOnly {
        return true;
    }
    let Some(rules) = &account.servers else {
        return false;
    };
    let mut matched = false;
    let mut read_only = false;
    let mut write_granted = false;
    for text in rules {
        let Ok(rule) = ServerRule::parse(text) else {
            continue;
        };
        if rule.matches(server) {
            matched = true;
            if rule.read_only {
                if !write_granted {
                    read_only = true;
                }
            } else {
                write_granted = true;
                read_only = false; // write wins when several rules match
            }
        }
    }
    if !matched {
        // An account with rules cannot write on a server no rule grants.
        return !rules.is_empty();
    }
    read_only
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::BridgeRole;

    fn server(id: &str, name: &str) -> ServerEntry {
        ServerEntry {
            id: id.to_string(),
            name: name.to_string(),
            host: "127.0.0.1".to_string(),
            port: 6379,
            ..Default::default()
        }
    }

    fn account(role: BridgeRole, servers: Option<Vec<&str>>) -> AuthAccount {
        AuthAccount {
            name: "alice".to_string(),
            role,
            servers: servers.map(|v| v.iter().map(|s| s.to_string()).collect()),
            proxy: false,
            token: None,
        }
    }

    #[test]
    fn parses_name_glob_id_and_ro() {
        let rule = ServerRule::parse("prod-*").unwrap();
        assert!(rule.matches(&server("1", "prod-1")));
        assert!(!rule.matches(&server("2", "staging")));
        let ro = ServerRule::parse("prod-*:ro").unwrap();
        assert!(ro.read_only());
        let by_id = ServerRule::parse("id:srv-2:ro").unwrap();
        assert!(by_id.matches(&server("srv-2", "whatever")));
        assert!(ServerRule::parse("").is_err());
        assert!(ServerRule::parse(":ro").is_err());
        assert!(ServerRule::parse("id:").is_err());
        assert!(ServerRule::parse("id:  :ro").is_err());
    }

    #[test]
    fn glob_matches_prefix_and_suffix() {
        let prefix = ServerRule::parse("prod-*").unwrap();
        assert!(prefix.matches(&server("1", "prod-")));
        assert!(!prefix.matches(&server("1", "myprod-1")));
        let suffix = ServerRule::parse("*-cache").unwrap();
        assert!(suffix.matches(&server("1", "a-cache")));
        assert!(!suffix.matches(&server("1", "a-cache-x")));
        let middle = ServerRule::parse("prod-*-eu").unwrap();
        assert!(middle.matches(&server("1", "prod-web-eu")));
        assert!(!middle.matches(&server("1", "prod-web-us")));
    }

    #[test]
    fn unmatched_rules_are_invisible_and_not_writable() {
        let who = account(BridgeRole::Full, Some(vec!["prod-*"]));
        let dev = server("9", "dev");
        assert!(!visible(&who, &dev));
        assert!(is_read_only_on(&who, &dev));
    }

    #[test]
    fn no_rules_sees_everything() {
        let who = account(BridgeRole::Full, None);
        assert!(visible(&who, &server("1", "anything")));
    }

    #[test]
    fn rules_filter_visibility() {
        let who = account(BridgeRole::Full, Some(vec!["prod-*", "staging"]));
        assert!(visible(&who, &server("1", "prod-1")));
        assert!(visible(&who, &server("2", "staging")));
        assert!(!visible(&who, &server("3", "dev")));
    }

    #[test]
    fn read_only_role_refuses_writes() {
        let who = account(BridgeRole::ReadOnly, None);
        assert!(is_read_only_on(&who, &server("1", "prod-1")));
    }

    #[test]
    fn ro_rule_refuses_writes_and_write_rule_wins() {
        let ro = account(BridgeRole::Full, Some(vec!["prod-*:ro"]));
        assert!(is_read_only_on(&ro, &server("1", "prod-1")));
        let write_wins = account(BridgeRole::Full, Some(vec!["prod-*", "prod-1:ro"]));
        assert!(!is_read_only_on(&write_wins, &server("1", "prod-1")));
    }
}

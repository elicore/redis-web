use crate::config::AclConfig;
use crate::interfaces::AuthContext;
use base64::{engine::general_purpose, Engine as _};
use std::net::IpAddr;
use subtle::ConstantTimeEq;

/// Error returned when an ACL rule cannot be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AclError(pub String);

pub struct Acl {
    rules: Vec<AclRule>,
    /// When an invalid config was passed to the infallible constructor, every
    /// command is denied rather than silently falling back to allow-all.
    deny_all: bool,
}

struct AclRule {
    ip_subnet: Option<ipnet::IpNet>,
    basic_auth: Option<String>,
    enabled: Vec<String>,
    disabled: Vec<String>,
}

fn command_matches(pattern: &str, command: &str) -> bool {
    pattern == "*" || pattern.eq_ignore_ascii_case(command)
}

fn basic_auth_matches(auth_header: Option<&str>, required: &str) -> bool {
    let Some(auth_val) = auth_header else {
        return false;
    };
    let Some(stripped) = auth_val.strip_prefix("Basic ") else {
        return false;
    };
    let Ok(decoded) = general_purpose::STANDARD.decode(stripped) else {
        return false;
    };
    constant_time_eq(&decoded, required.as_bytes())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.ct_eq(right).into()
}

impl Acl {
    /// Builds an ACL from config, rejecting unparseable IP/CIDR values.
    pub fn try_new(config: Option<Vec<AclConfig>>) -> Result<Self, AclError> {
        let mut rules = Vec::new();
        if let Some(configs) = config {
            for (index, c) in configs.into_iter().enumerate() {
                let ip_subnet = match c.ip {
                    None => None,
                    Some(ip) => Some(ip.parse().map_err(|_| {
                        AclError(format!(
                            "invalid acl[{index}].ip value '{ip}': expected an IP address or CIDR"
                        ))
                    })?),
                };
                rules.push(AclRule {
                    ip_subnet,
                    basic_auth: c.http_basic_auth,
                    enabled: c.enabled.unwrap_or_default(),
                    disabled: c.disabled.unwrap_or_default(),
                });
            }
        }
        Ok(Self {
            rules,
            deny_all: false,
        })
    }

    /// Infallible constructor kept for embedders. An invalid IP/CIDR produces
    /// an ACL that denies every command instead of failing open.
    pub fn new(config: Option<Vec<AclConfig>>) -> Self {
        match Self::try_new(config) {
            Ok(acl) => acl,
            Err(error) => {
                tracing::error!("Invalid ACL configuration: {}; denying all commands", error.0);
                Self {
                    rules: Vec::new(),
                    deny_all: true,
                }
            }
        }
    }

    pub fn check(&self, ip: IpAddr, command: &str, auth_header: Option<&str>) -> bool {
        if self.deny_all {
            return false;
        }
        if self.rules.is_empty() {
            return true; // No ACLs means everything is allowed (default)
        }

        // A conditional rule that explicitly grants a command claims it: a
        // caller that does not satisfy the rule's conditions cannot fall back
        // to the default allow for that command.
        let claimed_by_conditional = self.rules.iter().any(|rule| {
            rule.is_conditional() && rule.enabled.iter().any(|p| command_matches(p, command))
        });
        let mut allowed = !claimed_by_conditional;

        for rule in &self.rules {
            if !rule.matches(ip, auth_header) {
                continue;
            }

            for disabled_cmd in &rule.disabled {
                if command_matches(disabled_cmd, command) {
                    allowed = false;
                }
            }

            // Check enabled (supersedes disabled)
            for enabled_cmd in &rule.enabled {
                if command_matches(enabled_cmd, command) {
                    allowed = true;
                }
            }
        }

        allowed
    }

    pub fn check_auth(&self, auth: &AuthContext, command: &str) -> bool {
        self.check(auth.client_ip, command, auth.authorization.as_deref())
    }
}

impl AclRule {
    fn is_conditional(&self) -> bool {
        self.ip_subnet.is_some() || self.basic_auth.is_some()
    }

    fn matches(&self, ip: IpAddr, auth_header: Option<&str>) -> bool {
        if let Some(subnet) = &self.ip_subnet {
            if !subnet.contains(&ip) {
                return false;
            }
        }
        if let Some(required_auth) = &self.basic_auth {
            if !basic_auth_matches(auth_header, required_auth) {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(
        ip: Option<&str>,
        auth: Option<&str>,
        enabled: Option<&[&str]>,
        disabled: Option<&[&str]>,
    ) -> AclConfig {
        AclConfig {
            ip: ip.map(str::to_string),
            http_basic_auth: auth.map(str::to_string),
            enabled: enabled.map(|v| v.iter().map(|s| s.to_string()).collect()),
            disabled: disabled.map(|v| v.iter().map(|s| s.to_string()).collect()),
        }
    }

    fn basic(creds: &str) -> String {
        format!(
            "Basic {}",
            general_purpose::STANDARD.encode(creds.as_bytes())
        )
    }

    fn ip(last: u8) -> IpAddr {
        IpAddr::from([10, 0, 0, last])
    }

    #[test]
    fn no_acl_allows_all() {
        let acl = Acl::try_new(None).unwrap();
        assert!(acl.check(ip(1), "GET", None));
        assert!(acl.check(ip(1), "FLUSHALL", None));
    }

    #[test]
    fn empty_acl_list_allows_all() {
        let acl = Acl::try_new(Some(vec![])).unwrap();
        assert!(acl.check(ip(1), "GET", None));
    }

    #[test]
    fn unconditional_disable_rule_keeps_other_commands_allowed() {
        let acl = Acl::try_new(Some(vec![config(
            None,
            None,
            None,
            Some(&["DEBUG"]),
        )]))
        .unwrap();
        assert!(!acl.check(ip(1), "DEBUG", None));
        assert!(acl.check(ip(1), "GET", None));
    }

    #[test]
    fn webdis_sample_pattern_still_works() {
        let acl = Acl::try_new(Some(vec![
            config(None, None, None, Some(&["DEBUG"])),
            config(None, Some("user:password"), Some(&["DEBUG"]), None),
        ]))
        .unwrap();
        assert!(acl.check(ip(1), "GET", None));
        assert!(!acl.check(ip(1), "DEBUG", None));
        assert!(!acl.check(ip(1), "DEBUG", Some(&basic("user:wrong"))));
        assert!(acl.check(ip(1), "DEBUG", Some(&basic("user:password"))));
    }

    #[test]
    fn auth_only_rule_rejects_anonymous_and_wrong_password() {
        let acl = Acl::try_new(Some(vec![config(
            None,
            Some("u:p"),
            Some(&["GET"]),
            None,
        )]))
        .unwrap();
        assert!(!acl.check(ip(1), "GET", None));
        assert!(!acl.check(ip(1), "GET", Some(&basic("u:bad"))));
        assert!(acl.check(ip(1), "GET", Some(&basic("u:p"))));
    }

    #[test]
    fn ip_only_rule_rejects_other_ip() {
        let acl = Acl::try_new(Some(vec![config(
            Some("10.0.0.0/8"),
            None,
            Some(&["GET"]),
            None,
        )]))
        .unwrap();
        assert!(acl.check(ip(5), "GET", None));
        assert!(!acl.check(IpAddr::from([192, 168, 1, 1]), "GET", None));
    }

    #[test]
    fn disabled_then_enabled_ordering() {
        let acl = Acl::try_new(Some(vec![
            config(None, None, Some(&["*"]), Some(&["*"])),
            config(None, None, None, Some(&["PING"])),
        ]))
        .unwrap();
        assert!(acl.check(ip(1), "GET", None));
        assert!(!acl.check(ip(1), "PING", None));
    }

    #[test]
    fn invalid_cidr_is_rejected_by_try_new() {
        let err = Acl::try_new(Some(vec![config(
            Some("not-an-ip"),
            None,
            Some(&["GET"]),
            None,
        )]))
        .err()
        .expect("invalid CIDR must fail");
        assert!(err.0.contains("acl[0].ip"));
    }

    #[test]
    fn invalid_config_in_new_denies_all() {
        let acl = Acl::new(Some(vec![config(
            Some("not-an-ip"),
            None,
            Some(&["GET"]),
            None,
        )]));
        assert!(!acl.check(ip(1), "GET", None));
    }

    #[test]
    fn credentials_compared_constant_time() {
        let acl = Acl::try_new(Some(vec![config(
            None,
            Some("u:secret"),
            Some(&["GET"]),
            None,
        )]))
        .unwrap();
        assert!(!acl.check(ip(1), "GET", Some(&basic("u:secreX"))));
        assert!(acl.check(ip(1), "GET", Some(&basic("u:secret"))));
    }
}

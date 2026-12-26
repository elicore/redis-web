use crate::config::AclConfig;
use crate::interfaces::AuthContext;
use std::fmt;
use std::net::IpAddr;
use subtle::ConstantTimeEq;

pub struct Acl {
    rules: Vec<AclRule>,
}

struct AclRule {
    ip_subnet: Option<ipnet::IpNet>,
    basic_auth: Option<String>,
    enabled: Vec<String>,
    disabled: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AclError {
    InvalidIpOrCidr(String),
}

impl fmt::Display for AclError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AclError::InvalidIpOrCidr(value) => {
                write!(
                    f,
                    "invalid ACL ip value '{value}': expected an IP address or CIDR"
                )
            }
        }
    }
}

impl std::error::Error for AclError {}

impl Acl {
    /// Builds an ACL policy.
    ///
    /// Rules are evaluated in order. When at least one rule is configured, clients
    /// are denied unless a rule matches them. A matching rule allows commands by
    /// default, then applies its `disabled` and `enabled` command lists (later
    /// entries win). Use a catch-all `"disabled": ["*"]` rule first followed by
    /// explicit allow rules to build an allowlist.
    pub fn new(config: Option<Vec<AclConfig>>) -> Result<Self, AclError> {
        let mut rules = Vec::new();
        if let Some(configs) = config {
            for c in configs {
                let ip_subnet = match c.ip {
                    Some(ip) => Some(parse_ip_or_cidr(&ip)?),
                    None => None,
                };
                rules.push(AclRule {
                    ip_subnet,
                    basic_auth: c.http_basic_auth,
                    enabled: c.enabled.unwrap_or_default(),
                    disabled: c.disabled.unwrap_or_default(),
                });
            }
        }
        Ok(Self { rules })
    }

    pub fn check(&self, ip: IpAddr, command: &str, auth_header: Option<&str>) -> bool {
        self.check_optional_ip(Some(ip), command, auth_header)
    }

    fn check_optional_ip(
        &self,
        ip: Option<IpAddr>,
        command: &str,
        auth_header: Option<&str>,
    ) -> bool {
        if self.rules.is_empty() {
            return true; // No ACLs means everything is allowed (default)
        }

        let mut allowed = false;
        for rule in &self.rules {
            if !rule.matches(ip, auth_header) {
                continue;
            }

            allowed = true;

            // Check disabled first
            for disabled_cmd in &rule.disabled {
                if disabled_cmd == "*" || disabled_cmd.eq_ignore_ascii_case(command) {
                    allowed = false;
                }
            }

            // Check enabled (supersedes disabled)
            for enabled_cmd in &rule.enabled {
                if enabled_cmd == "*" || enabled_cmd.eq_ignore_ascii_case(command) {
                    allowed = true;
                }
            }
        }

        allowed
    }

    pub fn check_auth(&self, auth: &AuthContext, command: &str) -> bool {
        self.check_optional_ip(auth.client_ip, command, auth.authorization.as_deref())
    }
}

impl AclRule {
    fn matches(&self, ip: Option<IpAddr>, auth_header: Option<&str>) -> bool {
        if let Some(subnet) = &self.ip_subnet {
            let Some(ip) = ip else {
                return false;
            };
            if !subnet.contains(&ip) {
                return false;
            }
        }

        if let Some(required_auth) = &self.basic_auth {
            let Some(auth_val) = auth_header else {
                return false;
            };
            let Some(stripped) = auth_val.strip_prefix("Basic ") else {
                return false;
            };
            use base64::{engine::general_purpose, Engine as _};
            let Ok(decoded) = general_purpose::STANDARD.decode(stripped) else {
                return false;
            };
            let Ok(creds) = String::from_utf8(decoded) else {
                return false;
            };
            if !bool::from(creds.as_bytes().ct_eq(required_auth.as_bytes())) {
                return false;
            }
        }

        true
    }
}

fn parse_ip_or_cidr(value: &str) -> Result<ipnet::IpNet, AclError> {
    if let Ok(net) = value.parse::<ipnet::IpNet>() {
        return Ok(net);
    }
    match value.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => Ok(ipnet::IpNet::V4(
            ipnet::Ipv4Net::new(v4, 32).expect("32 is a valid IPv4 prefix"),
        )),
        Ok(IpAddr::V6(v6)) => Ok(ipnet::IpNet::V6(
            ipnet::Ipv6Net::new(v6, 128).expect("128 is a valid IPv6 prefix"),
        )),
        Err(_) => Err(AclError::InvalidIpOrCidr(value.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use serde_json::json;
    use std::net::Ipv4Addr;

    fn ip(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(a, b, c, d))
    }

    fn basic_auth(user: &str, password: &str) -> String {
        use base64::{engine::general_purpose, Engine as _};
        format!(
            "Basic {}",
            general_purpose::STANDARD.encode(format!("{user}:{password}"))
        )
    }

    fn rule(
        ip: Option<&str>,
        auth: Option<&str>,
        enabled: Option<&[&str]>,
        disabled: Option<&[&str]>,
    ) -> AclConfig {
        AclConfig {
            ip: ip.map(str::to_string),
            http_basic_auth: auth.map(str::to_string),
            enabled: enabled.map(|cmds| cmds.iter().map(|c| c.to_string()).collect()),
            disabled: disabled.map(|cmds| cmds.iter().map(|c| c.to_string()).collect()),
        }
    }

    #[test]
    fn auth_only_rule_denies_missing_or_wrong_password() {
        let acl = Acl::new(Some(vec![rule(
            None,
            Some("user:password"),
            Some(&["*"]),
            None,
        )]))
        .unwrap();

        assert!(!acl.check(ip(127, 0, 0, 1), "GET", None));
        assert!(!acl.check(ip(127, 0, 0, 1), "GET", Some(&basic_auth("user", "wrong"))));
        assert!(acl.check(
            ip(127, 0, 0, 1),
            "GET",
            Some(&basic_auth("user", "password"))
        ));
    }

    #[test]
    fn ip_only_rule_denies_non_matching_ip() {
        let acl = Acl::new(Some(vec![rule(
            Some("10.0.0.0/24"),
            None,
            Some(&["*"]),
            None,
        )]))
        .unwrap();

        assert!(!acl.check(ip(192, 168, 1, 10), "GET", None));
        assert!(acl.check(ip(10, 0, 0, 5), "GET", None));
    }

    #[test]
    fn matching_ip_with_wrong_password_is_denied() {
        let acl = Acl::new(Some(vec![rule(
            Some("10.0.0.0/24"),
            Some("user:password"),
            Some(&["*"]),
            None,
        )]))
        .unwrap();

        assert!(!acl.check(ip(10, 0, 0, 5), "GET", Some(&basic_auth("user", "wrong"))));
        assert!(!acl.check(ip(10, 0, 0, 5), "GET", None));
        assert!(acl.check(
            ip(10, 0, 0, 5),
            "GET",
            Some(&basic_auth("user", "password"))
        ));
    }

    #[test]
    fn invalid_cidr_errors_instead_of_matching_all() {
        let result = Acl::new(Some(vec![rule(
            Some("10.0.0.0/99"),
            None,
            Some(&["*"]),
            None,
        )]));
        assert!(matches!(result, Err(AclError::InvalidIpOrCidr(_))));

        let result = Acl::new(Some(vec![rule(
            Some("not-an-ip"),
            None,
            Some(&["*"]),
            None,
        )]));
        assert!(matches!(result, Err(AclError::InvalidIpOrCidr(_))));
    }

    #[test]
    fn config_load_rejects_invalid_acl_cidr() {
        let result = Config::from_value(json!({
            "acl": [
                { "ip": "10.0.0.0/99", "enabled": ["*"] }
            ]
        }));
        assert!(result.is_err());
    }

    #[test]
    fn matching_ip_and_credentials_allows_enabled_and_denies_disabled() {
        let acl = Acl::new(Some(vec![rule(
            Some("10.0.0.0/24"),
            Some("user:password"),
            Some(&["GET"]),
            Some(&["DEBUG"]),
        )]))
        .unwrap();
        let auth = basic_auth("user", "password");

        assert!(acl.check(ip(10, 0, 0, 5), "GET", Some(&auth)));
        assert!(!acl.check(ip(10, 0, 0, 5), "DEBUG", Some(&auth)));
    }

    #[test]
    fn disable_rule_then_allow_rule_supersedes_in_order() {
        let acl = Acl::new(Some(vec![
            rule(None, None, None, Some(&["DEBUG"])),
            rule(None, Some("user:password"), Some(&["DEBUG"]), None),
        ]))
        .unwrap();

        assert!(!acl.check(ip(127, 0, 0, 1), "DEBUG", None));
        assert!(acl.check(
            ip(127, 0, 0, 1),
            "DEBUG",
            Some(&basic_auth("user", "password"))
        ));
        assert!(acl.check(ip(127, 0, 0, 1), "GET", None));
    }

    #[test]
    fn no_rules_allows_all_commands() {
        let acl = Acl::new(None).unwrap();
        assert!(acl.check(ip(127, 0, 0, 1), "FLUSHALL", None));
    }

    #[test]
    fn unknown_client_ip_does_not_match_ip_rule() {
        let acl = Acl::new(Some(vec![rule(
            Some("127.0.0.1"),
            None,
            Some(&["*"]),
            None,
        )]))
        .unwrap();
        let auth = AuthContext {
            client_ip: None,
            authorization: None,
        };

        assert!(!acl.check_auth(&auth, "GET"));
    }
}

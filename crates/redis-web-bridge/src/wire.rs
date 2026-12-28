//! Shared serde wire contracts for the zedis-bridge `/v1/*` API.
//!
//! The type names and JSON shapes mirror `zedis-connection`'s
//! `bridge/wire.rs` and `bridge/accounts.rs` at contract version 0.20.0
//! (Apache-2.0). Unknown fields are ignored on deserialize, matching serde's
//! default used upstream.

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Contract version this crate targets.
pub const ZEDIS_BRIDGE_CONTRACT: &str = "0.20.0";

/// Largest request body accepted by the bridge (`DefaultBodyLimit`).
pub const BRIDGE_MAX_REQUEST_BYTES: usize = 2 * 1024 * 1024;

/// Largest value a page writes in one command: the request carries base64
/// inside JSON, so leave headroom for framing.
pub const BRIDGE_MAX_VALUE_BYTES: usize = BRIDGE_MAX_REQUEST_BYTES / 4 * 3 - 64 * 1024;

/// Base64 serde helper for raw byte vectors.
pub mod base64_bytes {
    use super::*;

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&B64.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        B64.decode(encoded.as_bytes())
            .map_err(serde::de::Error::custom)
    }
}

/// Distinguishes an omitted field (`None`) from an explicit JSON `null` (`Some(None)`).
pub fn double_option<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(deserializer).map(Some)
}

/// How a pipeline is framed, mirroring what redis-rs asks of a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PipelineSpec {
    /// Replies to discard before the interesting ones begin.
    pub offset: usize,
    /// Replies the caller wants.
    pub count: usize,
    /// Whether redis-rs wraps this in `MULTI`/`EXEC`.
    #[serde(default)]
    pub atomic: bool,
}

impl PipelineSpec {
    /// The framing redis-rs asks a connection for when it runs a pipeline of
    /// `len` commands: every reply, or — for a transaction, whose `MULTI` and
    /// `QUEUED`s arrive first — the single `EXEC` array.
    pub fn for_pipeline(len: usize, atomic: bool) -> Self {
        if atomic {
            Self {
                offset: len + 1,
                count: 1,
                atomic,
            }
        } else {
            Self {
                offset: 0,
                count: len,
                atomic,
            }
        }
    }
}

/// JSON error envelope returned on non-2xx responses.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ErrorWireBody {
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strictness: Option<String>,
}

/// Request body for `POST /v1/exec`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExecWireRequest {
    #[serde(default)]
    pub server: String,
    #[serde(default)]
    pub db: usize,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub desc: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<PipelineSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fanout: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fanout_nodes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<String>,
}

/// Response body for `POST /v1/exec`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExecWireResponse {
    pub replies: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionWireRequest {
    pub server: String,
    #[serde(default)]
    pub db: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionWireResponse {
    pub session: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UnlockWireRequest {
    pub confirm: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnlockWireResponse {
    pub seconds: u64,
}

/// A role on the bridge, as its account routes spell it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeRole {
    Admin,
    Full,
    #[default]
    ReadOnly,
}

impl BridgeRole {
    pub const ALL: [BridgeRole; 3] = [Self::Admin, Self::Full, Self::ReadOnly];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Full => "full",
            Self::ReadOnly => "read_only",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|role| role.as_str() == name)
    }
}

/// An MCP token of an account's — its name, never the token.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BridgeToken {
    pub name: String,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub created_at: u64,
}

/// An account as the bridge describes it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BridgeAccount {
    pub name: String,
    pub role: BridgeRole,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub has_password: bool,
    #[serde(default)]
    pub servers: Option<Vec<String>>,
    #[serde(default)]
    pub tokens: Vec<BridgeToken>,
    #[serde(default)]
    pub created_at: u64,
}

/// The signed-in account, plus bridge sign-in-mode flags.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BridgeOwnAccount {
    #[serde(flatten)]
    pub account: BridgeAccount,
    #[serde(default)]
    pub proxy: bool,
    #[serde(default)]
    pub signup: bool,
}

/// A request for an account, waiting for an administrator.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BridgeSignup {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub peer: Option<String>,
    #[serde(default)]
    pub requested_at: u64,
    #[serde(default)]
    pub expires_at: u64,
    #[serde(default)]
    pub name_taken: bool,
}

/// What an invitation does when its link is opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BridgeInviteKind {
    Register {
        role: BridgeRole,
        #[serde(default)]
        servers: Option<Vec<String>>,
        #[serde(default)]
        proxy: bool,
    },
    Reset {
        account: String,
    },
}

/// An open invitation — never its code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeInvite {
    pub id: String,
    #[serde(flatten)]
    pub kind: BridgeInviteKind,
    pub expires_at: u64,
    #[serde(default)]
    pub created_by: String,
    #[serde(default)]
    pub created_at: u64,
}

/// An invitation just made, with the code its link carries (shown once).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeNewInvite {
    #[serde(flatten)]
    pub invite: BridgeInvite,
    pub code: String,
}

/// What an administrator changes on an account; `None` leaves a setting as it is.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BridgeAccountChange {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<BridgeRole>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "double_option"
    )]
    pub servers: Option<Option<Vec<String>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked: Option<bool>,
}

/// One thing an account keeps to itself: a server entry or a saved script.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BridgeOwnedItem {
    pub id: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BridgeOwned {
    #[serde(default)]
    pub servers: Vec<BridgeOwnedItem>,
    #[serde(default)]
    pub scripts: Vec<BridgeOwnedItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BridgeOrphans {
    pub owner: String,
    #[serde(flatten)]
    pub owned: BridgeOwned,
}

/// What becomes of what an account kept to itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeDisposition {
    HandTo(String),
    Share,
    Delete,
}

#[derive(Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum DispositionWireRef<'a> {
    HandTo { account: &'a str },
    Share,
    Delete,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum DispositionWireOwned {
    HandTo { account: String },
    Share,
    Delete,
}

impl Serialize for BridgeDisposition {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let wire = match self {
            Self::HandTo(account) => DispositionWireRef::HandTo { account },
            Self::Share => DispositionWireRef::Share,
            Self::Delete => DispositionWireRef::Delete,
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for BridgeDisposition {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match DispositionWireOwned::deserialize(deserializer)? {
            DispositionWireOwned::HandTo { account } => Ok(Self::HandTo(account)),
            DispositionWireOwned::Share => Ok(Self::Share),
            DispositionWireOwned::Delete => Ok(Self::Delete),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PasswordWireRequest {
    pub current: String,
    #[serde(rename = "new")]
    pub new_password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssueTokenWireRequest {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssueTokenWireResponse {
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateInviteWireRequest {
    pub role: BridgeRole,
    #[serde(default)]
    pub servers: Option<Vec<String>>,
    #[serde(default)]
    pub proxy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApproveSignupWireRequest {
    pub role: BridgeRole,
    #[serde(default)]
    pub servers: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ResetDaysWireRequest {
    pub days: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoverWireRequest {
    pub private: BridgeDisposition,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SetupRequest {
    pub token: String,
    pub name: String,
    pub password: String,
    #[serde(default)]
    pub remember: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CodeRequest {
    pub code: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RegisterRequest {
    pub code: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub remember: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SignupRequest {
    pub name: String,
    pub password: String,
    #[serde(default)]
    pub note: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipeline_spec_framing_matches_redis_rs() {
        assert_eq!(
            PipelineSpec::for_pipeline(3, false),
            PipelineSpec {
                offset: 0,
                count: 3,
                atomic: false
            }
        );
        assert_eq!(
            PipelineSpec::for_pipeline(3, true),
            PipelineSpec {
                offset: 4,
                count: 1,
                atomic: true
            }
        );
    }

    #[test]
    fn exec_request_ignores_unknown_fields_and_accepts_defaults() {
        let req: ExecWireRequest =
            serde_json::from_str(r#"{"server":"s1","commands":["Kg=="],"extra":true}"#).unwrap();
        assert_eq!(req.server, "s1");
        assert_eq!(req.db, 0);
        assert!(req.pipeline.is_none());
    }

    #[test]
    fn error_envelope_omits_absent_details() {
        let body = ErrorWireBody {
            error: "unauthorized".to_string(),
            message: String::new(),
            kind: None,
            strictness: None,
        };
        assert_eq!(
            serde_json::to_value(&body).unwrap(),
            serde_json::json!({"error": "unauthorized", "message": ""})
        );
    }

    #[test]
    fn roles_round_trip_snake_case() {
        assert_eq!(
            serde_json::to_string(&BridgeRole::Admin).unwrap(),
            "\"admin\""
        );
        assert_eq!(
            serde_json::to_string(&BridgeRole::ReadOnly).unwrap(),
            "\"read_only\""
        );
        assert_eq!(BridgeRole::from_name("full"), Some(BridgeRole::Full));
    }

    #[test]
    fn account_change_supports_explicit_null_servers() {
        let change: BridgeAccountChange =
            serde_json::from_str(r#"{"servers":null,"role":"full"}"#).unwrap();
        assert_eq!(change.servers, Some(None));
        let omitted: BridgeAccountChange = serde_json::from_str(r#"{"role":"full"}"#).unwrap();
        assert_eq!(omitted.servers, None);
    }
}

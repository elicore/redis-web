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
            .insert(
                (account.to_string(), server_id.to_string()),
                Instant::now() + window,
            );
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

/// Commands that change or hold the connection they run on.
const CONNECTION_STATE: [&str; 33] = [
    "AUTH",
    "HELLO",
    "SELECT",
    "RESET",
    "QUIT",
    "READONLY",
    "READWRITE",
    "ASKING",
    "MULTI",
    "EXEC",
    "DISCARD",
    "WATCH",
    "UNWATCH",
    "WAIT",
    "WAITAOF",
    "BLPOP",
    "BRPOP",
    "BRPOPLPUSH",
    "BLMOVE",
    "BLMPOP",
    "BZPOPMIN",
    "BZPOPMAX",
    "BZMPOP",
    "MONITOR",
    "SUBSCRIBE",
    "PSUBSCRIBE",
    "SSUBSCRIBE",
    "UNSUBSCRIBE",
    "PUNSUBSCRIBE",
    "SUNSUBSCRIBE",
    "SYNC",
    "PSYNC",
    "DEBUG",
];

/// The `CLIENT` subcommands that set something on the connection.
const CLIENT_STATE: [&str; 7] = [
    "SETNAME", "SETINFO", "NO-EVICT", "NO-TOUCH", "TRACKING", "CACHING", "REPLY",
];

/// The command name of `args`, upper-cased.
pub fn command_name(args: &[Vec<u8>]) -> String {
    args.first()
        .map(|name| String::from_utf8_lossy(name).to_ascii_uppercase())
        .unwrap_or_default()
}

/// Whether `args` would change or hold the connection it runs on.
pub fn holds_connection(args: &[Vec<u8>]) -> bool {
    let name = command_name(args);
    if CONNECTION_STATE.contains(&name.as_str()) {
        return true;
    }
    let word = |arg: &Vec<u8>| String::from_utf8_lossy(arg).to_ascii_uppercase();
    match name.as_str() {
        "CLIENT" => args
            .get(1)
            .map(word)
            .is_some_and(|sub| CLIENT_STATE.contains(&sub.as_str())),
        "XREAD" | "XREADGROUP" => args
            .iter()
            .skip(1)
            .map(word)
            .take_while(|arg| arg != "STREAMS")
            .any(|arg| arg == "BLOCK"),
        _ => false,
    }
}

/// Judge a single decoded command for `server`.
pub fn check(
    server: &ServerEntry,
    args: &[Vec<u8>],
    confirm: Option<&str>,
    read_only: bool,
    unlocked: bool,
    typed: bool,
) -> Verdict {
    if read_only && (!reads_only(args) || reveals(args)) {
        return Verdict::Deny;
    }
    let kind = match classify(server, args, typed) {
        Some(kind) => kind,
        None if server.write_locked() && !unlocked && !reads_only(args) => DangerKind::WriteLocked,
        None => return Verdict::Allow,
    };
    let strictness = confirm_strictness(server, &kind);
    let satisfied = match (strictness, confirm) {
        (_, None) => false,
        (ConfirmStrictness::Click, Some(token)) => !token.trim().is_empty(),
        (ConfirmStrictness::TypeName, Some(token)) => token.trim() == server.name.trim(),
    };
    if satisfied {
        Verdict::Confirmed { kind, strictness }
    } else {
        Verdict::Confirm { kind, strictness }
    }
}

fn words(args: &[Vec<u8>]) -> Option<(String, Vec<String>)> {
    let (name, rest) = args.split_first()?;
    Some((
        String::from_utf8_lossy(name).into_owned(),
        rest.iter()
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect(),
    ))
}

fn reveals(args: &[Vec<u8>]) -> bool {
    let Some((name, rest)) = words(args) else {
        return false;
    };
    let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
    reveals_secrets(&name, &rest)
}

fn reads_only(args: &[Vec<u8>]) -> bool {
    let Some((name, rest)) = words(args) else {
        return false;
    };
    let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
    is_read_only_command(&name, &rest)
}

fn classify(server: &ServerEntry, args: &[Vec<u8>], typed: bool) -> Option<DangerKind> {
    let (name, rest) = words(args)?;
    if let Some(kind) = classify_dangerous(&name, &rest) {
        return Some(kind);
    }
    if let Some(kind) = classify_guarded_script(server, &name) {
        return Some(kind);
    }
    if typed && requires_write_confirm(server) && is_write_command(&name, &rest) {
        return Some(DangerKind::GenericWrite);
    }
    None
}

const KEYS_GLOB_HARMLESS: [&str; 3] = ["", "*", "?"];

fn is_destructive_debug(sub: &str) -> bool {
    matches!(
        sub.to_ascii_uppercase().as_str(),
        "SLEEP"
            | "SEGFAULT"
            | "PANIC"
            | "ASSERT"
            | "OOM"
            | "RESTART"
            | "CRASH-AND-RECOVER"
            | "POPULATE"
            | "SET-ACTIVE-EXPIRE"
            | "RELOAD"
            | "LOADAOF"
            | "JMAP"
            | "CHANGE-REPL-ID"
            | "OBJECT"
            | "QUICKLIST-PACKED-THRESHOLD"
    )
}

fn is_destructive_cluster(sub: &str) -> bool {
    matches!(
        sub.to_ascii_uppercase().as_str(),
        "RESET"
            | "FORGET"
            | "FAILOVER"
            | "FLUSHSLOTS"
            | "DELSLOTS"
            | "BUMPEPOCH"
            | "SET-CONFIG-EPOCH"
    )
}

/// Classifier for a single Redis command. Returns `None` for benign reads or
/// writes that do not warrant a special prompt.
pub fn classify_dangerous(cmd_name: &str, args: &[String]) -> Option<DangerKind> {
    let upper = cmd_name.to_ascii_uppercase();
    match upper.as_str() {
        "FLUSHALL" => Some(DangerKind::FlushAll),
        "FLUSHDB" => Some(DangerKind::FlushDb),
        "SHUTDOWN" => Some(DangerKind::Shutdown),
        "REPLICAOF" | "SLAVEOF" | "FAILOVER" => Some(DangerKind::Replication),
        "CONFIG" => match args.first().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("SET") => Some(DangerKind::ConfigSet),
            Some("RESETSTAT") => Some(DangerKind::ConfigResetStat),
            Some("REWRITE") => Some(DangerKind::ConfigRewrite),
            _ => None,
        },
        "SCRIPT" => match args.first().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("FLUSH") => Some(DangerKind::ScriptFlush),
            _ => None,
        },
        "FUNCTION" => match args.first().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("FLUSH" | "DELETE") => Some(DangerKind::FunctionDelete),
            _ => None,
        },
        "MEMORY" => match args.first().map(|s| s.to_ascii_uppercase()).as_deref() {
            Some("PURGE") => Some(DangerKind::MemoryPurge),
            _ => None,
        },
        "SWAPDB" => Some(DangerKind::SwapDb),
        "CLUSTER" => match args.first().map(|s| s.as_str()) {
            Some(sub) if is_destructive_cluster(sub) => Some(DangerKind::ClusterReset),
            _ => None,
        },
        "DEBUG" => match args.first().map(|s| s.as_str()) {
            Some(sub) if is_destructive_debug(sub) => Some(DangerKind::Debug),
            _ => None,
        },
        "KEYS" => {
            let pat = args.first().map(|s| s.trim()).unwrap_or("");
            if KEYS_GLOB_HARMLESS.contains(&pat) {
                Some(DangerKind::KeysGlob)
            } else {
                None
            }
        }
        "DEL" | "UNLINK" => {
            let count = args.len();
            if count >= 50 {
                Some(DangerKind::BatchDelete { count })
            } else {
                None
            }
        }
        _ => None,
    }
}

/// The bridge's question for a script sent to a guarded entry.
pub fn classify_guarded_script(server: &ServerEntry, cmd_name: &str) -> Option<DangerKind> {
    let script = ["EVAL", "EVALSHA", "FCALL"]
        .iter()
        .any(|name| cmd_name.eq_ignore_ascii_case(name));
    (script && (server.write_locked() || server.is_high_risk_tag())).then_some(DangerKind::Script)
}

/// Whether a command writes: anything the read-only allowlist does not name.
pub fn is_write_command(cmd_name: &str, args: &[impl AsRef<str>]) -> bool {
    let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    !is_read_only_command(cmd_name, &args)
}

/// Compose the final confirmation strictness for a server.
pub fn confirm_strictness(server: &ServerEntry, kind: &DangerKind) -> ConfirmStrictness {
    if server.is_high_risk_tag()
        && (kind.is_destructive() || matches!(kind, DangerKind::WriteLocked))
    {
        ConfirmStrictness::TypeName
    } else {
        ConfirmStrictness::Click
    }
}

/// True when this server requires a click confirm even on benign writes.
pub fn requires_write_confirm(server: &ServerEntry) -> bool {
    server.require_confirm_writes()
}

fn is_keyspace_read(name: &str) -> bool {
    matches!(
        name,
        "ARCOUNT"
            | "ARGET"
            | "ARGETRANGE"
            | "ARGREP"
            | "ARINFO"
            | "ARLASTITEMS"
            | "ARLEN"
            | "ARMGET"
            | "ARNEXT"
            | "AROP"
            | "ARSCAN"
            | "BITCOUNT"
            | "BITFIELD_RO"
            | "BITPOS"
            | "DBSIZE"
            | "DIGEST"
            | "DUMP"
            | "EVALSHA_RO"
            | "EVAL_RO"
            | "EXISTS"
            | "EXPIRETIME"
            | "FCALL_RO"
            | "GEODIST"
            | "GEOHASH"
            | "GEOPOS"
            | "GEORADIUSBYMEMBER_RO"
            | "GEORADIUS_RO"
            | "GEOSEARCH"
            | "GET"
            | "GETBIT"
            | "GETRANGE"
            | "HEXISTS"
            | "HEXPIRETIME"
            | "HGET"
            | "HGETALL"
            | "HKEYS"
            | "HLEN"
            | "HMGET"
            | "HPEXPIRETIME"
            | "HPTTL"
            | "HRANDFIELD"
            | "HSCAN"
            | "HSTRLEN"
            | "HTTL"
            | "HVALS"
            | "KEYS"
            | "LCS"
            | "LINDEX"
            | "LLEN"
            | "LOLWUT"
            | "LPOS"
            | "LRANGE"
            | "MGET"
            | "PEXPIRETIME"
            | "PFCOUNT"
            | "PTTL"
            | "RANDOMKEY"
            | "SCAN"
            | "SCARD"
            | "SDIFF"
            | "SDIFFCARD"
            | "SINTER"
            | "SINTERCARD"
            | "SISMEMBER"
            | "SMEMBERS"
            | "SMISMEMBER"
            | "SORT_RO"
            | "SRANDMEMBER"
            | "SSCAN"
            | "STRLEN"
            | "SUBSTR"
            | "SUNION"
            | "SUNIONCARD"
            | "TOUCH"
            | "TTL"
            | "TYPE"
            | "XLEN"
            | "XPENDING"
            | "XRANGE"
            | "XREAD"
            | "XREVRANGE"
            | "ZCARD"
            | "ZCOUNT"
            | "ZDIFF"
            | "ZINTER"
            | "ZINTERCARD"
            | "ZLEXCOUNT"
            | "ZMSCORE"
            | "ZRANDMEMBER"
            | "ZRANGE"
            | "ZRANGEBYLEX"
            | "ZRANGEBYSCORE"
            | "ZRANK"
            | "ZREVRANGE"
            | "ZREVRANGEBYLEX"
            | "ZREVRANGEBYSCORE"
            | "ZREVRANK"
            | "ZSCAN"
            | "ZSCORE"
            | "ZUNION"
    )
}

fn is_server_read(name: &str) -> bool {
    matches!(
        name,
        "AUTH"
            | "HELLO"
            | "PING"
            | "ECHO"
            | "SELECT"
            | "RESET"
            | "QUIT"
            | "TIME"
            | "LASTSAVE"
            | "INFO"
            | "COMMAND"
            | "DBSIZE"
            | "WAIT"
            | "ASKING"
            | "READONLY"
            | "READWRITE"
            | "ROLE"
            | "MULTI"
            | "EXEC"
            | "DISCARD"
            | "WATCH"
            | "UNWATCH"
    )
}

fn is_container_read(name: &str, sub: &str) -> bool {
    matches!(
        (name, sub),
        ("OBJECT", "ENCODING" | "FREQ" | "IDLETIME" | "REFCOUNT")
            | ("MEMORY", "USAGE")
            | ("XINFO", "CONSUMERS" | "GROUPS" | "STREAM")
            | ("CONFIG", "GET")
            | (
                "CLIENT",
                "ID" | "INFO"
                    | "LIST"
                    | "GETNAME"
                    | "SETNAME"
                    | "SETINFO"
                    | "NO-EVICT"
                    | "NO-TOUCH"
            )
            | ("MEMORY", "DOCTOR" | "STATS" | "MALLOC-STATS")
            | ("SLOWLOG", "GET" | "LEN" | "HELP")
            | ("COMMANDLOG", "GET" | "LEN" | "HELP")
            | (
                "LATENCY",
                "LATEST" | "HISTORY" | "DOCTOR" | "GRAPH" | "HELP"
            )
            | (
                "ACL",
                "WHOAMI" | "CAT" | "LIST" | "USERS" | "GETUSER" | "DRYRUN" | "HELP" | "LOG"
            )
            | (
                "CLUSTER",
                "INFO" | "MYID" | "NODES" | "SHARDS" | "SLOTS" | "LINKS" | "SLAVES" | "REPLICAS"
            )
            | (
                "CLUSTER",
                "COUNTKEYSINSLOT" | "GETKEYSINSLOT" | "KEYSLOT" | "COUNT-FAILURE-REPORTS"
            )
            | ("FUNCTION", "LIST" | "DUMP" | "STATS" | "HELP")
            | ("MODULE", "LIST" | "HELP")
            | ("HOTKEYS", "GET")
            | (
                "SENTINEL",
                "MASTERS" | "MASTER" | "SENTINELS" | "REPLICAS" | "SLAVES" | "CKQUORUM"
            )
            | (
                "SENTINEL",
                "GET-MASTER-ADDR-BY-NAME" | "IS-MASTER-DOWN-BY-ADDR" | "INFO-CACHE" | "HELP"
            )
            | ("SCRIPT", "EXISTS" | "SHOW" | "HELP")
            | (
                "PUBSUB",
                "CHANNELS" | "NUMSUB" | "NUMPAT" | "SHARDCHANNELS" | "SHARDNUMSUB"
            )
            | ("OBJECT", "HELP")
            | ("XGROUP", "HELP")
    )
}

fn is_module_read(name: &str) -> bool {
    matches!(
        name,
        "JSON.GET"
            | "JSON.MGET"
            | "JSON.TYPE"
            | "JSON.STRLEN"
            | "JSON.ARRLEN"
            | "JSON.ARRINDEX"
            | "JSON.OBJLEN"
            | "JSON.OBJKEYS"
            | "JSON.RESP"
            | "JSON.DEBUG"
            | "TS.GET"
            | "TS.MGET"
            | "TS.INFO"
            | "TS.RANGE"
            | "TS.REVRANGE"
            | "TS.MRANGE"
            | "TS.MREVRANGE"
            | "TS.QUERYINDEX"
            | "FT.SEARCH"
            | "FT.AGGREGATE"
            | "FT.INFO"
            | "FT.EXPLAIN"
            | "FT.EXPLAINCLI"
            | "FT._LIST"
            | "FT.PROFILE"
            | "FT.SPELLCHECK"
            | "FT.SUGLEN"
            | "FT.SUGGET"
            | "FT.TAGVALS"
            | "FT.CURSOR"
            | "BF.EXISTS"
            | "BF.MEXISTS"
            | "BF.INFO"
            | "BF.CARD"
            | "BF.SCANDUMP"
            | "CF.EXISTS"
            | "CF.MEXISTS"
            | "CF.COUNT"
            | "CF.INFO"
            | "CF.SCANDUMP"
            | "CMS.QUERY"
            | "CMS.INFO"
            | "TOPK.QUERY"
            | "TOPK.COUNT"
            | "TOPK.LIST"
            | "TOPK.INFO"
            | "TDIGEST.RANK"
            | "TDIGEST.REVRANK"
            | "TDIGEST.QUANTILE"
            | "TDIGEST.CDF"
            | "TDIGEST.INFO"
            | "TDIGEST.MIN"
            | "TDIGEST.MAX"
            | "TDIGEST.TRIMMED_MEAN"
            | "TDIGEST.BYRANK"
            | "TDIGEST.BYREVRANK"
            | "VSIM"
            | "VEMB"
            | "VCARD"
            | "VDIM"
            | "VINFO"
            | "VLINKS"
            | "VGETATTR"
            | "VRANDMEMBER"
            | "VISMEMBER"
    )
}

/// Whether a read-only caller may run `name` with the arguments after it.
pub fn is_read_only_command(name: &str, args: &[&str]) -> bool {
    let name = name.to_ascii_uppercase();
    if is_keyspace_read(&name) || is_server_read(&name) || is_module_read(&name) {
        return true;
    }
    let Some(sub) = args.first() else {
        return false;
    };
    let sub = sub.to_ascii_uppercase();
    if name == "ACL" && sub == "LOG" {
        return !args
            .get(1)
            .is_some_and(|word| word.eq_ignore_ascii_case("RESET"));
    }
    is_container_read(&name, &sub)
}

/// Server settings whose values are credentials.
const SECRET_CONFIG: [&str; 5] = [
    "requirepass",
    "masterauth",
    "primaryauth",
    "tls-key-file-pass",
    "tls-client-key-file-pass",
];

/// Whether a read would hand back a credential.
pub fn reveals_secrets(name: &str, args: &[&str]) -> bool {
    let Some(sub) = args.first() else {
        return false;
    };
    match (
        name.to_ascii_uppercase().as_str(),
        sub.to_ascii_uppercase().as_str(),
    ) {
        ("CONFIG", "GET") => args[1..].iter().any(|pattern| {
            SECRET_CONFIG
                .iter()
                .any(|secret| config_pattern_may_match(pattern, secret))
        }),
        ("ACL", "GETUSER" | "LIST") => true,
        _ => false,
    }
}

fn config_pattern_may_match(pattern: &str, name: &str) -> bool {
    let bytes = pattern.as_bytes();
    let mut simplified = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => {
                i += 1;
                if i < bytes.len() && bytes[i] == b'^' {
                    i += 1;
                }
                loop {
                    if i >= bytes.len() {
                        return true;
                    }
                    let rem = bytes.len() - i;
                    if bytes[i] == b'\\' && rem >= 2 {
                        i += 2;
                    } else if bytes[i] == b']' {
                        i += 1;
                        break;
                    } else if rem >= 3 && bytes[i + 1] == b'-' {
                        i += 3;
                    } else {
                        i += 1;
                    }
                }
                simplified.push(b'?');
            }
            b'\\' => {
                i += if bytes.len() - i >= 2 { 2 } else { 1 };
                simplified.push(b'?');
            }
            other => {
                simplified.push(other.to_ascii_lowercase());
                i += 1;
            }
        }
    }
    let text = name.as_bytes();
    let (mut pi, mut ti) = (0, 0);
    let (mut star, mut star_ti) = (None, 0);
    while ti < text.len() {
        if pi < simplified.len() && (simplified[pi] == b'?' || simplified[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < simplified.len() && simplified[pi] == b'*' {
            star = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(at) = star {
            pi = at + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    simplified[pi..].iter().all(|c| *c == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(parts: &[&str]) -> Vec<Vec<u8>> {
        parts.iter().map(|s| s.as_bytes().to_vec()).collect()
    }

    fn strings(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    fn server(name: &str) -> ServerEntry {
        ServerEntry {
            id: "s1".to_string(),
            name: name.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn holds_connection_covers_connection_state_commands() {
        for name in CONNECTION_STATE {
            assert!(holds_connection(&args(&[name])), "{name}");
            assert!(
                holds_connection(&args(&[&name.to_ascii_lowercase()])),
                "{name}"
            );
        }
        // all 33 names
        assert_eq!(CONNECTION_STATE.len(), 33);
        for name in [
            "AUTH",
            "HELLO",
            "SELECT",
            "RESET",
            "QUIT",
            "READONLY",
            "READWRITE",
            "ASKING",
            "MULTI",
            "EXEC",
            "DISCARD",
            "WATCH",
            "UNWATCH",
            "WAIT",
            "WAITAOF",
            "BLPOP",
            "BRPOP",
            "BRPOPLPUSH",
            "BLMOVE",
            "BLMPOP",
            "BZPOPMIN",
            "BZPOPMAX",
            "BZMPOP",
            "MONITOR",
            "SUBSCRIBE",
            "PSUBSCRIBE",
            "SSUBSCRIBE",
            "UNSUBSCRIBE",
            "PUNSUBSCRIBE",
            "SUNSUBSCRIBE",
            "SYNC",
            "PSYNC",
            "DEBUG",
        ] {
            assert!(CONNECTION_STATE.contains(&name), "{name}");
        }
    }

    #[test]
    fn holds_connection_judges_client_subcommands() {
        for sub in CLIENT_STATE {
            assert!(holds_connection(&args(&["CLIENT", sub])), "{sub}");
            assert!(
                holds_connection(&args(&["client", &sub.to_ascii_lowercase()])),
                "{sub}"
            );
        }
        for sub in ["LIST", "ID", "GETNAME", "INFO", "KILL"] {
            assert!(!holds_connection(&args(&["CLIENT", sub])), "{sub}");
        }
    }

    #[test]
    fn holds_connection_judges_xread_block_before_streams_only() {
        assert!(holds_connection(&args(&[
            "XREAD", "BLOCK", "1000", "STREAMS", "s", "$"
        ])));
        assert!(holds_connection(&args(&[
            "xreadgroup",
            "GROUP",
            "g",
            "c",
            "block",
            "0",
            "STREAMS",
            "s",
            ">"
        ])));
        assert!(!holds_connection(&args(&[
            "XREAD", "STREAMS", "s", "BLOCK"
        ])));
        assert!(!holds_connection(&args(&[
            "XREAD", "COUNT", "1", "STREAMS", "BLOCK", "$"
        ])));
        assert!(!holds_connection(&args(&["XREAD", "STREAMS", "s", "$"])));
    }

    #[test]
    fn ordinary_commands_do_not_hold_the_connection() {
        assert!(!holds_connection(&args(&["GET", "k"])));
        assert!(!holds_connection(&args(&["SET", "k", "v"])));
        assert!(!holds_connection(&args(&["PING"])));
        assert!(!holds_connection(&[]));
        assert!(!holds_connection(&args(&["CLIENT"])));
    }

    #[test]
    fn danger_classification_table() {
        assert_eq!(
            classify_dangerous("FLUSHALL", &[]),
            Some(DangerKind::FlushAll)
        );
        assert_eq!(
            classify_dangerous("flushdb", &[]),
            Some(DangerKind::FlushDb)
        );
        assert_eq!(
            classify_dangerous("SHUTDOWN", &[]),
            Some(DangerKind::Shutdown)
        );
        for command in ["REPLICAOF", "slaveof", "FAILOVER"] {
            assert_eq!(
                classify_dangerous(command, &[]),
                Some(DangerKind::Replication)
            );
        }
        assert_eq!(
            classify_dangerous("CONFIG", &strings(&["SET", "maxmemory", "0"])),
            Some(DangerKind::ConfigSet)
        );
        assert_eq!(classify_dangerous("CONFIG", &strings(&["GET", "*"])), None);
        assert_eq!(
            classify_dangerous("CONFIG", &strings(&["RESETSTAT"])),
            Some(DangerKind::ConfigResetStat)
        );
        assert_eq!(
            classify_dangerous("CONFIG", &strings(&["REWRITE"])),
            Some(DangerKind::ConfigRewrite)
        );
        assert_eq!(
            classify_dangerous("SCRIPT", &strings(&["FLUSH"])),
            Some(DangerKind::ScriptFlush)
        );
        assert_eq!(
            classify_dangerous("function", &strings(&["delete", "lib"])),
            Some(DangerKind::FunctionDelete)
        );
        assert_eq!(classify_dangerous("FUNCTION", &strings(&["LIST"])), None);
        assert_eq!(
            classify_dangerous("MEMORY", &strings(&["PURGE"])),
            Some(DangerKind::MemoryPurge)
        );
        assert_eq!(
            classify_dangerous("MEMORY", &strings(&["USAGE", "k"])),
            None
        );
        assert_eq!(
            classify_dangerous("SWAPDB", &strings(&["0", "1"])),
            Some(DangerKind::SwapDb)
        );
        assert_eq!(
            classify_dangerous("CLUSTER", &strings(&["reset"])),
            Some(DangerKind::ClusterReset)
        );
        assert_eq!(classify_dangerous("CLUSTER", &strings(&["NODES"])), None);
        assert_eq!(
            classify_dangerous("DEBUG", &strings(&["SLEEP", "5"])),
            Some(DangerKind::Debug)
        );
        assert_eq!(
            classify_dangerous("DEBUG", &strings(&["OBJECT", "k"])),
            Some(DangerKind::Debug)
        );
        assert_eq!(classify_dangerous("DEBUG", &strings(&["HELP"])), None);
        assert_eq!(
            classify_dangerous("KEYS", &strings(&["*"])),
            Some(DangerKind::KeysGlob)
        );
        assert_eq!(
            classify_dangerous("KEYS", &strings(&[""])),
            Some(DangerKind::KeysGlob)
        );
        assert_eq!(
            classify_dangerous("KEYS", &strings(&["?"])),
            Some(DangerKind::KeysGlob)
        );
        assert_eq!(classify_dangerous("KEYS", &strings(&["user:*"])), None);
        let many: Vec<String> = (0..50).map(|i| format!("k{i}")).collect();
        assert_eq!(
            classify_dangerous("DEL", &many),
            Some(DangerKind::BatchDelete { count: 50 })
        );
        assert_eq!(
            classify_dangerous("UNLINK", &many),
            Some(DangerKind::BatchDelete { count: 50 })
        );
        assert_eq!(classify_dangerous("DEL", &strings(&["k1", "k2"])), None);
    }

    #[test]
    fn guarded_scripts_are_classified_only_on_guarded_servers() {
        let plain = server("staging");
        assert_eq!(classify_guarded_script(&plain, "EVAL"), None);
        let mut locked = plain.clone();
        locked.write_locked = true;
        let mut production = plain.clone();
        production.tag_color = Some("red".to_string());
        for s in [&locked, &production] {
            for name in ["EVAL", "evalsha", "FCALL"] {
                assert_eq!(
                    classify_guarded_script(s, name),
                    Some(DangerKind::Script),
                    "{name}"
                );
            }
            for name in ["EVAL_RO", "EVALSHA_RO", "FCALL_RO", "SET"] {
                assert_eq!(classify_guarded_script(s, name), None, "{name}");
            }
        }
    }

    #[test]
    fn read_only_allowlist_and_secrets() {
        for line in [
            "GET k",
            "MGET a b",
            "TYPE k",
            "TTL k",
            "HGETALL h",
            "SCAN 0",
            "LRANGE l 0 -1",
            "SMEMBERS s",
            "ZRANGE z 0 -1",
            "XRANGE st - +",
            "XINFO STREAM st",
            "OBJECT ENCODING k",
            "MEMORY USAGE k",
            "INFO",
            "CONFIG GET maxmemory",
            "CLIENT LIST",
            "CLIENT ID",
            "ACL WHOAMI",
            "ACL LOG",
            "PING",
            "ECHO hi",
            "LASTSAVE",
            "ROLE",
            "CLUSTER NODES",
            "JSON.GET doc $",
        ] {
            let mut parts = line.split_whitespace();
            let name = parts.next().unwrap();
            let rest: Vec<&str> = parts.collect();
            assert!(is_read_only_command(name, &rest), "{line}");
        }
        for line in [
            "SET k v",
            "DEL k",
            "FLUSHALL",
            "CONFIG SET maxmemory 0",
            "EVAL script 0",
            "BITFIELD k SET u8 0 1",
            "GETDEL k",
            "ACL SETUSER bob on",
            "CLIENT KILL ID 4",
            "SOMETHING.NEW k",
            "DEBUG SLEEP 1",
            "MEMORY PURGE",
            "CONFIG",
        ] {
            let mut parts = line.split_whitespace();
            let name = parts.next().unwrap();
            let rest: Vec<&str> = parts.collect();
            assert!(!is_read_only_command(name, &rest), "{line}");
        }
        for line in [
            "CONFIG GET requirepass",
            "config get MASTERAUTH",
            "CONFIG GET *",
            "CONFIG GET *pass*",
            "CONFIG GET maxmemory requirepass",
            "CONFIG GET primary*",
            "ACL GETUSER default",
            "ACL LIST",
        ] {
            let mut parts = line.split_whitespace();
            let name = parts.next().unwrap();
            let rest: Vec<&str> = parts.collect();
            assert!(reveals_secrets(name, &rest), "{line}");
        }
        for line in [
            "CONFIG GET maxmemory",
            "CONFIG GET max*",
            "ACL WHOAMI",
            "GET requirepass",
            "ACL LOG 10",
        ] {
            let mut parts = line.split_whitespace();
            let name = parts.next().unwrap();
            let rest: Vec<&str> = parts.collect();
            assert!(!reveals_secrets(name, &rest), "{line}");
        }
    }

    #[test]
    fn read_only_check_denies_writes_and_secret_reads() {
        let s = server("plain");
        assert_eq!(
            check(&s, &args(&["GET", "k"]), None, true, false, false),
            Verdict::Allow
        );
        assert_eq!(
            check(
                &s,
                &args(&["SET", "k", "v"]),
                Some("yes"),
                true,
                false,
                false
            ),
            Verdict::Deny
        );
        assert_eq!(
            check(
                &s,
                &args(&["CONFIG", "GET", "requirepass"]),
                None,
                true,
                false,
                false
            ),
            Verdict::Deny
        );
        assert_eq!(
            check(
                &s,
                &args(&["ACL", "GETUSER", "default"]),
                None,
                true,
                false,
                false
            ),
            Verdict::Deny
        );
        assert_eq!(
            check(
                &s,
                &args(&["CONFIG", "GET", "maxmemory"]),
                None,
                true,
                false,
                false
            ),
            Verdict::Allow
        );
    }

    #[test]
    fn write_locked_plain_and_production_strictness() {
        let mut plain = server("plain");
        plain.write_locked = true;
        assert_eq!(
            check(&plain, &args(&["SET", "k", "v"]), None, false, false, false),
            Verdict::Confirm {
                kind: DangerKind::WriteLocked,
                strictness: ConfirmStrictness::Click
            }
        );
        assert_eq!(
            check(
                &plain,
                &args(&["SET", "k", "v"]),
                Some("  ok "),
                false,
                false,
                false
            ),
            Verdict::Confirmed {
                kind: DangerKind::WriteLocked,
                strictness: ConfirmStrictness::Click
            }
        );
        assert_eq!(
            check(&plain, &args(&["GET", "k"]), None, false, false, false),
            Verdict::Allow
        );
        assert_eq!(
            check(
                &plain,
                &args(&["SET", "k", "v"]),
                Some("x"),
                false,
                true,
                false
            ),
            Verdict::Allow
        );

        let mut prod = server("production");
        prod.write_locked = true;
        prod.tag_color = Some("red".to_string());
        assert_eq!(
            check(
                &prod,
                &args(&["SET", "k", "v"]),
                Some("production"),
                false,
                false,
                false
            ),
            Verdict::Confirmed {
                kind: DangerKind::WriteLocked,
                strictness: ConfirmStrictness::TypeName
            }
        );
        assert_eq!(
            check(
                &prod,
                &args(&["SET", "k", "v"]),
                Some("wrong"),
                false,
                false,
                false
            ),
            Verdict::Confirm {
                kind: DangerKind::WriteLocked,
                strictness: ConfirmStrictness::TypeName
            }
        );
        assert_eq!(
            check(
                &prod,
                &args(&["FLUSHALL"]),
                Some("production"),
                false,
                false,
                false
            ),
            Verdict::Confirmed {
                kind: DangerKind::FlushAll,
                strictness: ConfirmStrictness::TypeName
            }
        );
    }

    #[test]
    fn typed_generic_writes_only_with_require_confirm_writes() {
        let mut s = server("s");
        s.require_confirm_writes = Some(true);
        assert_eq!(
            check(&s, &args(&["SET", "k", "v"]), None, false, false, true),
            Verdict::Confirm {
                kind: DangerKind::GenericWrite,
                strictness: ConfirmStrictness::Click
            }
        );
        assert_eq!(
            check(&s, &args(&["SET", "k", "v"]), None, false, false, false),
            Verdict::Allow
        );
        assert_eq!(
            check(&s, &args(&["GET", "k"]), None, false, false, true),
            Verdict::Allow
        );
    }

    #[test]
    fn unlocks_window_and_sweep() {
        let unlocks = Unlocks::new();
        assert!(!unlocks.active("alice", "s1"));
        let window = unlocks.unlock("alice", "s1");
        assert_eq!(window, Duration::from_secs(WRITE_UNLOCK_SECS));
        assert!(unlocks.active("alice", "s1"));
        assert!(!unlocks.active("bob", "s1"));
        assert!(unlocks.lock("alice", "s1"));
        assert!(!unlocks.active("alice", "s1"));
        assert!(!unlocks.lock("alice", "s1"));
        assert_eq!(unlocks.sweep(), 0);

        // Expired windows are removed by sweep and reported inactive.
        unlocks.unlock("alice", "s1");
        unlocks.windows.lock().unwrap().insert(
            ("alice".to_string(), "s1".to_string()),
            Instant::now() - Duration::from_secs(1),
        );
        assert!(!unlocks.active("alice", "s1"));
        assert_eq!(unlocks.sweep(), 1);
    }
}

use axum::body::Body; // Added Body
use axum::extract::{ConnectInfo, OriginalUri};
use axum::{
    extract::State,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use redis::Value as RedisValue;
use redis_web_core::acl::Acl;
use redis_web_core::config::CorsConfig;
use redis_web_core::format::{is_valid_jsonp_callback, select_jsonp_callback, OutputFormat};
use redis_web_core::interfaces::{
    CommandExecutionError, CommandExecutor, ParseRequestInput, RequestParser,
};
use redis_web_core::request::{ParsedRequest, RequestParseError};
use redis_web_core::resp;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;
use tracing::error;

use crate::pipeline::{auth_context_from_headers, CommandPipeline, CommandPipelineError};
use crate::pubsub::PubSubManager;
use sha1::{Digest, Sha1};

pub(crate) async fn handle_default_root(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    default_root: String,
) -> Response {
    process_request(default_root, params, None, state, addr, headers).await
}

#[cfg(feature = "compat")]
pub(crate) type CompatSessionHandle = Arc<crate::compat::CompatSessionManager>;
#[cfg(not(feature = "compat"))]
pub(crate) type CompatSessionHandle = ();

/// Shared application state injected into HTTP and WebSocket handlers.
///
/// The command executor owns pooled Redis traffic, while `pubsub` owns separate
/// long-lived Redis subscription machinery. Keeping these separate avoids
/// mixing blocking Pub/Sub loops with pooled command connections.
#[non_exhaustive]
pub struct AppState {
    /// Default logical database configured in the active runtime config.
    pub(crate) default_database: u8,
    /// Parser used by HTTP handlers to normalize input into executable requests.
    pub(crate) request_parser: Arc<dyn RequestParser>,
    /// Executor used to run normalized requests against Redis or another backend.
    pub(crate) command_executor: Arc<dyn CommandExecutor>,
    pub(crate) acl: Acl,
    pub(crate) pubsub: PubSubManager,
    /// Optional hiredis-compat session manager (mounted under `/__compat/*`).
    #[cfg_attr(not(feature = "compat"), allow(dead_code))]
    pub(crate) compat_hiredis: Option<CompatSessionHandle>,
    /// CORS policy used for cross-origin CSRF decisions.
    pub(crate) cors: CorsConfig,
    /// Resolved maximum request/payload size in bytes.
    pub(crate) max_request_size: usize,
}

use axum::body::Bytes;
// use axum::body::Bytes; // Already imported above
// use axum::http::HeaderMap; // Already imported above

/// Handles CORS preflight requests for all command routes.
///
/// `Access-Control-Allow-Origin` is added by the security-headers middleware only
/// when the request `Origin` matches `cors.allowed_origins`.
pub(crate) async fn handle_options() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        "Access-Control-Allow-Methods",
        HeaderValue::from_static("GET, POST, PUT, OPTIONS"),
    );
    headers.insert(
        "Access-Control-Allow-Headers",
        HeaderValue::from_static("Authorization, Content-Type, X-Requested-With"),
    );
    (StatusCode::OK, headers).into_response()
}

use axum::extract::Query;
use std::collections::HashMap;

/// Handles `POST` command requests where the URI encodes command parts and the
/// HTTP body is appended as the final Redis argument.
pub(crate) async fn handle_post(
    OriginalUri(uri): OriginalUri,
    Query(params): Query<HashMap<String, String>>,
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Use the raw request URI path (percent-encoded) to preserve `%2f` and `%2e` semantics.
    // `Path<String>` would decode many percent-escapes before we can apply Webdis-compatible
    // segment decoding rules.
    let command = uri.path().trim_start_matches('/').to_string();
    process_request(command, params, Some(body.to_vec()), state, addr, headers).await
}

/// Handles `PUT` command requests where the URI encodes command parts and the
/// HTTP body is appended as the final Redis argument.
pub(crate) async fn handle_put(
    OriginalUri(uri): OriginalUri,
    Query(params): Query<HashMap<String, String>>,
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let command = uri.path().trim_start_matches('/').to_string();
    process_request(command, params, Some(body.to_vec()), state, addr, headers).await
}

/// Handles `GET` command requests where the full Redis command is encoded in
/// the request path.
pub(crate) async fn handle_get(
    OriginalUri(uri): OriginalUri,
    Query(params): Query<HashMap<String, String>>,
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let command = uri.path().trim_start_matches('/').to_string();
    process_request(command, params, None, state, addr, headers).await
}

/// Normalizes an HTTP request into a Redis command and emits a formatted HTTP response.
///
/// Non-trivial behavior in this path includes:
/// - optional `/<db>/` prefix parsing with strict numeric range validation,
/// - per-request DB pool selection without connection state bleed,
/// - extension-driven response formatting and content type negotiation,
/// - ACL checks and conditional ETag handling.
async fn process_request(
    command: String,
    params: HashMap<String, String>,
    body: Option<Vec<u8>>,
    state: Arc<AppState>,
    addr: SocketAddr,
    headers: HeaderMap,
) -> Response {
    let is_get_request = body.is_none();
    let parsed = match state.request_parser.parse(ParseRequestInput {
        command_path: command.as_str(),
        params: &params,
        default_database: state.default_database,
        body: body.as_deref(),
        etag_enabled: body.is_none(),
    }) {
        Ok(parsed) => parsed,
        Err(error) => return parse_error_response(&error, &params),
    };

    // Reject cross-origin state-changing requests unless they carry a non-simple
    // custom header (which forces a CORS preflight in browsers). When wildcard
    // CORS is enabled, reject state changes from any origin unconditionally.
    let wildcard_cors = state
        .cors
        .allowed_origins
        .iter()
        .any(|origin| origin == "*");
    if cross_origin_request_rejected(
        &headers,
        requires_csrf_protection(is_get_request, parsed.command.command_name.as_str()),
        wildcard_cors,
    ) {
        return json_value_response(
            StatusCode::FORBIDDEN,
            json!({"error": "Cross-origin request rejected; include the X-Requested-With header"}),
            parsed.jsonp_callback.as_deref(),
        );
    }

    let auth = auth_context_from_headers(Some(addr.ip()), &headers);
    let pipeline = CommandPipeline::from_state(&state);
    let (mut response, is_success) = match pipeline.execute(&auth, &parsed.command).await {
        Ok(val) => (format_success_response(&parsed, val, &headers), true),
        Err(CommandPipelineError::Forbidden) => (
            json_value_response(
                StatusCode::FORBIDDEN,
                json!({"error": "Forbidden"}),
                parsed.jsonp_callback.as_deref(),
            ),
            false,
        ),
        Err(CommandPipelineError::Execution(error)) => {
            error!(
                "Redis command execution failed: command={} db={} client={} error={}",
                parsed.command.command_name, parsed.command.target_database, addr, error
            );
            (
                error_response(
                    &error,
                    parsed.output_format,
                    parsed.jsonp_callback.as_deref(),
                ),
                false,
            )
        }
    };

    // Apply suffix-selected content types and/or `?type=<mime>` overrides.
    //
    // Precedence:
    // 1) `?type` override (always wins)
    // 2) JSONP content type (unless overridden)
    // 3) Extension mapping (e.g. `.png` => `image/png`)
    if let Some(ct) = parsed.content_type_override.as_deref() {
        match HeaderValue::from_str(ct) {
            Ok(value) => {
                response.headers_mut().insert(header::CONTENT_TYPE, value);
            }
            Err(_) => {
                return json_value_response(
                    StatusCode::BAD_REQUEST,
                    json!({"error": "Invalid content type override"}),
                    None,
                );
            }
        }
    } else if parsed.jsonp_callback.is_none() && is_success && response.status() == StatusCode::OK {
        // Extension-derived content types override the success formatter's default
        // `text/plain` (e.g. `.png` => `image/png`), but never touch error responses
        // (e.g. JSON ACL/cross-origin errors) or JSONP content types.
        if let Some(ct) = parsed.extension_content_type {
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
        }
    }

    response
}

/// Builds a JSON or JSONP response with the requested status code.
///
/// Kept in the runtime layer so `redis-web-core` stays free of HTTP/transport types.
fn json_value_response(
    status: StatusCode,
    payload: Value,
    jsonp_callback: Option<&str>,
) -> Response {
    if let Some(cb) = jsonp_callback {
        let body = format!("{}({})", cb, payload);
        let mut response = Response::new(Body::from(body));
        *response.status_mut() = status;
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/javascript; charset=utf-8"),
        );
        response
    } else {
        (status, axum::Json(payload)).into_response()
    }
}

fn format_json_response(command: &str, value: Value, jsonp_callback: Option<&str>) -> Response {
    let response = json!({ command: value });
    json_value_response(StatusCode::OK, response, jsonp_callback)
}

fn parse_error_response(error: &RequestParseError, params: &HashMap<String, String>) -> Response {
    let jsonp = select_jsonp_callback(params).filter(|cb| is_valid_jsonp_callback(cb));
    json_value_response(
        StatusCode::BAD_REQUEST,
        json!({"error": request_parse_error_message(error)}),
        jsonp,
    )
}

/// Computes an ETag from the normalized command, JSONP callback, and response bytes.
fn compute_etag(parsed: &ParsedRequest, body_bytes: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(parsed.command.command_name.as_bytes());
    for arg in &parsed.command.args {
        hasher.update(arg);
    }
    if let Some(cb) = parsed.jsonp_callback.as_deref() {
        hasher.update(cb.as_bytes());
    }
    hasher.update(body_bytes);
    format!("\"{:x}\"", hasher.finalize())
}

fn if_none_match(headers: &HeaderMap, tag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|header_value| header_value.to_str().ok())
        .is_some_and(|value| value == tag)
}

fn not_modified_response(tag: &str) -> Response {
    let mut response = StatusCode::NOT_MODIFIED.into_response();
    insert_header(&mut response, header::ETAG, tag);
    response
}

fn attach_etag(mut response: Response, etag: Option<&str>) -> Response {
    if let Some(tag) = etag {
        insert_header(&mut response, header::ETAG, tag);
    }
    response
}

fn insert_header(response: &mut Response, name: header::HeaderName, value: &str) {
    if let Ok(header_value) = HeaderValue::from_str(value) {
        response.headers_mut().insert(name, header_value);
    }
}

fn plain_text_response(status: StatusCode, body: Vec<u8>) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    response
}

fn format_success_response(
    parsed: &ParsedRequest,
    value: RedisValue,
    headers: &HeaderMap,
) -> Response {
    match parsed.output_format {
        OutputFormat::Raw => {
            // Raw mode: convert directly to RESP (Redis Serialization Protocol) bytes.
            let body_bytes = resp::value_to_resp(&value);
            let etag = parsed
                .etag_enabled
                .then(|| compute_etag(parsed, &body_bytes));
            if let Some(tag) = etag.as_deref() {
                if if_none_match(headers, tag) {
                    return not_modified_response(tag);
                }
            }
            let response = plain_text_response(StatusCode::OK, body_bytes);
            attach_etag(response, etag.as_deref())
        }
        OutputFormat::Text => {
            // Text/binary mode: return only the string value bytes with a MIME type
            // implied by the suffix (.txt, .html, .png, etc.).
            let Some(body_bytes) = redis_value_to_bytes(value) else {
                return json_value_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": "Text output supports only string/binary Redis replies"}),
                    None,
                );
            };
            let etag = parsed
                .etag_enabled
                .then(|| compute_etag(parsed, &body_bytes));
            if let Some(tag) = etag.as_deref() {
                if if_none_match(headers, tag) {
                    return not_modified_response(tag);
                }
            }
            let response = plain_text_response(StatusCode::OK, body_bytes);
            attach_etag(response, etag.as_deref())
        }
        OutputFormat::Json => {
            let mut json_val = redis_value_to_json(value);
            if is_info_request(&parsed.command) && json_val.is_string() {
                if let Some(s) = json_val.as_str() {
                    json_val = parse_info_output(s);
                }
            }
            let canonical_json = json_val.to_string();
            let etag = parsed
                .etag_enabled
                .then(|| compute_etag(parsed, canonical_json.as_bytes()));
            if let Some(tag) = etag.as_deref() {
                if if_none_match(headers, tag) {
                    return not_modified_response(tag);
                }
            }
            let response = format_json_response(
                parsed.command.command_name.as_str(),
                json_val,
                parsed.jsonp_callback.as_deref(),
            );
            attach_etag(response, etag.as_deref())
        }
    }
}

fn is_info_request(command: &redis_web_core::interfaces::ExecutableCommand) -> bool {
    command.command_name.eq_ignore_ascii_case("INFO")
        || (command.command_name.eq_ignore_ascii_case("CLUSTER")
            && command
                .args
                .first()
                .is_some_and(|arg| arg.eq_ignore_ascii_case(b"INFO")))
}

fn error_status(error: &CommandExecutionError) -> StatusCode {
    match error {
        CommandExecutionError::ServiceUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
        CommandExecutionError::ExecutionFailed(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn error_response(
    error: &CommandExecutionError,
    format: OutputFormat,
    jsonp_callback: Option<&str>,
) -> Response {
    let message = error.to_string();
    match format {
        OutputFormat::Raw => {
            // Raw Error: -ERR message
            plain_text_response(StatusCode::OK, format!("-ERR {message}\r\n").into_bytes())
        }
        OutputFormat::Text => {
            // Text errors mirror the original Webdis behavior: errors are plain text.
            plain_text_response(error_status(error), message.into_bytes())
        }
        OutputFormat::Json => json_value_response(
            error_status(error),
            json!({"error": message}),
            jsonp_callback,
        ),
    }
}

fn request_parse_error_message(error: &RequestParseError) -> String {
    match error {
        RequestParseError::EmptyCommand => "Empty command".to_string(),
        RequestParseError::InvalidDatabaseIndex => {
            "Invalid database index in path. Expected 0-255 for /<db>/<COMMAND>/...".to_string()
        }
        RequestParseError::MissingCommandAfterDatabasePrefix => {
            "Missing command after database prefix".to_string()
        }
        RequestParseError::InvalidCommand(message) => message.clone(),
        RequestParseError::InvalidJsonpCallback => "Invalid JSONP callback".to_string(),
        RequestParseError::InvalidContentType => "Invalid content type override".to_string(),
    }
}

const CSRF_PROTECTION_HEADER: &str = "x-requested-with";

/// Rejects cross-origin WebSocket upgrades unless the browser's `Origin` is
/// explicitly listed in `cors.allowed_origins`. Browsers cannot attach a
/// custom header to a WebSocket handshake, so the allowlist entry is the gate.
pub(crate) fn cross_origin_websocket_rejected(
    headers: &HeaderMap,
    allowed_origins: &[String],
) -> bool {
    if !is_cross_origin(headers) {
        return false;
    }
    if let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    {
        if allowed_origins
            .iter()
            .any(|allowed| allowed != "*" && allowed == origin)
        {
            return false;
        }
    }
    let wildcard_cors = allowed_origins.iter().any(|origin| origin == "*");
    cross_origin_request_rejected(headers, true, wildcard_cors)
}

pub(crate) fn cross_origin_request_rejected(
    headers: &HeaderMap,
    state_may_change: bool,
    wildcard_cors: bool,
) -> bool {
    if !state_may_change || !is_cross_origin(headers) {
        return false;
    }
    if wildcard_cors {
        return true;
    }
    !has_csrf_protection_header(headers)
}

fn is_cross_origin(headers: &HeaderMap) -> bool {
    if let Some(site) = headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
    {
        if !(site.eq_ignore_ascii_case("same-origin") || site.eq_ignore_ascii_case("none")) {
            return true;
        }
    }

    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return headers
            .get(header::ORIGIN)
            .or_else(|| headers.get(header::REFERER))
            .is_some();
    };

    if let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    {
        return !url_authority(origin).eq_ignore_ascii_case(host);
    }

    if let Some(referer) = headers
        .get(header::REFERER)
        .and_then(|value| value.to_str().ok())
    {
        return !url_authority(referer).eq_ignore_ascii_case(host);
    }

    false
}

fn url_authority(value: &str) -> &str {
    value
        .split_once("://")
        .map(|(_, authority)| authority)
        .unwrap_or(value)
        .split('/')
        .next()
        .unwrap_or("")
}

fn has_csrf_protection_header(headers: &HeaderMap) -> bool {
    headers
        .get(CSRF_PROTECTION_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| !value.trim().is_empty())
}

fn requires_csrf_protection(is_get_request: bool, command_name: &str) -> bool {
    if is_get_request {
        !is_read_only_command(command_name)
    } else {
        true
    }
}

pub(crate) fn is_read_only_command(command_name: &str) -> bool {
    matches!(
        command_name.to_ascii_uppercase().as_str(),
        "BITCOUNT"
            | "BITPOS"
            | "COMMAND"
            | "DBSIZE"
            | "DUMP"
            | "ECHO"
            | "EXISTS"
            | "GEODIST"
            | "GEOHASH"
            | "GEOPOS"
            | "GEORADIUS_RO"
            | "GEOSEARCH"
            | "GET"
            | "GETBIT"
            | "GETRANGE"
            | "HGET"
            | "HGETALL"
            | "HEXISTS"
            | "HKEYS"
            | "HLEN"
            | "HMGET"
            | "HRANDFIELD"
            | "HSCAN"
            | "HSTRLEN"
            | "HVALS"
            | "INFO"
            | "KEYS"
            | "LASTSAVE"
            | "LCS"
            | "LINDEX"
            | "LLEN"
            | "LPOS"
            | "LRANGE"
            | "MGET"
            | "OBJECT"
            | "PFCOUNT"
            | "PING"
            | "PTTL"
            | "PUBSUB"
            | "RANDOMKEY"
            | "ROLE"
            | "SCAN"
            | "SCARD"
            | "SDIFF"
            | "SINTER"
            | "SINTERCARD"
            | "SISMEMBER"
            | "SMEMBERS"
            | "SMISMEMBER"
            | "SRANDMEMBER"
            | "SSCAN"
            | "STRLEN"
            | "SUNION"
            | "TIME"
            | "TOUCH"
            | "TTL"
            | "TYPE"
            | "XINFO"
            | "XLEN"
            | "XPENDING"
            | "XRANGE"
            | "XREAD"
            | "XREVRANGE"
            | "ZCARD"
            | "ZCOUNT"
            | "ZDIFF"
            | "ZINTER"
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

/// Converts a Redis response value (RedisValue) into a JSON Value.
/// This mapping accounts for Redis 0.32+ variant names and prepares for RESP3 types.
pub(crate) fn redis_value_to_json(v: RedisValue) -> Value {
    match v {
        RedisValue::Nil => Value::Null,
        RedisValue::Int(i) => Value::Number(i.into()),
        // BulkString replaces the older 'Data' variant in modern redis-rs.
        RedisValue::BulkString(bytes) => Value::String(String::from_utf8_lossy(&bytes).to_string()),
        // Array replaces the older 'Bulk' variant.
        RedisValue::Array(items) => {
            Value::Array(items.into_iter().map(redis_value_to_json).collect())
        }
        // SimpleString replaces 'Status'.
        RedisValue::SimpleString(s) => Value::String(s),
        RedisValue::Okay => Value::String("OK".to_string()),
        // Handle new RESP3 types (Map, Set, Attribute, etc.) by defaulting to Null for now.
        // As Webdis evolves, these can be mapped to more specific JSON structures.
        _ => Value::Null,
    }
}

/// Parses the textual output of the Redis INFO command into a structured JSON object.
///
/// It splits the output line by line, ignoring comments (starting with #) and empty lines,
/// and parses "key:value" pairs into a JSON map.
pub(crate) fn parse_info_output(text: &str) -> Value {
    let mut map = serde_json::Map::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            map.insert(
                key.trim().to_string(),
                Value::String(value.trim().to_string()),
            );
        }
    }
    Value::Object(map)
}

/// Converts a Redis reply into raw bytes suitable for "text/binary" HTTP responses.
///
/// This is used for suffixes like `.txt`, `.html`, `.xml`, `.png`, `.jpg`, `.jpeg` where
/// the response body should be the stored Redis string bytes *without* JSON wrapping.
fn redis_value_to_bytes(v: RedisValue) -> Option<Vec<u8>> {
    match v {
        RedisValue::Nil => Some(Vec::new()),
        RedisValue::Int(i) => Some(i.to_string().into_bytes()),
        RedisValue::BulkString(bytes) => Some(bytes),
        RedisValue::SimpleString(s) => Some(s.into_bytes()),
        RedisValue::Okay => Some(b"OK".to_vec()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use redis_web_core::interfaces::ExecutableCommand;

    fn parsed_request(format: OutputFormat, jsonp_callback: Option<&str>) -> ParsedRequest {
        ParsedRequest {
            command: ExecutableCommand {
                target_database: 0,
                command_name: "GET".to_string(),
                args: vec![b"key".to_vec()],
            },
            output_format: format,
            jsonp_callback: jsonp_callback.map(str::to_string),
            content_type_override: None,
            extension_content_type: None,
            etag_enabled: true,
        }
    }

    async fn response_body(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body collect");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[test]
    fn parse_info_output_parses_sections_and_pairs() {
        let input = "
# Server
redis_version:7.2.3
uptime_in_seconds:3600

# Clients
connected_clients:1
";
        let expected = json!({
            "redis_version": "7.2.3",
            "uptime_in_seconds": "3600",
            "connected_clients": "1"
        });
        assert_eq!(parse_info_output(input), expected);
        assert_eq!(parse_info_output(""), json!({}));
        assert_eq!(
            parse_info_output("invalid line\nkey:value"),
            json!({"key": "value"})
        );
    }

    #[test]
    fn json_and_jsonp_responses_keep_status_and_content_type() {
        let json_response = json_value_response(StatusCode::OK, json!({"GET": "world"}), None);
        assert_eq!(json_response.status(), StatusCode::OK);
        assert_eq!(
            json_response.headers()[header::CONTENT_TYPE],
            HeaderValue::from_static("application/json")
        );

        let jsonp = json_value_response(StatusCode::CREATED, json!({"a": 1}), Some("cb"));
        assert_eq!(jsonp.status(), StatusCode::CREATED);
        assert_eq!(
            jsonp.headers()[header::CONTENT_TYPE],
            HeaderValue::from_static("application/javascript; charset=utf-8")
        );
    }

    #[test]
    fn compute_etag_is_stable_and_varies_with_inputs() {
        let parsed = parsed_request(OutputFormat::Json, None);
        let tag = compute_etag(&parsed, b"body");
        assert_eq!(tag, compute_etag(&parsed, b"body"));
        assert!(tag.starts_with('"') && tag.ends_with('"'));
        assert_eq!(tag.len(), 42);
        assert_ne!(tag, compute_etag(&parsed, b"other"));
        assert_ne!(
            tag,
            compute_etag(&parsed_request(OutputFormat::Json, Some("cb")), b"body")
        );
        let mut other_command = parsed.clone();
        other_command.command.args.push(b"extra".to_vec());
        assert_ne!(tag, compute_etag(&other_command, b"body"));
    }

    #[test]
    fn if_none_match_ignores_invalid_header_values() {
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("\"abc\""));
        assert!(if_none_match(&headers, "\"abc\""));
        assert!(!if_none_match(&headers, "\"def\""));

        let mut invalid = HeaderMap::new();
        let value = HeaderValue::from_bytes(b"\xff").expect("obs-text header value");
        invalid.insert(header::IF_NONE_MATCH, value);
        assert!(!if_none_match(&invalid, "\"abc\""));
    }

    #[tokio::test]
    async fn error_response_maps_status_and_format() {
        let unavailable = CommandExecutionError::ServiceUnavailable("unavailable".to_string());
        let failed = CommandExecutionError::ExecutionFailed("failed".to_string());

        let raw = error_response(&failed, OutputFormat::Raw, None);
        assert_eq!(raw.status(), StatusCode::OK);
        assert_eq!(
            raw.headers()[header::CONTENT_TYPE],
            HeaderValue::from_static("text/plain")
        );
        assert_eq!(response_body(raw).await, "-ERR failed\r\n");

        let text = error_response(&unavailable, OutputFormat::Text, None);
        assert_eq!(text.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            text.headers()[header::CONTENT_TYPE],
            HeaderValue::from_static("text/plain")
        );
        assert_eq!(response_body(text).await, "unavailable");

        let json = error_response(&failed, OutputFormat::Json, None);
        assert_eq!(json.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            json.headers()[header::CONTENT_TYPE],
            HeaderValue::from_static("application/json")
        );
        assert_eq!(response_body(json).await, r#"{"error":"failed"}"#);

        let jsonp = error_response(&unavailable, OutputFormat::Json, Some("cb"));
        assert_eq!(jsonp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            jsonp.headers()[header::CONTENT_TYPE],
            HeaderValue::from_static("application/javascript; charset=utf-8")
        );
        assert_eq!(response_body(jsonp).await, r#"cb({"error":"unavailable"})"#);
    }
}

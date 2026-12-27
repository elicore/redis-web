use axum::{
    body::Body,
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Json, Response},
};
use serde_json::{json, Value};
use std::collections::HashMap;

/// Returns the JSONP callback function name for this request, if any.
///
/// Webdis supports two query parameters for JSONP:
/// - `jsonp` (preferred)
/// - `callback` (fallback)
///
/// Callers must validate the result with [`is_valid_jsonp_callback`] before
/// reflecting it into a response; invalid callbacks are rejected with 400.
pub fn select_jsonp_callback(params: &HashMap<String, String>) -> Option<&str> {
    params
        .get("jsonp")
        .and_then(|s| (!s.is_empty()).then_some(s.as_str()))
        .or_else(|| {
            params
                .get("callback")
                .and_then(|s| (!s.is_empty()).then_some(s.as_str()))
        })
}

/// Validates a JSONP callback against JavaScript identifier/member syntax:
/// `[A-Za-z_$][A-Za-z0-9_$.]*`.
pub fn is_valid_jsonp_callback(callback: &str) -> bool {
    let mut chars = callback.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$' || c == '.')
}

/// Safe MIME allowlist for `?type=` response content-type overrides.
const ALLOWED_CONTENT_TYPE_OVERRIDES: &[&str] = &[
    "application/json",
    "application/octet-stream",
    "application/pdf",
    "image/gif",
    "image/jpeg",
    "image/png",
    "image/webp",
    "text/csv",
    "text/plain",
];

/// Validates a `?type=` override: it must be a valid HTTP header value and its
/// media type must be in the safe allowlist (no HTML/XML/JavaScript active content).
pub fn is_valid_content_type_override(value: &str) -> bool {
    let Ok(header_value) = HeaderValue::from_str(value) else {
        return false;
    };
    let Ok(value) = header_value.to_str() else {
        return false;
    };
    let media_type = value
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    ALLOWED_CONTENT_TYPE_OVERRIDES.contains(&media_type.as_str())
}

/// Formats a JSON value as either plain JSON or JSONP.
///
/// When `jsonp_callback` is set, the payload is wrapped as:
/// `<callback>(<json>)`, and the response `Content-Type` is set to
/// `application/javascript; charset=utf-8`.
pub fn json_value_response(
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
        (status, Json(payload)).into_response()
    }
}

/// Maps a request suffix (like `.json` or `.png`) to a `Content-Type` header value.
///
/// This mirrors the original Webdis behavior where certain filename-like extensions
/// control the HTTP `Content-Type` while the underlying Redis payload is returned
/// unchanged for "string" responses.
///
/// Note that `?type=<mime>` can still override the header at runtime (handled by
/// the request handler).
pub fn content_type_for_extension(ext: &str) -> Option<&'static str> {
    match ext {
        "json" => Some("application/json"),
        "txt" => Some("text/plain"),
        "html" => Some("text/html"),
        "xhtml" => Some("application/xhtml+xml"),
        "xml" => Some("text/xml"),
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "raw" => Some("text/plain"),
        _ => None,
    }
}

/// Output format for HTTP responses.
///
/// This is intentionally *not* a 1:1 mapping to `Content-Type`:
/// - The output format controls how the Redis reply is serialized into the HTTP body.
/// - The `Content-Type` header can be selected by extension (e.g. `.png`) and/or
///   overridden via `?type=<mime>` without changing the body.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputFormat {
    Json,
    /// Raw Redis Serialization Protocol (RESP) frames.
    ///
    /// This is selected by the `.raw` suffix.
    Raw,
    /// Return only string/binary Redis replies as the HTTP body, without wrapping.
    ///
    /// This is selected by suffixes like `.txt`, `.html`, `.xml`, `.png`, `.jpg`, `.jpeg`.
    /// For non-string replies, callers decide how to handle the mismatch.
    Text,
}

impl OutputFormat {
    /// Returns the `OutputFormat` implied by a suffix, if the suffix is recognized.
    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext {
            "json" => Some(OutputFormat::Json),
            "raw" => Some(OutputFormat::Raw),
            "txt" | "html" | "xhtml" | "xml" | "png" | "jpg" | "jpeg" => Some(OutputFormat::Text),
            _ => None,
        }
    }

    /// Formats a Redis response value using the selected output format.
    ///
    /// `jsonp_callback` is only applied to JSON output; callers should pass `None` for
    /// non-JSON formats to preserve parity with the original Webdis behavior.
    pub fn format_response(
        &self,
        command: &str,
        value: Value,
        jsonp_callback: Option<&str>,
    ) -> Response {
        match self {
            OutputFormat::Json => {
                let response = json!({
                    command: value
                });
                json_value_response(StatusCode::OK, response, jsonp_callback)
            }
            OutputFormat::Raw => {
                // Legacy raw formatter (text/plain).
                //
                // Note: the HTTP handler's `.raw` path returns RESP bytes directly. This formatter
                // is kept for parity with previous code and for any future callers that want a
                // plain-text representation of the JSON value.
                let body = match value {
                    Value::String(s) => s,
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    Value::Null => "".to_string(),
                    Value::Array(arr) => {
                        let strings: Vec<String> = arr
                            .iter()
                            .map(|v| match v {
                                Value::String(s) => s.clone(),
                                Value::Number(n) => n.to_string(),
                                Value::Bool(b) => b.to_string(),
                                _ => "".to_string(),
                            })
                            .collect();
                        strings.join("\n")
                    }
                    _ => value.to_string(),
                };
                let mut response = Response::new(Body::from(body));
                response
                    .headers_mut()
                    .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
                response
            }
            // `Text` responses are built from the raw Redis reply bytes in the handler.
            OutputFormat::Text => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "invalid output format for JSON formatter"})),
            )
                .into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_jsonp_prefers_jsonp_over_callback() {
        let mut params = HashMap::new();
        params.insert("callback".to_string(), "cb".to_string());
        params.insert("jsonp".to_string(), "jp".to_string());
        assert_eq!(select_jsonp_callback(&params), Some("jp"));
    }

    #[test]
    fn select_jsonp_ignores_empty_values() {
        let mut params = HashMap::new();
        params.insert("jsonp".to_string(), "".to_string());
        params.insert("callback".to_string(), "".to_string());
        assert_eq!(select_jsonp_callback(&params), None);
    }

    #[test]
    fn jsonp_callback_validation_accepts_js_identifiers() {
        for valid in [
            "cb",
            "myFn",
            "_underscore",
            "$jquery",
            "ns.handler",
            "a.b_$1",
        ] {
            assert!(is_valid_jsonp_callback(valid), "{valid} should be valid");
        }
        for invalid in [
            "",
            "alert(1)",
            "1cb",
            "foo;bar",
            "foo bar",
            "foo<script>",
            "foo-bar",
            "foo\nbar",
        ] {
            assert!(
                !is_valid_jsonp_callback(invalid),
                "{invalid:?} should be rejected"
            );
        }
    }

    #[test]
    fn content_type_override_validation_uses_allowlist() {
        assert!(is_valid_content_type_override("application/pdf"));
        assert!(is_valid_content_type_override("text/plain; charset=utf-8"));
        for invalid in [
            "text/html",
            "application/xhtml+xml",
            "image/svg+xml",
            "application/javascript",
            "application/pdf\r\nX-Injected: 1",
            "",
        ] {
            assert!(
                !is_valid_content_type_override(invalid),
                "{invalid:?} should be rejected"
            );
        }
    }

    #[test]
    fn raw_and_jsonp_responses_keep_status_and_content_type() {
        let raw = OutputFormat::Raw.format_response("GET", Value::String("ok".to_string()), None);
        assert_eq!(raw.status(), StatusCode::OK);
        assert_eq!(
            raw.headers()[header::CONTENT_TYPE],
            HeaderValue::from_static("text/plain")
        );

        let jsonp = json_value_response(StatusCode::CREATED, json!({"a": 1}), Some("cb"));
        assert_eq!(jsonp.status(), StatusCode::CREATED);
        assert_eq!(
            jsonp.headers()[header::CONTENT_TYPE],
            HeaderValue::from_static("application/javascript; charset=utf-8")
        );
    }

    #[test]
    fn extension_maps_to_expected_format_and_content_type() {
        assert_eq!(OutputFormat::from_extension("raw"), Some(OutputFormat::Raw));
        assert_eq!(
            OutputFormat::from_extension("txt"),
            Some(OutputFormat::Text)
        );
        assert_eq!(OutputFormat::from_extension("msgpack"), None);
        assert_eq!(content_type_for_extension("png"), Some("image/png"));
    }
}

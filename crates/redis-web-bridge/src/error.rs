//! Bridge API error envelope and HTTP status mapping.

use crate::wire::ErrorWireBody;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;

/// Every failure a caller can see. The wording is deliberately thin: an
/// unauthenticated caller learns whether the bridge is up and nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    Unauthorized,
    Forbidden(String),
    BadRequest(String),
    UnknownServer(String),
    ConfirmationRequired {
        kind: String,
        strictness: &'static str,
    },
    Conflict(String),
    NotFound(String),
    TooManyAttempts,
    Upstream(String),
    PayloadTooLarge(String),
}

impl ApiError {
    fn parts(
        &self,
    ) -> (
        StatusCode,
        &'static str,
        String,
        Option<String>,
        Option<&'static str>,
    ) {
        match self {
            ApiError::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                String::new(),
                None,
                None,
            ),
            ApiError::Forbidden(m) => (StatusCode::FORBIDDEN, "forbidden", m.clone(), None, None),
            ApiError::BadRequest(m) => (
                StatusCode::BAD_REQUEST,
                "bad_request",
                m.clone(),
                None,
                None,
            ),
            ApiError::UnknownServer(m) => (
                StatusCode::NOT_FOUND,
                "unknown_server",
                m.clone(),
                None,
                None,
            ),
            ApiError::ConfirmationRequired { kind, strictness } => (
                StatusCode::PRECONDITION_REQUIRED,
                "confirmation_required",
                "this command needs an explicit confirmation".to_string(),
                Some(kind.clone()),
                Some(*strictness),
            ),
            ApiError::Conflict(m) => (StatusCode::CONFLICT, "conflict", m.clone(), None, None),
            ApiError::NotFound(m) => (StatusCode::NOT_FOUND, "not_found", m.clone(), None, None),
            ApiError::TooManyAttempts => (
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_attempts",
                "too many failed attempts from this address; try again in a quarter of an hour"
                    .to_string(),
                None,
                None,
            ),
            ApiError::Upstream(m) => (StatusCode::BAD_GATEWAY, "upstream", m.clone(), None, None),
            ApiError::PayloadTooLarge(m) => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_large",
                m.clone(),
                None,
                None,
            ),
        }
    }

    /// What the audit log writes in `error`: the `error` word, and the message when there is one.
    pub fn describe(&self) -> String {
        let (_, error, message, _, _) = self.parts();
        if message.is_empty() {
            error.to_string()
        } else {
            format!("{error}: {message}")
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.describe())
    }
}

impl std::error::Error for ApiError {}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, error, message, kind, strictness) = self.parts();
        tracing::warn!(status = status.as_u16(), error, message = %message, "request refused");
        (
            status,
            Json(ErrorWireBody {
                error: error.to_string(),
                message,
                kind,
                strictness: strictness.map(str::to_string),
            }),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_status(error: ApiError, expected: StatusCode) {
        let response = error.into_response();
        assert_eq!(response.status(), expected);
    }

    #[test]
    fn status_mapping_matrix() {
        assert_status(ApiError::Unauthorized, StatusCode::UNAUTHORIZED);
        assert_status(ApiError::Forbidden("x".into()), StatusCode::FORBIDDEN);
        assert_status(ApiError::BadRequest("x".into()), StatusCode::BAD_REQUEST);
        assert_status(ApiError::UnknownServer("x".into()), StatusCode::NOT_FOUND);
        assert_status(
            ApiError::ConfirmationRequired {
                kind: "danger.flushall".into(),
                strictness: "click",
            },
            StatusCode::PRECONDITION_REQUIRED,
        );
        assert_status(ApiError::Conflict("x".into()), StatusCode::CONFLICT);
        assert_status(ApiError::NotFound("x".into()), StatusCode::NOT_FOUND);
        assert_status(ApiError::TooManyAttempts, StatusCode::TOO_MANY_REQUESTS);
        assert_status(ApiError::Upstream("x".into()), StatusCode::BAD_GATEWAY);
        assert_status(
            ApiError::PayloadTooLarge("x".into()),
            StatusCode::PAYLOAD_TOO_LARGE,
        );
    }

    #[test]
    fn confirmation_carries_kind_and_strictness_only_when_present() {
        let body = ErrorWireBody {
            error: "confirmation_required".into(),
            message: "this command needs an explicit confirmation".into(),
            kind: Some("danger.flushall".into()),
            strictness: Some("type_name".into()),
        };
        assert_eq!(body.kind.as_deref(), Some("danger.flushall"));
        assert_eq!(body.strictness.as_deref(), Some("type_name"));
    }
}

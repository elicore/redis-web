//! `/v1/session` open and close handlers.
//!
//! Stub contract replaced by the exec/policy/sessions worker.

use crate::error::ApiError;
use axum::Json;
use serde_json::Value;

pub async fn open_session() -> Result<Json<Value>, ApiError> {
    Err(ApiError::NotFound("not implemented".to_string()))
}

pub async fn close_session() -> Result<axum::http::StatusCode, ApiError> {
    Err(ApiError::NotFound("not implemented".to_string()))
}

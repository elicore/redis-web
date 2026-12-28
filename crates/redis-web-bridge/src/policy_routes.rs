//! Per-server write unlock/lock routes.
//!
//! Stub contract replaced by the exec/policy/sessions worker.

use crate::error::ApiError;
use crate::wire::UnlockWireResponse;
use axum::Json;

pub async fn unlock_server() -> Result<Json<UnlockWireResponse>, ApiError> {
    Err(ApiError::NotFound("not implemented".to_string()))
}

pub async fn lock_server() -> Result<axum::http::StatusCode, ApiError> {
    Err(ApiError::NotFound("not implemented".to_string()))
}

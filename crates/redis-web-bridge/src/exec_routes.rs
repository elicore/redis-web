//! `POST /v1/exec` handler.
//!
//! Stub contract replaced by the exec/policy/sessions worker.

use crate::error::ApiError;
use crate::wire::ExecWireResponse;
use axum::Json;

pub async fn exec() -> Result<Json<ExecWireResponse>, ApiError> {
    Err(ApiError::NotFound("not implemented".to_string()))
}

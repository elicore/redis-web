//! Server registry CRUD, diagnostics and kill-script routes.
//!
//! Stub contract replaced by the server-registry worker.

use crate::error::ApiError;
use axum::Json;
use serde_json::Value;

fn stub() -> ApiError {
    ApiError::NotFound("not implemented".to_string())
}

pub async fn list_servers() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn add_server() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn update_server() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn delete_server() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn diagnose_draft_server() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn diagnose_server() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn kill_script() -> Result<Json<Value>, ApiError> {
    Err(stub())
}

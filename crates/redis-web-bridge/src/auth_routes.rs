//! Account, login, setup, invitation, signup and admin routes.
//!
//! Stub contract replaced by the accounts/auth worker.

use crate::error::ApiError;
use axum::Json;
use serde_json::Value;

fn stub() -> ApiError {
    ApiError::NotFound("not implemented".to_string())
}

pub async fn login() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn logout() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn setup_state() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn setup() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn invitation() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn register() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn signup() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn own_account() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn change_password() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn issue_own_token() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn revoke_own_token() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn list_accounts() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn update_account() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn delete_account() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn owned_of() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn list_orphans() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn settle_orphans() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn reset_link() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn issue_token_for() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn revoke_token_of() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn list_invites() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn create_invite() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn revoke_invite() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn list_signups() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn reject_signup() -> Result<Json<Value>, ApiError> {
    Err(stub())
}
pub async fn approve_signup() -> Result<Json<Value>, ApiError> {
    Err(stub())
}

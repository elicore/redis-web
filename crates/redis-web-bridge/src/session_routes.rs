//! `/v1/session` open and close handlers.

use crate::auth::AuthAccount;
use crate::error::ApiError;
use crate::exec_routes::resolve_server;
use crate::sessions::SessionsError;
use crate::state::AppState;
use crate::wire::{SessionWireRequest, SessionWireResponse};
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use std::net::SocketAddr;
use std::sync::Arc;

/// Opens a session for an already-authenticated account.
pub async fn open_session_for(
    state: &AppState,
    who: &AuthAccount,
    req: &SessionWireRequest,
) -> Result<SessionWireResponse, ApiError> {
    let _server = resolve_server(state, who, &req.server)?;
    let conn = state
        .backend
        .connect(&req.server, req.db)
        .await
        .map_err(ApiError::Upstream)?;
    let session = state
        .sessions
        .open(&who.name, &req.server, req.db, conn)
        .await
        .map_err(|error| match error {
            SessionsError::TooMany(message) => ApiError::BadRequest(message),
            SessionsError::Upstream(message) => ApiError::Upstream(message),
        })?;
    Ok(SessionWireResponse { session })
}

/// Closes a session owned by `who`; returns whether one was open.
pub async fn close_session_for(state: &AppState, who: &AuthAccount, token: &str) -> bool {
    state.sessions.close(token, &who.name).await
}

pub async fn open_session(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<SessionWireRequest>,
) -> Result<Json<SessionWireResponse>, ApiError> {
    let who = state.auth.authorize(&headers, Some(peer.ip())).await?;
    let response = open_session_for(&state, &who, &req).await?;
    Ok(Json(response))
}

pub async fn close_session(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Result<StatusCode, ApiError> {
    let who = state.auth.authorize(&headers, Some(peer.ip())).await?;
    close_session_for(&state, &who, &token).await;
    // Idempotent: closing a session that has already expired is not an error.
    Ok(StatusCode::NO_CONTENT)
}

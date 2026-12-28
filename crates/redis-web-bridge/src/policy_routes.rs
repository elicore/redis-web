//! Per-server write unlock/lock routes.

use crate::auth::AuthAccount;
use crate::error::ApiError;
use crate::exec_routes::resolve_server;
use crate::policy::{self, ConfirmStrictness, DangerKind, Unlocks};
use crate::rules;
use crate::servers::ServerEntry;
use crate::state::AppState;
use crate::wire::{UnlockWireRequest, UnlockWireResponse};
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use std::net::SocketAddr;
use std::sync::Arc;

const READ_ONLY_REFUSAL: &str = "this account is read-only";

/// Opens a write window for an already-authenticated account.
pub fn unlock_writes_for(
    unlocks: &Unlocks,
    who: &AuthAccount,
    server: &ServerEntry,
    req: &UnlockWireRequest,
) -> Result<UnlockWireResponse, ApiError> {
    if rules::is_read_only_on(who, server) {
        return Err(ApiError::Forbidden(READ_ONLY_REFUSAL.to_string()));
    }
    if !server.write_locked() {
        return Err(ApiError::BadRequest(
            "this server's writes are not locked".to_string(),
        ));
    }
    let strictness = policy::confirm_strictness(server, &DangerKind::WriteLocked);
    let confirm = req.confirm.trim();
    let answered = match strictness {
        ConfirmStrictness::Click => !confirm.is_empty(),
        ConfirmStrictness::TypeName => confirm == server.name.trim(),
    };
    if !answered {
        return Err(ApiError::ConfirmationRequired {
            kind: DangerKind::WriteLocked.i18n_key().to_string(),
            strictness: strictness.as_str(),
        });
    }
    let seconds = unlocks.unlock(&who.name, &server.id).as_secs();
    Ok(UnlockWireResponse { seconds })
}

/// Closes a write window early; returns whether one was open.
pub fn lock_writes_for(unlocks: &Unlocks, who: &AuthAccount, server_id: &str) -> bool {
    unlocks.lock(&who.name, server_id)
}

pub async fn unlock_server(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<UnlockWireRequest>,
) -> Result<Json<UnlockWireResponse>, ApiError> {
    let who = state.auth.authorize(&headers, Some(peer.ip())).await?;
    let server = resolve_server(&state, &who, &id)?;
    let response = unlock_writes_for(&state.unlocks, &who, &server, &req)?;
    Ok(Json(response))
}

pub async fn lock_server(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let who = state.auth.authorize(&headers, Some(peer.ip())).await?;
    let server = resolve_server(&state, &who, &id)?;
    lock_writes_for(&state.unlocks, &who, &server.id);
    Ok(StatusCode::NO_CONTENT)
}

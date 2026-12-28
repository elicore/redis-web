//! Router for the zedis-bridge `/v1/*` contract.
//!
//! Routes are registered at their full paths including `base_path` rather
//! than through `Router::nest`, matching upstream's axum 0.8 behaviour.

use crate::error::ApiError;
use crate::state::AppState;
use crate::wire::BRIDGE_MAX_REQUEST_BYTES;
use crate::{
    auth_routes, exec_routes, health, policy_routes, server_routes, session_routes,
};
use axum::extract::DefaultBodyLimit;
use axum::routing::{delete, get, patch, post};
use axum::Router;
use std::sync::Arc;

async fn fallback() -> ApiError {
    ApiError::NotFound("not found".to_string())
}

pub fn router(state: Arc<AppState>) -> Router {
    let base = state.base_path.clone();
    let at = move |path: &str| format!("{base}{path}");

    Router::new()
        .route(&at("/v1/health"), get(health::health))
        .route(&at("/v1/ready"), get(health::ready))
        .route(&at("/v1/login"), post(auth_routes::login))
        .route(&at("/v1/logout"), post(auth_routes::logout))
        .route(
            &at("/v1/setup"),
            get(auth_routes::setup_state).post(auth_routes::setup),
        )
        .route(&at("/v1/invitation"), post(auth_routes::invitation))
        .route(&at("/v1/register"), post(auth_routes::register))
        .route(&at("/v1/signup"), post(auth_routes::signup))
        .route(&at("/v1/account"), get(auth_routes::own_account))
        .route(
            &at("/v1/account/password"),
            post(auth_routes::change_password),
        )
        .route(
            &at("/v1/account/tokens"),
            post(auth_routes::issue_own_token),
        )
        .route(
            &at("/v1/account/tokens/{token}"),
            delete(auth_routes::revoke_own_token),
        )
        .route(
            &at("/v1/admin/accounts"),
            get(auth_routes::list_accounts),
        )
        .route(
            &at("/v1/admin/accounts/{name}"),
            patch(auth_routes::update_account).delete(auth_routes::delete_account),
        )
        .route(
            &at("/v1/admin/accounts/{name}/owned"),
            get(auth_routes::owned_of),
        )
        .route(&at("/v1/admin/orphans"), get(auth_routes::list_orphans))
        .route(
            &at("/v1/admin/orphans/{owner}"),
            post(auth_routes::settle_orphans),
        )
        .route(
            &at("/v1/admin/accounts/{name}/reset"),
            post(auth_routes::reset_link),
        )
        .route(
            &at("/v1/admin/accounts/{name}/tokens"),
            post(auth_routes::issue_token_for),
        )
        .route(
            &at("/v1/admin/accounts/{name}/tokens/{token}"),
            delete(auth_routes::revoke_token_of),
        )
        .route(
            &at("/v1/admin/invites"),
            get(auth_routes::list_invites).post(auth_routes::create_invite),
        )
        .route(
            &at("/v1/admin/invites/{id}"),
            delete(auth_routes::revoke_invite),
        )
        .route(&at("/v1/admin/signups"), get(auth_routes::list_signups))
        .route(
            &at("/v1/admin/signups/{id}"),
            delete(auth_routes::reject_signup),
        )
        .route(
            &at("/v1/admin/signups/{id}/approve"),
            post(auth_routes::approve_signup),
        )
        .route(
            &at("/v1/servers"),
            get(server_routes::list_servers).post(server_routes::add_server),
        )
        .route(
            &at("/v1/servers/diagnose"),
            post(server_routes::diagnose_draft_server),
        )
        .route(
            &at("/v1/servers/{id}"),
            axum::routing::put(server_routes::update_server).delete(server_routes::delete_server),
        )
        .route(
            &at("/v1/servers/{id}/unlock"),
            post(policy_routes::unlock_server).delete(policy_routes::lock_server),
        )
        .route(
            &at("/v1/servers/{id}/diagnose"),
            post(server_routes::diagnose_server),
        )
        .route(
            &at("/v1/servers/{id}/kill-script"),
            post(server_routes::kill_script),
        )
        .route(&at("/v1/exec"), post(exec_routes::exec))
        .route(&at("/v1/session"), post(session_routes::open_session))
        .route(
            &at("/v1/session/{token}"),
            delete(session_routes::close_session),
        )
        .fallback(fallback)
        .layer(DefaultBodyLimit::max(BRIDGE_MAX_REQUEST_BYTES))
        .with_state(state)
}

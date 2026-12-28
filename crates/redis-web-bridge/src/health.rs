//! Unauthenticated `/v1/health` and `/v1/ready` probes.

use crate::state::AppState;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

/// How long `/v1/ready` waits for an optional store probe.
const READY_TIMEOUT: Duration = Duration::from_secs(2);

/// Optional readiness probe for an external store (SQL backends, M4).
pub trait StoreProbe: Send + Sync {
    fn versions(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>>;
}

pub async fn health() -> impl IntoResponse {
    Json(json!({ "status": "ok" }))
}

pub async fn ready(State(state): State<Arc<AppState>>) -> Response {
    let Some(probe) = state.store_probe.clone() else {
        return Json(json!({ "status": "ok" })).into_response();
    };
    let answered = matches!(
        tokio::time::timeout(READY_TIMEOUT, probe.versions()).await,
        Ok(Ok(()))
    );
    if answered {
        Json(json!({ "status": "ok", "store": "ok" })).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "unavailable", "store": "unreachable" })),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Probe(bool);

    impl StoreProbe for Probe {
        fn versions(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>>
        {
            let ok = self.0;
            Box::pin(async move {
                if ok {
                    Ok(())
                } else {
                    Err("secret dsn detail: postgres://user:pw@db".to_string())
                }
            })
        }
    }

    #[tokio::test]
    async fn health_is_ok() {
        let response = health().await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn ready_without_store_is_ok() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(AppState::for_tests(dir.path()).unwrap());
        let response = ready(State(state)).await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn ready_with_failing_store_is_503_without_leaking_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = AppState::for_tests(dir.path()).unwrap();
        state.store_probe = Some(Arc::new(Probe(false)));
        let response = ready(State(Arc::new(state))).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap()
            .to_bytes();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("unreachable"));
        assert!(!text.contains("postgres://"));
    }

    #[tokio::test]
    async fn ready_with_ok_store_reports_store_ok() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = AppState::for_tests(dir.path()).unwrap();
        state.store_probe = Some(Arc::new(Probe(true)));
        let response = ready(State(Arc::new(state))).await;
        assert_eq!(response.status(), StatusCode::OK);
    }
}

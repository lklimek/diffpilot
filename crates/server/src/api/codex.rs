//! Signed-in payer's provider linking and gateway-to-database status synchronization.

use super::{error::ApiFailure, settings::SettingsApiError};
use crate::{
    auth::{ScopedReadSession, Session, SessionCsrf},
    state::AppState,
};
use axum::{
    Json, Router,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
    routing::{get, post, put},
};
use contracts::{
    gateway::{CredentialStatus, DeviceLink, LinkCredential, LlmTestResult, TestLlmRequest},
    ids::UserId,
    routes::{GET_CODEX, GET_CODEX_LINK, TEST_LLM},
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, Weak},
};
use tokio::sync::Mutex;

type Locks = HashMap<UserId, Weak<Mutex<()>>>;
static USERS: LazyLock<Mutex<Locks>> = LazyLock::new(Mutex::default);
static TESTS_IN_FLIGHT: LazyLock<std::sync::Mutex<HashSet<UserId>>> =
    LazyLock::new(std::sync::Mutex::default);

struct TestInFlightGuard(UserId);

impl TestInFlightGuard {
    fn acquire(user: &UserId) -> Option<Self> {
        let mut active = TESTS_IN_FLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active.insert(user.clone()).then(|| Self(user.clone()))
    }
}

impl Drop for TestInFlightGuard {
    fn drop(&mut self) {
        TESTS_IN_FLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

async fn lock(user: &UserId) -> tokio::sync::OwnedMutexGuard<()> {
    let mutex = {
        let mut users = USERS.lock().await;
        users.retain(|_, value| value.strong_count() > 0);
        let mutex = users.get(user).and_then(Weak::upgrade).unwrap_or_default();
        users.insert(user.clone(), Arc::downgrade(&mutex));
        mutex
    };
    mutex.lock_owned().await
}

type Result<T> = std::result::Result<T, ApiFailure<SettingsApiError>>;
fn failure(error: impl Into<SettingsApiError>) -> ApiFailure<SettingsApiError> {
    ApiFailure(error.into())
}
fn admin(state: &AppState) -> Result<&crate::gateway::client::Admin> {
    state
        .config
        .codex_gateway
        .as_ref()
        .ok_or_else(|| failure(SettingsApiError::GatewayNotConfigured))
}

/// Existing W1 common DTOs and session/CSRF authentication; user identity never comes from the body.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route(GET_CODEX.path, get(status).delete(unlink))
        .route(GET_CODEX_LINK.path, post(link).get(link_status))
        .route(
            contracts::routes::SET_SUB2API.path,
            put(sub2api).layer(axum::extract::DefaultBodyLimit::max(16 * 1024)),
        )
        .route(TEST_LLM.path, post(test_llm))
}

async fn sync(state: &AppState, session: &Session) -> Result<CredentialStatus> {
    let admin = admin(state)?;
    let credentials = state.db.llm_credentials();
    let read = credentials
        .begin_status_read(&session.user_id)
        .await
        .map_err(failure)?;
    let status = admin
        .status(&UserId(session.user_id.clone()), false)
        .await
        .map_err(failure)?;
    credentials
        .finish_status_read(&session.tenant_id, read, &status)
        .await
        .map_err(failure)?;
    Ok(status)
}

async fn enrich(state: &AppState, session: &Session, status: &mut CredentialStatus) -> Result<()> {
    let jobs = state
        .db
        .jobs()
        .payer_telemetry(
            &UserId(session.user_id.clone()),
            contracts::time::Timestamp::now(),
        )
        .await
        .map_err(failure)?;
    status.telemetry.tokens_today = jobs.tokens_today;
    status.telemetry.tokens_month = jobs.tokens_month;
    status.telemetry.live_containers = jobs.live_containers;
    Ok(())
}

async fn status(
    State(state): State<AppState>,
    ScopedReadSession(session): ScopedReadSession,
) -> Result<Json<CredentialStatus>> {
    let _guard = lock(&UserId(session.user_id.clone())).await;
    let mut status = sync(&state, &session).await?;
    enrich(&state, &session, &mut status).await?;
    Ok(Json(status))
}

async fn link_status(
    State(state): State<AppState>,
    ScopedReadSession(session): ScopedReadSession,
) -> Result<Json<CredentialStatus>> {
    let _guard = lock(&UserId(session.user_id.clone())).await;
    // Admission follows usable credentials even while an old usable link is being replaced.
    let mut staged = admin(&state)?
        .status(&UserId(session.user_id.clone()), true)
        .await
        .map_err(failure)?;
    sync(&state, &session).await?;
    enrich(&state, &session, &mut staged).await?;
    Ok(Json(staged))
}

async fn link(
    State(state): State<AppState>,
    SessionCsrf(session): SessionCsrf,
    body: std::result::Result<Json<LinkCredential>, JsonRejection>,
) -> Result<Json<DeviceLink>> {
    let Json(command) = body.map_err(failure)?;
    let _guard = lock(&UserId(session.user_id.clone())).await;
    let challenge = admin(&state)?
        .link(&UserId(session.user_id.clone()), &command)
        .await
        .map_err(failure)?;
    sync(&state, &session).await?;
    Ok(Json(challenge))
}

async fn sub2api(
    State(state): State<AppState>,
    SessionCsrf(session): SessionCsrf,
    body: std::result::Result<Json<contracts::gateway::Sub2ApiKey>, JsonRejection>,
) -> Result<StatusCode> {
    let Json(command) = body.map_err(|_| failure(SettingsApiError::InvalidSub2ApiKey))?;
    if !command.valid() {
        return Err(failure(SettingsApiError::InvalidSub2ApiKey));
    }
    let user = UserId(session.user_id.clone());
    let _guard = lock(&user).await;
    admin(&state)?
        .sub2api(&user, &command)
        .await
        .map_err(|err| match err {
            crate::gateway::client::Error::Http(ref error)
                if error.status() == Some(StatusCode::BAD_REQUEST) =>
            {
                failure(SettingsApiError::InvalidSub2ApiKey)
            }
            _ => failure(err),
        })?;
    sync(&state, &session).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct UnlinkQuery {
    link_generation: Option<u32>,
}

async fn unlink(
    State(state): State<AppState>,
    SessionCsrf(session): SessionCsrf,
    query: std::result::Result<
        axum::extract::Query<UnlinkQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Result<StatusCode> {
    let axum::extract::Query(query) = query.map_err(failure)?;
    let _guard = lock(&UserId(session.user_id.clone())).await;
    admin(&state)?
        .unlink(&UserId(session.user_id.clone()), query.link_generation)
        .await
        .map_err(failure)?;
    state
        .db
        .llm_credentials()
        .remove_status(&session.user_id)
        .await
        .map_err(failure)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn test_llm(
    State(state): State<AppState>,
    SessionCsrf(session): SessionCsrf,
) -> Result<Json<LlmTestResult>> {
    let user = UserId(session.user_id.clone());
    let _in_flight = TestInFlightGuard::acquire(&user)
        .ok_or_else(|| failure(SettingsApiError::TestInProgress))?;
    let choice = crate::model::select_model_for_payer(
        &state.db,
        &user,
        contracts::agent::JobKind::Plan,
        &crate::model::ModelContext::default(),
    )
    .await
    .map_err(failure)?;
    let result = admin(&state)?
        .test_llm(
            &user,
            &TestLlmRequest {
                model: choice.model,
            },
        )
        .await
        .map_err(|err| match err {
            crate::gateway::client::Error::Http(ref error)
                if error.status() == Some(StatusCode::FORBIDDEN) =>
            {
                failure(SettingsApiError::CredentialNotLinked)
            }
            _ => failure(err),
        })?;
    let _guard = lock(&user).await;
    match tokio::time::timeout(std::time::Duration::from_secs(3), sync(&state, &session)).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            tracing::warn!(
                user = %session.user_id,
                error = ?error.0,
                "gateway status sync failed after on-demand LLM test"
            );
        }
        Err(_) => {
            tracing::warn!(
                user = %session.user_id,
                "gateway status sync timed out after on-demand LLM test"
            );
        }
    }
    Ok(Json(result))
}

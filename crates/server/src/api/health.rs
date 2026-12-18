//! Liveness probe (`GET /healthz`): public, no body.

use axum::Router;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::routing::get;
use contracts::routes::HEALTHZ;

use crate::state::AppState;

/// Routes of this module.
pub fn routes() -> Router<AppState> {
    Router::new().route(HEALTHZ.path, get(healthz))
}

async fn healthz(State(state): State<AppState>, request: Request) -> StatusCode {
    crate::client_ip::log_probe(request.headers(), request.extensions(), &state.config);
    StatusCode::NO_CONTENT
}

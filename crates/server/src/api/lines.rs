//! File content by line range: request validation and the tenant check; reading lives in `pipeline::lines`.

use analysis::tech::supports_symbol_navigation;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::routing::get;
use axum::{Json, Router};
use contracts::api::code::{LinesResponse, RangeQuery};
use contracts::api::navigation::{SymbolQuery, SymbolResponse};
use contracts::api::pr::PrSummary;
use contracts::common::{LineSide, RepoRef};
use contracts::ids::AnalysisId;
use contracts::routes::{GET_LINES, GET_SYMBOL};

use crate::api::analyses::{AnalysisApiError, ApiResult, failure, visible_analysis};
use crate::auth::ScopedReadSession;
use crate::github::mirror::is_tree_path;
use crate::pipeline;
use crate::state::AppState;

/// Routes of this module.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route(GET_LINES.path, get(lines))
        .route(GET_SYMBOL.path, get(symbol))
}

async fn lines(
    State(state): State<AppState>,
    ScopedReadSession(session): ScopedReadSession,
    id: Result<Path<AnalysisId>, PathRejection>,
    query: Result<Query<RangeQuery>, QueryRejection>,
) -> ApiResult<Json<LinesResponse>> {
    let Path(id) = id.map_err(failure)?;
    let Query(query) = query.map_err(failure)?;
    check_range(&query).map_err(failure)?;
    let summary = visible_analysis(&state, &session, id).await?;
    let lines = pipeline::lines::read(&state, &summary, query)
        .await
        .map_err(failure)?;
    Ok(Json(lines))
}

/// Transport checks of a `lines` or `diff` query: `1 ≤ from ≤ to`, at most `RangeQuery::MAX_LINES` lines and a
/// plain repository-relative path.
pub(crate) fn check_range(query: &RangeQuery) -> Result<(), AnalysisApiError> {
    if query.from == 0 || query.from > query.to {
        return Err(AnalysisApiError::InvalidRange);
    }
    if query.to - query.from >= RangeQuery::MAX_LINES {
        return Err(AnalysisApiError::RangeTooLarge);
    }
    if !is_tree_path(&query.path) {
        return Err(AnalysisApiError::InvalidPath);
    }
    Ok(())
}

pub(super) fn check_position(q: &SymbolQuery) -> Result<(), AnalysisApiError> {
    if !supports_symbol_navigation(&q.path) || !is_tree_path(&q.path) {
        return Err(AnalysisApiError::InvalidPath);
    }
    if q.line == 0 || q.line > 1_048_576 || q.column > 1_048_576 {
        return Err(AnalysisApiError::InvalidRange);
    }
    Ok(())
}

pub(super) async fn symbol_repo(
    state: &AppState,
    tenant: &str,
    id: i64,
    pr: &PrSummary,
    side: LineSide,
) -> Result<Option<RepoRef>, AnalysisApiError> {
    match side {
        LineSide::Base => Ok(Some(pr.repo.clone())),
        LineSide::Head => Ok(state
            .db
            .pull_requests()
            .head_source(tenant, id, &pr.head_sha)
            .await?
            .filter(crate::github::rest::is_valid_repo)),
    }
}

async fn symbol(
    State(state): State<AppState>,
    ScopedReadSession(session): ScopedReadSession,
    id: Result<Path<AnalysisId>, PathRejection>,
    query: Result<Query<SymbolQuery>, QueryRejection>,
) -> ApiResult<Json<SymbolResponse>> {
    let Path(id) = id.map_err(failure)?;
    let Query(query) = query.map_err(failure)?;
    check_position(&query).map_err(failure)?;
    let summary = visible_analysis(&state, &session, id).await?;
    let permit = pipeline::navigation::reserve().await.map_err(failure)?;
    let resolver = state.navigation.clone();
    let side = query.side;
    let (view, pr, repo) = pipeline::navigation::finish(permit.clone(), async move {
        let view = state
            .navigation_views
            .get(&state, &summary)
            .await
            .map_err(failure)?;
        let record = state.db.analyses().get(id).await.map_err(failure)?;
        let repo = symbol_repo(
            &state,
            &session.tenant_id,
            record.pull_request_id,
            &summary.pr,
            side,
        )
        .await
        .map_err(failure)?;
        ApiResult::Ok((view, summary.pr, repo))
    })
    .await
    .map_err(failure)??;
    resolver
        .read(&view, &pr, query, repo, false, permit)
        .await
        .map(Json)
        .map_err(failure)
}

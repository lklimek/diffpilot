//! The PR landing page can request work without using page navigation as a trigger.

use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::{
    Json, Router,
    routing::{get, put},
};
use contracts::agent::plan::PlanOutput;
use contracts::api::analyses::{AnalysisState, CreateAnalysisRequest};
use contracts::api::files::ReviewRevision;
use contracts::api::line_annotations::LineAnnotationsState;
use contracts::api::pr_analysis_work::{
    PrAnalysisWork, PrFlowWorkRow, PrWorkRow, PrWorkState, PrWorkTarget, SetPrAnalysisWork,
};
use contracts::api::tour::FlowAnalysisState;
use contracts::common::{PrRef, RepoRef};
use contracts::ids::FlowId;
use contracts::routes::{GET_PR_ANALYSIS_WORK, SET_PR_ANALYSIS_WORK};
use contracts::time::Timestamp;
use db::error::DbError;
use db::repo::documents::DocumentKind;
use db::repo::pr_analysis_demand::{DemandKind, DemandSubject};
use db::repo::review_loop::PassState;

use crate::api::analyses::{AnalysisApiError, ApiResult, failure};
use crate::api::{manual_files, review_loop as review_api};
use crate::auth::{ScopedReadSession, Session, SessionCsrf};
use crate::pipeline::{self, control, ingest};
use crate::review_loop::{self, assess::PassReason};
use crate::state::AppState;

type PrPath = Result<Path<(String, String, u32)>, PathRejection>;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(GET_PR_ANALYSIS_WORK.path, get(read))
        .route(SET_PR_ANALYSIS_WORK.path, put(set))
}

fn subject(path: PrPath) -> ApiResult<PrRef> {
    let Path((owner, name, number)) = path.map_err(failure)?;
    Ok(PrRef {
        repo: RepoRef { owner, name },
        number,
    })
}

async fn read(
    State(state): State<AppState>,
    ScopedReadSession(session): ScopedReadSession,
    path: PrPath,
) -> ApiResult<Json<PrAnalysisWork>> {
    let pr = subject(path)?;
    let id = state
        .db
        .pull_requests()
        .find(&session.tenant_id, &pr.repo, pr.number)
        .await
        .map_err(failure)?
        .ok_or_else(|| failure(DbError::NotFound))?;
    snapshot(&state, &session, &pr, id)
        .await
        .map(Json)
        .map_err(failure)
}

#[derive(Debug, thiserror::Error)]
enum WorkError {
    #[error(transparent)]
    Analysis(#[from] AnalysisApiError),
    #[error(transparent)]
    Manual(#[from] manual_files::ManualError),
    #[error(transparent)]
    Comments(#[from] review_api::ReviewLoopApiError),
}

impl IntoResponse for WorkError {
    fn into_response(self) -> Response {
        match self {
            Self::Analysis(error) => failure(error).into_response(),
            Self::Manual(error) => crate::api::error::ApiFailure(error).into_response(),
            Self::Comments(error) => error.into_response(),
        }
    }
}

async fn set(
    State(state): State<AppState>,
    SessionCsrf(session): SessionCsrf,
    path: PrPath,
    body: Result<Json<SetPrAnalysisWork>, JsonRejection>,
) -> Result<Response, WorkError> {
    let pr = subject(path).map_err(|error| error.0)?;
    let Json(request) = body.map_err(AnalysisApiError::from)?;
    let _guard = review_loop::lock_work(&session.tenant_id, &pr).await;
    let (pull, id) = ingest::fetch_pull(&state, &session, &pr)
        .await
        .map_err(AnalysisApiError::from)?;
    if pull.summary.head_sha != request.head {
        return Err(AnalysisApiError::HeadMoved.into());
    }
    let user = state
        .db
        .users()
        .get(&session.user_id)
        .await
        .map_err(AnalysisApiError::from)?;
    let demand = DemandSubject {
        tenant: &session.tenant_id,
        pr_id: id,
        head: &request.head,
        language: user.language,
    };
    match request.target {
        PrWorkTarget::Initial => {
            set_initial(&state, &session, &pr, demand, request.selected).await?
        }
        PrWorkTarget::AllFlows => {
            set_flows(&state, &session, demand, None, request.selected).await?
        }
        PrWorkTarget::Flow { flow_id } => {
            set_flows(&state, &session, demand, Some(&flow_id), request.selected).await?
        }
        PrWorkTarget::Comments if request.selected => {
            review_loop::ensure_read(&state, &session, &pr, false)
                .await
                .map_err(review_api::ReviewLoopApiError::from)?;
            let started = review_api::request_assessment(
                &state,
                &session,
                id,
                PassReason::Opened,
                Some(&request.head),
            )
            .await?;
            if !started.status().is_success() {
                return Ok(started);
            }
        }
        PrWorkTarget::Comments => state
            .db
            .pr_analysis_demand()
            .set(
                demand,
                &session.user_id,
                DemandKind::Comments,
                false,
                None,
                Timestamp::now(),
            )
            .await
            .map_err(AnalysisApiError::from)?,
        PrWorkTarget::Annotations => {
            let review = state
                .manual_reviews
                .load(&state, &session, &pr)
                .await
                .map_err(manual_files::ManualError::from)?;
            let revision = ReviewRevision {
                base_sha: review.pr.base_sha.clone(),
                head_sha: request.head,
            };
            review
                .check_write(&state, &session, &pr, &revision)
                .await
                .map_err(AnalysisApiError::from)?;
            manual_files::change_annotations(&state, &session, &review, request.selected)
                .await
                .map_err(|error| error.0)?;
        }
    }
    snapshot(&state, &session, &pr, id)
        .await
        .map(|work| Json(work).into_response())
        .map_err(|error| AnalysisApiError::from(error).into())
}

async fn set_initial(
    state: &AppState,
    session: &Session,
    pr: &PrRef,
    subject: DemandSubject<'_>,
    selected: bool,
) -> Result<(), WorkError> {
    let analyses = state.db.analyses();
    let existing = analyses
        .latest_for_head(
            subject.tenant,
            subject.pr_id,
            subject.head,
            subject.language,
        )
        .await
        .map_err(AnalysisApiError::from)?;
    let demand = state.db.pr_analysis_demand();
    if let Some(record) = existing {
        state
            .progress
            .serialise(record.id, || {
                demand.set(
                    subject,
                    &session.user_id,
                    DemandKind::Initial,
                    selected,
                    Some(record.id),
                    Timestamp::now(),
                )
            })
            .await
            .map_err(AnalysisApiError::from)?;
        if selected && matches!(record.state, AnalysisState::Failed { .. }) {
            control::retry_as(state, record.id, &session.user_id)
                .await
                .map_err(AnalysisApiError::from)?;
        } else if !selected
            && matches!(
                analyses
                    .get(record.id)
                    .await
                    .map_err(AnalysisApiError::from)?
                    .state,
                AnalysisState::Cancelled
            )
        {
            control::discard(state, record.id)
                .await
                .map_err(AnalysisApiError::from)?;
            state
                .progress
                .publish_analysis(&state.db, record.id)
                .await
                .map_err(AnalysisApiError::from)?;
        }
    } else if selected {
        match ingest::create(
            state,
            session,
            &CreateAnalysisRequest {
                pr: pr.clone(),
                head_sha: subject.head.clone(),
            },
        )
        .await
        {
            Ok(_) | Err(ingest::IngestError::AnalysisExists) => {}
            Err(error) => return Err(AnalysisApiError::from(error).into()),
        }
    } else {
        demand
            .set(
                subject,
                &session.user_id,
                DemandKind::Initial,
                false,
                None,
                Timestamp::now(),
            )
            .await
            .map_err(AnalysisApiError::from)?;
    }
    Ok(())
}

async fn set_flows(
    state: &AppState,
    session: &Session,
    subject: DemandSubject<'_>,
    flow: Option<&FlowId>,
    selected: bool,
) -> Result<(), WorkError> {
    let record = state
        .db
        .analyses()
        .latest_for_head(
            subject.tenant,
            subject.pr_id,
            subject.head,
            subject.language,
        )
        .await
        .map_err(AnalysisApiError::from)?;
    let id = record.as_ref().map(|record| record.id);
    if let Some(flow) = flow {
        let Some(id) = id else {
            return Err(AnalysisApiError::from(DbError::NotFound).into());
        };
        state
            .db
            .flow_work()
            .verify_planned_flow(id, flow)
            .await
            .map_err(AnalysisApiError::from)?;
    }
    let demand = state.db.pr_analysis_demand();
    let update = || {
        demand.set(
            subject,
            &session.user_id,
            DemandKind::Flow(flow),
            selected,
            id,
            Timestamp::now(),
        )
    };
    if let Some(id) = id {
        state
            .progress
            .serialise(id, update)
            .await
            .map_err(AnalysisApiError::from)?;
        state
            .progress
            .publish_analysis(&state.db, id)
            .await
            .map_err(AnalysisApiError::from)?;
        if selected
            && control::is_live(
                &state
                    .db
                    .analyses()
                    .get(id)
                    .await
                    .map_err(AnalysisApiError::from)?
                    .state,
            )
        {
            pipeline::start(state, id);
        }
    } else {
        update().await.map_err(AnalysisApiError::from)?;
    }
    Ok(())
}

async fn snapshot(
    state: &AppState,
    session: &Session,
    pr: &PrRef,
    id: i64,
) -> Result<PrAnalysisWork, DbError> {
    let db = &state.db;
    let pull = db.pull_requests().get(id).await?;
    let user = db.users().get(&session.user_id).await?;
    let subject = DemandSubject {
        tenant: &session.tenant_id,
        pr_id: id,
        head: &pull.pr.head_sha,
        language: user.language,
    };
    let demand = db.pr_analysis_demand();
    let selected = |kind| demand.selected(subject, &session.user_id, kind);
    let analysis = db
        .analyses()
        .latest_for_head(subject.tenant, id, subject.head, subject.language)
        .await?;
    let analysis_id = analysis.as_ref().map(|analysis| analysis.id);
    let (review_ready, started, plan) = match analysis_id {
        Some(id) => (
            db.flow_work().ready(id).await?,
            db.pr_analysis_demand().initial_started(id).await?,
            db.documents()
                .get::<PlanOutput>(id, DocumentKind::Plan, "")
                .await?,
        ),
        None => (false, false, None),
    };
    let initial_state = match analysis.as_ref().map(|analysis| &analysis.state) {
        _ if review_ready => PrWorkState::Ready,
        Some(AnalysisState::Failed { .. }) => PrWorkState::Failed,
        Some(AnalysisState::Paused { .. }) => PrWorkState::Waiting,
        Some(_) if started => PrWorkState::Running,
        Some(_) => PrWorkState::Queued,
        None if db
            .analyses()
            .latest_for_pr(id, user.language)
            .await?
            .is_some_and(|a| a.head_sha != *subject.head) =>
        {
            PrWorkState::Stale
        }
        None => PrWorkState::Idle,
    };
    let explicitly_initial = selected(DemandKind::Initial).await?;
    let initial_detail = match analysis.as_ref().map(|analysis| &analysis.state) {
        Some(AnalysisState::Failed { message, .. }) if initial_state == PrWorkState::Failed => {
            Some(message.clone())
        }
        Some(AnalysisState::Paused { .. }) if initial_state == PrWorkState::Waiting => {
            Some("Initial analysis is paused.".to_owned())
        }
        _ => None,
    };
    let initial = row(
        explicitly_initial,
        explicitly_initial
            && !started
            && matches!(initial_state, PrWorkState::Queued | PrWorkState::Waiting),
        initial_state,
        initial_detail,
    );
    let mut flow_rows = Vec::new();
    if let (Some(id), Some(plan)) = (analysis_id, plan) {
        let accepted: std::collections::HashSet<_> = db
            .documents()
            .keys(id, DocumentKind::Flow)
            .await?
            .into_iter()
            .collect();
        for flow in plan.flows {
            let chosen = db
                .pr_analysis_demand()
                .selected(subject, &session.user_id, DemandKind::Flow(Some(&flow.id)))
                .await?;
            let progress = db.flow_work().status(id, &flow.id).await?;
            let status = if accepted.contains(&flow.id.0) {
                PrWorkState::Ready
            } else if !review_ready && chosen {
                PrWorkState::Waiting
            } else {
                match progress.state {
                    FlowAnalysisState::NotAnalysed => PrWorkState::Idle,
                    FlowAnalysisState::Queued => PrWorkState::Queued,
                    FlowAnalysisState::Analysing => PrWorkState::Running,
                    FlowAnalysisState::Analysed => PrWorkState::Ready,
                    FlowAnalysisState::Failed => PrWorkState::Failed,
                }
            };
            flow_rows.push(PrFlowWorkRow {
                id: flow.id,
                title: flow.title,
                work: row(
                    chosen,
                    chosen
                        && matches!(
                            status,
                            PrWorkState::Idle
                                | PrWorkState::Waiting
                                | PrWorkState::Queued
                                | PrWorkState::Failed
                        ),
                    status,
                    progress.message,
                ),
            });
        }
    }
    let all = selected(DemandKind::Flow(None)).await?;
    let any_flow_selected = all || flow_rows.iter().any(|flow| flow.work.selected);
    let flows = row(
        all,
        any_flow_selected,
        if !review_ready && any_flow_selected {
            PrWorkState::Waiting
        } else {
            flow_status(&flow_rows)
        },
        (!review_ready && any_flow_selected).then(|| "Waiting for Initial analysis.".to_owned()),
    );
    let comment_selected = selected(DemandKind::Comments).await?;
    let (comment_running, comment_queued, comment_started) =
        db.pr_analysis_demand().comment_progress(subject).await?;
    let review_loop = db.review_loop();
    let (assessed, total) = review_loop.assessment_coverage(id, subject.head).await?;
    let comment_state = match review_loop.latest_pr_wide_pass(id).await? {
        _ if comment_running => PrWorkState::Running,
        _ if comment_queued => PrWorkState::Queued,
        _ if total > 0 && assessed == total => PrWorkState::Ready,
        Some(pass) if pass.head == *subject.head && pass.state == PassState::Finished => {
            if assessed == total {
                PrWorkState::Ready
            } else {
                PrWorkState::Partial
            }
        }
        Some(pass)
            if pass.head == *subject.head
                && pass.state == PassState::Failed
                && comment_selected =>
        {
            PrWorkState::Failed
        }
        _ if assessed > 0 => PrWorkState::Partial,
        Some(pass) if pass.head != *subject.head => PrWorkState::Stale,
        _ => PrWorkState::Idle,
    };
    let comments = row(
        comment_selected,
        comment_selected && comment_queued && !comment_started,
        comment_state,
        (total > 0).then(|| format!("{assessed}/{total} comments assessed")),
    );
    let annotations = annotation_row(state, session, pr, subject).await?;
    Ok(PrAnalysisWork {
        head: pull.pr.head_sha,
        analysis_id,
        review_ready,
        initial,
        flows,
        flow_rows,
        comments,
        annotations,
    })
}

fn row(
    selected: bool,
    can_withdraw: bool,
    state: PrWorkState,
    detail: Option<String>,
) -> PrWorkRow {
    PrWorkRow {
        selected,
        can_withdraw,
        state,
        detail,
    }
}

fn flow_status(flows: &[PrFlowWorkRow]) -> PrWorkState {
    let has = |state| flows.iter().any(|flow| flow.work.state == state);
    if has(PrWorkState::Running) {
        PrWorkState::Running
    } else if has(PrWorkState::Queued) {
        PrWorkState::Queued
    } else if !flows.is_empty()
        && flows
            .iter()
            .all(|flow| flow.work.state == PrWorkState::Ready)
    {
        PrWorkState::Ready
    } else if has(PrWorkState::Ready) {
        PrWorkState::Partial
    } else if has(PrWorkState::Failed) {
        PrWorkState::Failed
    } else {
        PrWorkState::Idle
    }
}

async fn annotation_row(
    state: &AppState,
    session: &Session,
    pr: &PrRef,
    subject: DemandSubject<'_>,
) -> Result<PrWorkRow, DbError> {
    let repo = state.db.line_annotations();
    let (current, older) = repo
        .known_heads(
            subject.tenant,
            subject.pr_id,
            subject.head,
            subject.language,
        )
        .await?;
    if !current {
        let status = if older {
            PrWorkState::Stale
        } else {
            PrWorkState::Idle
        };
        return Ok(row(false, false, status, None));
    }
    let review = match state.manual_reviews.load(state, session, pr).await {
        Ok(review) if review.pr.head_sha == *subject.head => review,
        _ => {
            return Ok(row(
                false,
                false,
                PrWorkState::Waiting,
                Some("Checking the current diff.".to_owned()),
            ));
        }
    };
    let revision = db::repo::line_annotations::AnnotationRevision {
        tenant: subject.tenant,
        pr_id: subject.pr_id,
        base: &review.pr.base_sha,
        head: subject.head,
        language: subject.language,
    };
    let work = repo.snapshot(revision, &session.user_id, None).await?;
    let status = match work.state {
        LineAnnotationsState::Idle if work.total_lines == 0 => PrWorkState::Stale,
        LineAnnotationsState::Idle => PrWorkState::Idle,
        LineAnnotationsState::Queued => PrWorkState::Queued,
        LineAnnotationsState::Running => PrWorkState::Running,
        LineAnnotationsState::Partial => PrWorkState::Partial,
        LineAnnotationsState::Ready => PrWorkState::Ready,
        LineAnnotationsState::Failed => PrWorkState::Failed,
    };
    let can_withdraw =
        work.requested && matches!(status, PrWorkState::Queued | PrWorkState::Running);
    Ok(row(
        work.requested,
        can_withdraw,
        status,
        work.detail.or_else(|| {
            (work.total_lines > 0)
                .then(|| format!("{}/{} lines", work.completed_lines, work.total_lines))
        }),
    ))
}

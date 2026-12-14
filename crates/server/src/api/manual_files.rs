//! Files for a PR independently of whether it has an analysis.

use std::borrow::Cow;
use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use contracts::agent::{self, JobKind};
use contracts::api::code::{DiffResponse, LinesResponse, RangeQuery};
use contracts::api::comments::{
    CreateCommentRequest, CreateCommentResponse, PendingComment, PendingReview,
    UpdateCommentRequest,
};
use contracts::api::error::ApiErrorCode;
use contracts::api::files::{
    FilesResponse, ManualFilesResponse, ManualRangeQuery, ReviewRevision, SetPrViewedRequest,
};
use contracts::api::line_annotations::{
    LineAnnotations, LineAnnotationsQuery, SetLineAnnotationsRequest,
};
use contracts::api::navigation::{ManualSymbolQuery, SymbolQuery, SymbolResponse};
use contracts::api::tour::{GithubThread, ThreadsStatus};
use contracts::common::{PrRef, RepoRef};
use contracts::ids::UserId;
use contracts::routes::{
    CREATE_PR_PENDING_COMMENT, DELETE_PR_PENDING_COMMENT, GET_LINE_ANNOTATIONS, GET_PR_FILE_DIFF,
    GET_PR_FILE_LINES, GET_PR_FILES, GET_PR_PENDING_REVIEW, SET_LINE_ANNOTATIONS,
    SET_PR_FILE_VIEWED, UPDATE_PR_PENDING_COMMENT,
};
use contracts::time::Timestamp;
use db::repo::line_annotations::AnnotationRevision;

use crate::api::analyses::AnalysisApiError;
use crate::api::diff::DiffApiError;
use crate::api::error::{ApiErrorSource, ApiFailure};
use crate::api::files::ViewedApiError;
use crate::api::lines::check_range;
use crate::auth::access_tokens::github_read;
use crate::auth::{
    ScopedReadSession, Session, SessionCsrf, user_access_token, user_token_rejected,
};
use crate::github::{graphql::GraphqlError, threads};
use crate::pipeline::ingest::IngestError;
use crate::pipeline::{files, lines};
use crate::review::{comments, line_annotations, manual, viewed};
use crate::state::AppState;

type PrPath = Result<Path<(String, String, u32)>, PathRejection>;
type CommentPath = Result<Path<(String, String, u32, String)>, PathRejection>;
type ResultApi<T> = Result<T, ApiFailure<ManualError>>;

#[derive(Debug, thiserror::Error)]
pub(super) enum ManualError {
    #[error(transparent)]
    Request(#[from] AnalysisApiError),
    #[error(transparent)]
    Diff(#[from] DiffApiError),
    #[error(transparent)]
    Viewed(#[from] ViewedApiError),
    #[error(transparent)]
    Comment(#[from] comments::CommentError),
    #[error("manual review preparation is busy")]
    Busy,
    #[error("the pull request revision changed")]
    RevisionChanged,
    #[error("annotation input could not be prepared")]
    Excerpt(#[from] line_annotations::ExcerptError),
    #[error("annotation output schema could not be built")]
    Schema(#[from] agent::StrictSchemaError),
}

impl ApiErrorSource for ManualError {
    fn code(&self) -> ApiErrorCode {
        match self {
            Self::Request(error) => error.code(),
            Self::Diff(error) => error.code(),
            Self::Viewed(error) => error.code(),
            Self::Comment(error) => error.code(),
            Self::Busy => ApiErrorCode::Unavailable,
            Self::RevisionChanged => ApiErrorCode::PrHeadChanged,
            Self::Excerpt(line_annotations::ExcerptError::TooLarge) => ApiErrorCode::RangeTooLarge,
            Self::Excerpt(_) | Self::Schema(_) => ApiErrorCode::Internal,
        }
    }

    fn public_message(&self) -> Cow<'static, str> {
        match self {
            Self::Request(error) => error.public_message(),
            Self::Diff(error) => error.public_message(),
            Self::Viewed(error) => error.public_message(),
            Self::Comment(error) => error.public_message(),
            Self::Busy => Cow::Borrowed("The file reader is busy. Try again in a moment."),
            Self::RevisionChanged => Cow::Borrowed(
                "The pull request changed. Reload Files to review the current revision.",
            ),
            Self::Excerpt(line_annotations::ExcerptError::TooLarge) => {
                Cow::Borrowed("This diff is too large to annotate in one run.")
            }
            Self::Excerpt(_) | Self::Schema(_) => {
                Cow::Borrowed("Could not prepare the line annotations. Try again.")
            }
        }
    }
}

impl From<manual::LoadError> for ManualError {
    fn from(error: manual::LoadError) -> Self {
        match error {
            manual::LoadError::Ingest(error) => Self::Request(error.into()),
            manual::LoadError::Mirror(error) => Self::Request(error.into()),
            manual::LoadError::Diff(error) => Self::Request(error.into()),
            manual::LoadError::Prepass(error) => Self::Request(AnalysisApiError::Prepass(error)),
            manual::LoadError::Busy => Self::Busy,
        }
    }
}

fn failure(error: impl Into<ManualError>) -> ApiFailure<ManualError> {
    ApiFailure(error.into())
}

fn subject(path: PrPath) -> ResultApi<PrRef> {
    let Path((owner, name, number)) =
        path.map_err(|error| failure(AnalysisApiError::from(error)))?;
    Ok(PrRef {
        repo: RepoRef { owner, name },
        number,
    })
}

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(GET_PR_FILES.path, get(list))
        .route(GET_PR_FILE_LINES.path, get(code))
        .route(contracts::routes::GET_PR_SYMBOL.path, get(symbol))
        .route(GET_PR_FILE_DIFF.path, get(diff))
        .route(SET_PR_FILE_VIEWED.path, put(set_viewed))
        .route(GET_PR_PENDING_REVIEW.path, get(pending))
        .route(CREATE_PR_PENDING_COMMENT.path, post(create_comment))
        .route(UPDATE_PR_PENDING_COMMENT.path, patch(edit_comment))
        .route(DELETE_PR_PENDING_COMMENT.path, delete(remove_comment))
        .route(GET_LINE_ANNOTATIONS.path, get(read_annotations))
        .route(SET_LINE_ANNOTATIONS.path, put(set_annotations))
}

pub(super) async fn annotation_revision<'a>(
    state: &AppState,
    session: &'a Session,
    review: &'a manual::Review,
) -> ResultApi<AnnotationRevision<'a>> {
    let user = state
        .db
        .users()
        .get(&session.user_id)
        .await
        .map_err(|error| failure(AnalysisApiError::from(error)))?;
    Ok(AnnotationRevision {
        tenant: &session.tenant_id,
        pr_id: review.pr_id,
        base: &review.pr.base_sha,
        head: &review.pr.head_sha,
        language: user.language,
    })
}

async fn read_annotations(
    State(state): State<AppState>,
    ScopedReadSession(session): ScopedReadSession,
    path: PrPath,
    query: Result<Query<LineAnnotationsQuery>, QueryRejection>,
) -> ResultApi<Json<LineAnnotations>> {
    let pr = subject(path)?;
    let Query(query) = query.map_err(|error| failure(AnalysisApiError::from(error)))?;
    if query
        .path
        .as_deref()
        .is_some_and(|path| !crate::github::mirror::is_tree_path(path))
    {
        return Err(failure(AnalysisApiError::InvalidPath));
    }
    let review = state
        .manual_reviews
        .load(&state, &session, &pr)
        .await
        .map_err(failure)?;
    if query.base_sha != review.pr.base_sha || query.head_sha != review.pr.head_sha {
        return Err(failure(ManualError::RevisionChanged));
    }
    let revision = annotation_revision(&state, &session, &review).await?;
    state
        .db
        .line_annotations()
        .snapshot(revision, &session.user_id, query.path.as_deref())
        .await
        .map(Json)
        .map_err(|error| failure(AnalysisApiError::from(error)))
}

async fn set_annotations(
    State(state): State<AppState>,
    SessionCsrf(session): SessionCsrf,
    path: PrPath,
    body: Result<Json<SetLineAnnotationsRequest>, JsonRejection>,
) -> ResultApi<Json<LineAnnotations>> {
    let pr = subject(path)?;
    let Json(request) = body.map_err(|error| failure(AnalysisApiError::from(error)))?;
    let _guard = crate::review_loop::lock_work(&session.tenant_id, &pr).await;
    let review = writable(&state, &session, &pr, &request.revision).await?;
    change_annotations(&state, &session, &review, request.requested)
        .await
        .map(Json)
}

pub(super) async fn change_annotations(
    state: &AppState,
    session: &Session,
    review: &manual::Review,
    requested: bool,
) -> ResultApi<LineAnnotations> {
    let revision = annotation_revision(state, session, review).await?;
    let repo = state.db.line_annotations();
    let now = Timestamp::now();
    if requested {
        let batches = line_annotations::batches(review, revision.language)
            .await
            .map_err(failure)?;
        let schema = agent::output_schema(JobKind::ExplainLines).map_err(failure)?;
        let choice = crate::model::select_model_for_payer(
            &state.db,
            &UserId(session.user_id.clone()),
            JobKind::ExplainLines,
            &crate::model::ModelContext::default(),
        )
        .await
        .map_err(|error| failure(AnalysisApiError::from(error)))?;
        repo.request(revision, &session.user_id, batches, choice, schema, now)
            .await
            .map_err(|error| {
                failure(match error {
                    db::error::DbError::CredentialUnlinked => {
                        AnalysisApiError::Payer(crate::jobs::payer::PayerError::Missing)
                    }
                    error => error.into(),
                })
            })?;
    } else {
        repo.withdraw(revision, &session.user_id, now)
            .await
            .map_err(|error| failure(AnalysisApiError::from(error)))?;
    }
    repo.snapshot(revision, &session.user_id, None)
        .await
        .map_err(|error| failure(AnalysisApiError::from(error)))
}

async fn list(
    State(state): State<AppState>,
    ScopedReadSession(session): ScopedReadSession,
    path: PrPath,
) -> ResultApi<Json<ManualFilesResponse>> {
    let pr = subject(path)?;
    let mut review = state
        .manual_reviews
        .load(&state, &session, &pr)
        .await
        .map_err(failure)?;
    let subject = PrRef {
        repo: review.pr.repo.clone(),
        number: review.pr.number,
    };
    let read_key = format!("{}:{}", session.tenant_id, review.pr_id);
    let (viewed, (threads, threads_status), mut analysis_id) = tokio::join!(
        github_read(
            &session,
            format!("pr-viewed:{read_key}"),
            viewed::read_for_pr(&state, &session.user_id, &review.pr)
        ),
        async {
            github_read(&session, format!("pr-threads:{read_key}"), async {
                Ok::<_, std::convert::Infallible>(read_threads(&state, &session, &subject).await)
            })
            .await
            .unwrap_or_else(|never| match never {})
        },
        matching_analysis(&state, &session, &review),
    );
    let viewed = viewed.map_err(|error| failure(AnalysisApiError::from(error)))?;
    if viewed
        .head
        .as_ref()
        .is_some_and(|head| head != &review.pr.head_sha)
    {
        state.manual_reviews.forget(&session, &pr, &review);
        let current = state
            .manual_reviews
            .load(&state, &session, &pr)
            .await
            .map_err(failure)?;
        if viewed.head.as_ref() == Some(&current.pr.head_sha) {
            analysis_id = matching_analysis(&state, &session, &current).await;
            review = current;
        }
    }
    let source = review.source();
    let mut files = files::project_manual(source.files, source.prepass);
    for file in &mut files {
        file.viewed = viewed.files.get(&file.path).copied();
    }
    Ok(Json(ManualFilesResponse {
        pr: review.pr.clone(),
        files: FilesResponse {
            files,
            viewed_status: viewed.status,
            current_head: viewed.head,
        },
        analysis_id: analysis_id?,
        threads,
        threads_status,
    }))
}

async fn set_viewed(
    State(state): State<AppState>,
    SessionCsrf(session): SessionCsrf,
    path: PrPath,
    body: Result<Json<SetPrViewedRequest>, JsonRejection>,
) -> ResultApi<StatusCode> {
    let pr = subject(path)?;
    let Json(request) = body.map_err(|error| failure(AnalysisApiError::from(error)))?;
    let review = writable(&state, &session, &pr, &request.revision).await?;
    viewed::set_for_pr(
        &state,
        &session.user_id,
        &review.pr,
        review.source().files,
        &request.change.path,
        request.change.viewed,
    )
    .await
    .map_err(|error| failure(ViewedApiError::from(error)))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn writable(
    state: &AppState,
    session: &Session,
    pr: &PrRef,
    revision: &ReviewRevision,
) -> ResultApi<Arc<manual::Review>> {
    let review = state
        .manual_reviews
        .load(state, session, pr)
        .await
        .map_err(failure)?;
    review
        .check_write(state, session, pr, revision)
        .await
        .map_err(|error| match error {
            IngestError::HeadMoved => failure(ManualError::RevisionChanged),
            error => failure(AnalysisApiError::from(error)),
        })?;
    Ok(review)
}

fn revision(query: Result<Query<ReviewRevision>, QueryRejection>) -> ResultApi<ReviewRevision> {
    let Query(revision) = query.map_err(|error| failure(AnalysisApiError::from(error)))?;
    Ok(revision)
}

async fn pending(
    State(state): State<AppState>,
    ScopedReadSession(session): ScopedReadSession,
    path: PrPath,
) -> ResultApi<Json<PendingReview>> {
    let pr = subject(path)?;
    let review = state
        .manual_reviews
        .load(&state, &session, &pr)
        .await
        .map_err(failure)?;
    github_read(
        &session,
        format!("pr-pending:{}:{}", session.tenant_id, review.pr_id),
        comments::list_for_pr(&state, &session.user_id, &review.pr),
    )
    .await
    .map(Json)
    .map_err(failure)
}

async fn create_comment(
    State(state): State<AppState>,
    SessionCsrf(session): SessionCsrf,
    path: PrPath,
    query: Result<Query<ReviewRevision>, QueryRejection>,
    body: Result<Json<CreateCommentRequest>, JsonRejection>,
) -> ResultApi<(StatusCode, Json<CreateCommentResponse>)> {
    let pr = subject(path)?;
    let Json(request) = body.map_err(|error| failure(AnalysisApiError::from(error)))?;
    let revision = revision(query)?;
    let review = state
        .manual_reviews
        .load(&state, &session, &pr)
        .await
        .map_err(failure)?;
    let response = comments::create_for_pr(&state, &session, &pr, &review, &revision, &request)
        .await
        .map_err(failure)?;
    Ok((StatusCode::CREATED, Json(response)))
}

fn comment_subject(path: CommentPath) -> ResultApi<(PrRef, String)> {
    let Path((owner, name, number, id)) =
        path.map_err(|error| failure(AnalysisApiError::from(error)))?;
    Ok((subject(Ok(Path((owner, name, number))))?, id))
}

async fn edit_comment(
    State(state): State<AppState>,
    SessionCsrf(session): SessionCsrf,
    path: CommentPath,
    query: Result<Query<ReviewRevision>, QueryRejection>,
    body: Result<Json<UpdateCommentRequest>, JsonRejection>,
) -> ResultApi<Json<PendingComment>> {
    let (pr, id) = comment_subject(path)?;
    let Json(request) = body.map_err(|error| failure(AnalysisApiError::from(error)))?;
    let review = writable(&state, &session, &pr, &revision(query)?).await?;
    comments::update_for_pr(&state, &session.user_id, &review.pr, &id, &request.body)
        .await
        .map(Json)
        .map_err(failure)
}

async fn remove_comment(
    State(state): State<AppState>,
    SessionCsrf(session): SessionCsrf,
    path: CommentPath,
    query: Result<Query<ReviewRevision>, QueryRejection>,
) -> ResultApi<StatusCode> {
    let (pr, id) = comment_subject(path)?;
    let review = writable(&state, &session, &pr, &revision(query)?).await?;
    comments::delete_for_pr(&state, &session.user_id, &review.pr, &id)
        .await
        .map_err(failure)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn matching_analysis(
    state: &AppState,
    session: &Session,
    review: &manual::Review,
) -> ResultApi<Option<contracts::ids::AnalysisId>> {
    async {
        let reader = state.db.users().get(&session.user_id).await?;
        state
            .db
            .analyses()
            .review_ready_for_revision(
                &session.tenant_id,
                review.pr_id,
                Some(&review.pr.base_sha),
                &review.pr.head_sha,
                reader.language,
            )
            .await
            .map(|found| found.map(|analysis| analysis.id))
    }
    .await
    .map_err(|error: db::error::DbError| failure(AnalysisApiError::from(error)))
}

async fn read_threads(
    state: &AppState,
    session: &Session,
    pr: &PrRef,
) -> (Vec<GithubThread>, ThreadsStatus) {
    if let Ok(token) = user_access_token(state, &session.user_id).await {
        match threads::fetch(&state.config.github, &token, pr).await {
            Ok(result) => return result,
            Err(error) => {
                if matches!(error, GraphqlError::Unauthorized) {
                    user_token_rejected(state, &session.user_id, &token).await;
                }
                tracing::debug!(?pr, ?error, "GitHub threads were not read for manual Files");
            }
        }
    }
    (Vec::new(), ThreadsStatus::NotChecked)
}

async fn range(
    state: &AppState,
    session: &Session,
    path: PrPath,
    query: Result<Query<ManualRangeQuery>, QueryRejection>,
) -> ResultApi<(Arc<manual::Review>, RangeQuery)> {
    let pr = subject(path)?;
    let Query(query) = query.map_err(|error| failure(AnalysisApiError::from(error)))?;
    let range = RangeQuery {
        path: query.path,
        side: query.side,
        from: query.from,
        to: query.to,
    };
    check_range(&range).map_err(failure)?;
    let review = state
        .manual_reviews
        .load(state, session, &pr)
        .await
        .map_err(failure)?;
    if query.head_sha != review.pr.head_sha || query.base_sha != review.pr.base_sha {
        return Err(failure(ManualError::RevisionChanged));
    }
    if !review
        .source()
        .files
        .iter()
        .any(|file| file.path_on(range.side) == Some(range.path.as_str()))
    {
        return Err(failure(AnalysisApiError::FileNotFound));
    }
    Ok((review, range))
}

async fn code(
    State(state): State<AppState>,
    ScopedReadSession(session): ScopedReadSession,
    path: PrPath,
    query: Result<Query<ManualRangeQuery>, QueryRejection>,
) -> ResultApi<Json<LinesResponse>> {
    let (review, query) = range(&state, &session, path, query).await?;
    lines::read_from(review.source(), query)
        .await
        .map(Json)
        .map_err(|error| failure(AnalysisApiError::from(error)))
}

async fn diff(
    State(state): State<AppState>,
    ScopedReadSession(session): ScopedReadSession,
    path: PrPath,
    query: Result<Query<ManualRangeQuery>, QueryRejection>,
) -> ResultApi<Json<DiffResponse>> {
    let (review, query) = range(&state, &session, path, query).await?;
    lines::diff_from(review.source(), query)
        .await
        .map(Json)
        .map_err(|error| failure(DiffApiError::from(error)))
}

async fn symbol(
    State(state): State<AppState>,
    ScopedReadSession(session): ScopedReadSession,
    path: PrPath,
    query: Result<Query<ManualSymbolQuery>, QueryRejection>,
) -> ResultApi<Json<SymbolResponse>> {
    let pr = subject(path)?;
    let Query(query) = query.map_err(|e| failure(AnalysisApiError::from(e)))?;
    let q = SymbolQuery {
        path: query.path,
        side: query.side,
        line: query.line,
        column: query.column,
    };
    super::lines::check_position(&q).map_err(failure)?;
    let admitted = state
        .manual_reviews
        .admit(&state, &session, &pr)
        .await
        .map_err(failure)?;
    if admitted.pr.head_sha != query.head_sha {
        return Err(failure(ManualError::RevisionChanged));
    }
    let (turn, permit) =
        crate::pipeline::navigation::reserve_after(admitted.symbol_turn(&state.navigation_views))
            .await
            .map_err(|e| failure(AnalysisApiError::from(e)))?;
    let resolver = state.navigation.clone();
    let side = q.side;
    let (view, pr, repo) = crate::pipeline::navigation::finish(permit.clone(), async move {
        let view = state
            .manual_reviews
            .symbol_view(&state, &admitted, turn)
            .await
            .map_err(failure)?;
        if view.base_sha != query.base_sha {
            return Err(failure(ManualError::RevisionChanged));
        }
        let mut pr = admitted.pr.clone();
        pr.base_sha = view.base_sha.clone();
        let repo = super::lines::symbol_repo(&state, &session.tenant_id, admitted.pr_id, &pr, side)
            .await
            .map_err(failure)?;
        Ok((view, pr, repo))
    })
    .await
    .map_err(|e| failure(AnalysisApiError::from(e)))??;
    resolver
        .read(&view, &pr, q, repo, true, permit)
        .await
        .map(Json)
        .map_err(|e| failure(AnalysisApiError::from(e)))
}

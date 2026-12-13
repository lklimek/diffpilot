//! Deterministic manual review of an admitted pull request, independent of analysis jobs and documents.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

use crate::pipeline::navigation::{Prepared, Visibility};
use analysis::diff::FileDiff;
use analysis::prepass::Prepass;
use contracts::api::files::ReviewRevision;
use contracts::api::pr::PrSummary;
use contracts::common::{PrRef, RepoRef};
use tokio::sync::Semaphore;

use crate::auth::Session;
use crate::github::mirror::{self, MirrorError};
use crate::pipeline::ingest::{self, IngestError};
use crate::pipeline::prepass::{self, PrepassRunError};
use crate::pipeline::{PrDiffError, diff_files, lines};
use crate::state::AppState;

const MAX_ENTRIES: usize = 16;
const TTL: Duration = Duration::from_secs(60);

/// A manual review could not prepare its code.
#[derive(Debug, thiserror::Error)]
pub(crate) enum LoadError {
    #[error(transparent)]
    Ingest(#[from] IngestError),
    #[error(transparent)]
    Mirror(#[from] MirrorError),
    #[error(transparent)]
    Diff(#[from] PrDiffError),
    #[error(transparent)]
    Prepass(#[from] PrepassRunError),
    #[error("manual review preparation is busy")]
    Busy,
}

/// An admitted PR's current three-dot diff and its deterministic rendering facts.
#[derive(Debug)]
pub(crate) struct Review {
    pub(crate) pr: PrSummary,
    pub(crate) pr_id: i64,
    pub(crate) repo_github_id: i64,
    base_tip: contracts::ids::CommitSha,
    view: Arc<Prepared>,
    pub(crate) files: Vec<FileDiff>,
    pub(crate) prepass: Prepass,
}

impl Review {
    pub(crate) fn source(&self) -> lines::Source<'_> {
        lines::Source {
            pr: &self.pr,
            mirror: &self.view.mirror,
            files: &self.files,
            prepass: &self.prepass,
        }
    }

    pub(crate) async fn check_write(
        &self,
        state: &AppState,
        session: &Session,
        pr: &PrRef,
        revision: &ReviewRevision,
    ) -> Result<(), IngestError> {
        if revision.base_sha != self.pr.base_sha || revision.head_sha != self.pr.head_sha {
            return Err(IngestError::HeadMoved);
        }
        let (live, _) = ingest::fetch_pull(state, session, pr).await?;
        if live.repo_github_id != self.repo_github_id
            || live.summary.head_sha != self.pr.head_sha
            || live.summary.base_sha != self.base_tip
        {
            state.manual_reviews.forget(session, pr, self);
            return Err(IngestError::HeadMoved);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ReaderPr {
    tenant: String,
    user: String,
    pr: PrRef,
}

impl ReaderPr {
    fn new(session: &Session, pr: &PrRef) -> Self {
        Self {
            tenant: session.tenant_id.clone(),
            user: session.user_id.clone(),
            pr: PrRef {
                repo: RepoRef {
                    owner: pr.repo.owner.to_ascii_lowercase(),
                    name: pr.repo.name.to_ascii_lowercase(),
                },
                number: pr.number,
            },
        }
    }
}

/// The elected task owns its gate until completion, including after its HTTP reader disconnects.
/// Duplicate callers wait on the gate without spawning another task or reserving a worker.
struct Entry<T> {
    value: OnceLock<Arc<T>>,
    gate: Arc<tokio::sync::Mutex<()>>,
}

impl<T: Send + Sync + 'static> Entry<T> {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            value: OnceLock::new(),
            gate: Arc::default(),
        })
    }

    async fn get_or_prepare(
        self: &Arc<Self>,
        slots: Arc<Semaphore>,
        work: impl Future<Output = Result<T, LoadError>> + Send + 'static,
    ) -> Result<Arc<T>, LoadError> {
        if let Some(value) = self.value.get() {
            return Ok(value.clone());
        }
        let turn = self.gate.clone().lock_owned().await;
        if let Some(value) = self.value.get() {
            return Ok(value.clone());
        }
        let entry = self.clone();
        use tracing::instrument::WithSubscriber;
        tokio::spawn(
            async move {
                let _elected = turn;
                let _worker = prepare_slot(slots).await?;
                let value = Arc::new(work.await?);
                Ok(entry.value.get_or_init(|| value).clone())
            }
            .with_current_subscriber(),
        )
        .await
        .map_err(MirrorError::Task)?
    }
}

pub(crate) struct Admitted {
    tenant: String,
    checked_at: Instant,
    pub(crate) pr: PrSummary,
    pub(crate) pr_id: i64,
    repo_github_id: i64,
    review: Arc<Entry<Review>>,
}

struct Inner {
    entries: Mutex<HashMap<ReaderPr, Arc<Entry<Admitted>>>>,
    preparations: Arc<Semaphore>,
}

/// Coalesces range and list requests for the same reader and bounds prepared diff memory.
#[derive(Clone)]
pub(crate) struct Cache(Arc<Inner>);

impl std::fmt::Debug for Cache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ManualReviewCache")
            .finish_non_exhaustive()
    }
}

impl Default for Cache {
    fn default() -> Self {
        Self(Arc::new(Inner {
            entries: Mutex::default(),
            preparations: Arc::new(Semaphore::new(2)),
        }))
    }
}

impl Cache {
    pub(crate) fn forget(&self, session: &Session, pr: &PrRef, observed: &Review) {
        let key = ReaderPr::new(session, pr);
        let mut entries = self
            .0
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if entries
            .get(&key)
            .and_then(|entry| entry.value.get())
            .and_then(|admitted| admitted.review.value.get())
            .is_some_and(|review| std::ptr::eq(review.as_ref(), observed))
        {
            entries.remove(&key);
        }
    }

    fn entry(&self, session: &Session, pr: &PrRef) -> Result<Arc<Entry<Admitted>>, LoadError> {
        let key = ReaderPr::new(session, pr);
        let mut entries = self
            .0
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        entries.retain(|_, entry| {
            entry.value.get().map_or_else(
                || Arc::strong_count(entry) > 1,
                |value| value.checked_at.elapsed() < TTL,
            )
        });
        if let Some(entry) = entries.get(&key) {
            return Ok(Arc::clone(entry));
        }
        if entries.len() >= MAX_ENTRIES {
            let oldest = entries
                .iter()
                .filter_map(|(key, entry)| Some((key, entry.value.get()?.checked_at)))
                .min_by_key(|(_, at)| *at)
                .map(|(key, _)| key.clone())
                .ok_or(LoadError::Busy)?;
            entries.remove(&oldest);
        }
        let entry = Entry::new();
        entries.insert(key, Arc::clone(&entry));
        Ok(entry)
    }

    pub(crate) async fn admit(
        &self,
        state: &AppState,
        session: &Session,
        pr: &PrRef,
    ) -> Result<Arc<Admitted>, LoadError> {
        let entry = self.entry(session, pr)?;
        let (state, session, pr) = (state.clone(), session.clone(), pr.clone());
        let slots = self.0.preparations.clone();
        entry
            .get_or_prepare(slots, async move {
                let (pull, pr_id) = ingest::fetch_pull(&state, &session, &pr).await?;
                Ok(Admitted {
                    tenant: session.tenant_id.clone(),
                    checked_at: Instant::now(),
                    pr: pull.summary,
                    pr_id,
                    repo_github_id: pull.repo_github_id,
                    review: Entry::new(),
                })
            })
            .await
    }

    /// The reader's current PR and the full diff for list, range and write routes.
    pub(crate) async fn load(
        &self,
        state: &AppState,
        session: &Session,
        pr: &PrRef,
    ) -> Result<Arc<Review>, LoadError> {
        let admitted = self.admit(state, session, pr).await?;
        self.review(state, &admitted).await
    }

    /// Reuse immutable rendering facts only after this reader's current GitHub admission.
    pub(crate) async fn symbol_view(
        &self,
        state: &AppState,
        admitted: &Arc<Admitted>,
    ) -> Result<Arc<Prepared>, LoadError> {
        let key = admitted.revision();
        if let Some(view) = state.navigation_views.ready(&key) {
            return Ok(view);
        }
        let view = self.review(state, admitted).await?.view.clone();
        state.navigation_views.publish(key, view.clone());
        Ok(view)
    }

    async fn review(
        &self,
        state: &AppState,
        admitted: &Arc<Admitted>,
    ) -> Result<Arc<Review>, LoadError> {
        let entry = admitted.review.clone();
        let state = state.clone();
        let slots = self.0.preparations.clone();
        let key = admitted.revision();
        let admitted = admitted.clone();
        entry
            .get_or_prepare(slots, async move {
                let mut pr = admitted.pr.clone();
                let base_tip = pr.base_sha.clone();
                let mirror =
                    mirror::ensure_commits(&state.config, &pr.repo, &[&pr.base_sha, &pr.head_sha])
                        .await?;
                pr.base_sha = mirror::merge_base(&mirror, &pr.base_sha, &pr.head_sha).await?;
                let files = diff_files(mirror.clone(), &pr).await?;
                let prepass = prepass::compute(&pr, &mirror, &files).await?;
                let view = Arc::new(Prepared {
                    base_sha: pr.base_sha.clone(),
                    mirror,
                    visibility: Visibility::from_diff(&files, &prepass),
                });
                state.navigation_views.publish(key, view.clone());
                Ok(Review {
                    pr,
                    pr_id: admitted.pr_id,
                    repo_github_id: admitted.repo_github_id,
                    base_tip,
                    view,
                    files,
                    prepass,
                })
            })
            .await
    }
}

async fn prepare_slot(
    slots: Arc<Semaphore>,
) -> Result<tokio::sync::OwnedSemaphorePermit, LoadError> {
    tokio::time::timeout(mirror::READ_TIMEOUT, slots.acquire_owned())
        .await
        .map_err(|_| LoadError::Busy)?
        .map_err(|_| LoadError::Busy)
}

impl Admitted {
    fn revision(&self) -> crate::pipeline::navigation::Revision {
        crate::pipeline::navigation::Revision::Manual {
            tenant: self.tenant.clone(),
            pr_id: self.pr_id,
            repo_github_id: self.repo_github_id,
            base_tip: self.pr.base_sha.clone(),
            head: self.pr.head_sha.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn duplicate_cold_request_leaves_the_other_preparation_slot_free() {
        let slots = Arc::new(Semaphore::new(2));
        let x = Entry::<u32>::new();
        let y = Entry::<u32>::new();
        let (started, running) = tokio::sync::oneshot::channel();
        let (release, gate) = tokio::sync::oneshot::channel();
        let first = tokio::spawn({
            let x = x.clone();
            let slots = slots.clone();
            async move {
                x.get_or_prepare(slots, async move {
                    started.send(()).unwrap();
                    gate.await.unwrap();
                    Ok(1)
                })
                .await
            }
        });
        running.await.unwrap();
        let duplicate =
            x.get_or_prepare(slots.clone(), async { panic!("duplicate initialization") });
        tokio::pin!(duplicate);
        tokio::select! {biased; _ = &mut duplicate => panic!("X was still preparing"), _ = std::future::ready(()) => {}}
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        assert_eq!(slots.available_permits(), 1);
        assert_eq!(
            *tokio::time::timeout(
                Duration::from_secs(2),
                y.get_or_prepare(slots.clone(), async { Ok(2) })
            )
            .await
            .unwrap()
            .unwrap(),
            2
        );
        release.send(()).unwrap();
        assert_eq!(*duplicate.await.unwrap(), 1);
        assert_eq!(slots.available_permits(), 2);
    }
}

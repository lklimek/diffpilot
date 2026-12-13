//! Deterministic manual review of an admitted pull request, independent of analysis jobs and documents.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use analysis::diff::FileDiff;
use analysis::prepass::Prepass;
use contracts::api::files::ReviewRevision;
use contracts::api::pr::PrSummary;
use contracts::common::{PrRef, RepoRef};
use tokio::sync::{OnceCell, Semaphore};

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
    mirror: PathBuf,
    pub(crate) visibility: crate::pipeline::navigation::Visibility,
    pub(crate) files: Vec<FileDiff>,
    pub(crate) prepass: Prepass,
}

impl Review {
    pub(crate) fn source(&self) -> lines::Source<'_> {
        lines::Source {
            pr: &self.pr,
            mirror: &self.mirror,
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

struct Cached {
    prepared_at: Instant,
    review: Arc<Review>,
}

type Entry = Arc<OnceCell<Cached>>;

struct Inner {
    entries: Mutex<HashMap<ReaderPr, Entry>>,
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
            .and_then(|entry| entry.get())
            .is_some_and(|entry| std::ptr::eq(entry.review.as_ref(), observed))
        {
            entries.remove(&key);
        }
    }

    fn entry(&self, session: &Session, pr: &PrRef) -> Result<Entry, LoadError> {
        let key = ReaderPr::new(session, pr);
        let mut entries = self
            .0
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        entries.retain(|_, entry| {
            entry.get().map_or_else(
                || Arc::strong_count(entry) > 1,
                |value| value.prepared_at.elapsed() < TTL,
            )
        });
        if let Some(entry) = entries.get(&key) {
            return Ok(Arc::clone(entry));
        }
        if entries.len() >= MAX_ENTRIES {
            let oldest = entries
                .iter()
                .filter_map(|(key, entry)| Some((key, entry.get()?.prepared_at)))
                .min_by_key(|(_, at)| *at)
                .map(|(key, _)| key.clone())
                .ok_or(LoadError::Busy)?;
            entries.remove(&oldest);
        }
        let entry = Arc::new(OnceCell::new());
        entries.insert(key, Arc::clone(&entry));
        Ok(entry)
    }

    /// Reads the PR with this reader's GitHub token before the first preparation or after the TTL.
    pub(crate) async fn load(
        &self,
        state: &AppState,
        session: &Session,
        pr: &PrRef,
    ) -> Result<Arc<Review>, LoadError> {
        let entry = self.entry(session, pr)?;
        if let Some(cached) = entry.get() {
            return Ok(Arc::clone(&cached.review));
        }
        let permit = self
            .0
            .preparations
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| LoadError::Busy)?;
        let (state, session, pr) = (state.clone(), session.clone(), pr.clone());
        // Keep both the slot and the revision cell until a disconnected reader's preparation finishes.
        tokio::spawn(async move {
            let _hold = permit;
            let cached = entry
                .get_or_try_init(|| async {
                    let (pull, pr_id) = ingest::fetch_pull(&state, &session, &pr).await?;
                    let mut pr = pull.summary;
                    let base_tip = pr.base_sha.clone();
                    let mirror = mirror::ensure_commits(
                        &state.config,
                        &pr.repo,
                        &[&pr.base_sha, &pr.head_sha],
                    )
                    .await?;
                    pr.base_sha = mirror::merge_base(&mirror, &pr.base_sha, &pr.head_sha).await?;
                    let files = diff_files(mirror.clone(), &pr).await?;
                    let prepass = prepass::compute(&pr, &mirror, &files).await?;
                    Ok::<_, LoadError>(Cached {
                        prepared_at: Instant::now(),
                        review: Arc::new(Review {
                            pr,
                            pr_id,
                            repo_github_id: pull.repo_github_id,
                            base_tip,
                            mirror,
                            visibility: crate::pipeline::navigation::Visibility::from_diff(
                                &files, &prepass,
                            ),
                            files,
                            prepass,
                        }),
                    })
                })
                .await?;
            Ok(Arc::clone(&cached.review))
        })
        .await
        .map_err(MirrorError::Task)?
    }
}

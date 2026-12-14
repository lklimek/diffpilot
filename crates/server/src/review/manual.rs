//! Deterministic manual review of an admitted pull request, independent of analysis jobs and documents.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;
use tokio::time::Instant;

use crate::pipeline::navigation::{Prepared, Revision, Views, Visibility};
use analysis::diff::FileDiff;
use analysis::prepass::Prepass;
use contracts::api::files::ReviewRevision;
use contracts::api::pr::PrSummary;
use contracts::common::{PrRef, RepoRef};
use tokio::sync::{OwnedMutexGuard, Semaphore};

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
    code: Arc<Code>,
    admission: Weak<Admitted>,
}

/// Only commit-derived data is shared across independent GitHub admissions.
#[derive(Debug)]
struct Code {
    view: Arc<Prepared>,
    files: Vec<FileDiff>,
    prepass: Prepass,
}

impl Review {
    pub(crate) fn source(&self) -> lines::Source<'_> {
        lines::Source {
            pr: &self.pr,
            mirror: &self.code.view.mirror,
            files: &self.code.files,
            prepass: &self.code.prepass,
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
        turn: Option<OwnedMutexGuard<()>>,
        work: impl Future<Output = Result<T, LoadError>> + Send + 'static,
    ) -> Result<Arc<T>, LoadError> {
        if let Some(value) = self.value.get() {
            return Ok(value.clone());
        }
        let turn = match turn {
            Some(turn) => turn,
            None => self.gate.clone().lock_owned().await,
        };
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
    revision: Revision,
    checked_at: Instant,
    pub(crate) pr: PrSummary,
    pub(crate) pr_id: i64,
    repo_github_id: i64,
    code: Arc<Entry<Code>>,
}

/// A ready view or the single elected preparer of a cold manual revision.
pub(crate) enum SymbolTurn {
    Ready(Arc<Prepared>),
    Prepare(OwnedMutexGuard<()>),
}

impl Admitted {
    /// Wait for this revision's elected preparation before reserving shared symbol capacity.
    pub(crate) async fn symbol_turn(&self, views: &Views) -> SymbolTurn {
        let ready = || {
            views.ready(&self.revision).or_else(|| {
                let view = self.code.value.get()?.view.clone();
                views.publish(self.revision.clone(), view.clone());
                Some(view)
            })
        };
        if let Some(view) = ready() {
            return SymbolTurn::Ready(view);
        }
        let turn = self.code.gate.clone().lock_owned().await;
        ready().map_or_else(|| SymbolTurn::Prepare(turn), SymbolTurn::Ready)
    }
}

struct Inner {
    entries: Mutex<HashMap<ReaderPr, Arc<Entry<Admitted>>>>,
    revisions: Mutex<HashMap<Revision, Weak<Entry<Code>>>>,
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
            revisions: Mutex::default(),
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
            .is_some_and(|admitted| Weak::ptr_eq(&Arc::downgrade(admitted), &observed.admission))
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

    fn revision_entry(&self, revision: &Revision) -> Result<Arc<Entry<Code>>, LoadError> {
        let mut entries = self
            .0
            .revisions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = entries.get(revision).and_then(Weak::upgrade) {
            return Ok(entry);
        }
        entries.retain(|_, entry| entry.strong_count() > 0);
        if entries.len() >= MAX_ENTRIES {
            return Err(LoadError::Busy);
        }
        let entry = Entry::new();
        entries.insert(revision.clone(), Arc::downgrade(&entry));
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
            .get_or_prepare(slots, None, async move {
                let (pull, pr_id) = ingest::fetch_pull(&state, &session, &pr).await?;
                let revision = Revision::Manual {
                    tenant: session.tenant_id.clone(),
                    pr_id,
                    repo_github_id: pull.repo_github_id,
                    base_tip: pull.summary.base_sha.clone(),
                    head: pull.summary.head_sha.clone(),
                };
                let code = state.manual_reviews.revision_entry(&revision)?;
                Ok(Admitted {
                    revision,
                    checked_at: Instant::now(),
                    pr: pull.summary,
                    pr_id,
                    repo_github_id: pull.repo_github_id,
                    code,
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
        let code = self.code(state, &admitted, None).await?;
        let mut pr = admitted.pr.clone();
        let base_tip = std::mem::replace(&mut pr.base_sha, code.view.base_sha.clone());
        Ok(Arc::new(Review {
            pr,
            base_tip,
            pr_id: admitted.pr_id,
            repo_github_id: admitted.repo_github_id,
            admission: Arc::downgrade(&admitted),
            code,
        }))
    }

    /// Reuse immutable rendering facts only after this reader's current GitHub admission.
    pub(crate) async fn symbol_view(
        &self,
        state: &AppState,
        admitted: &Arc<Admitted>,
        turn: SymbolTurn,
    ) -> Result<Arc<Prepared>, LoadError> {
        let turn = match turn {
            SymbolTurn::Ready(view) => return Ok(view),
            SymbolTurn::Prepare(turn) => turn,
        };
        let view = self.code(state, admitted, Some(turn)).await?.view.clone();
        state
            .navigation_views
            .publish(admitted.revision.clone(), view.clone());
        Ok(view)
    }

    async fn code(
        &self,
        state: &AppState,
        admitted: &Arc<Admitted>,
        turn: Option<OwnedMutexGuard<()>>,
    ) -> Result<Arc<Code>, LoadError> {
        let entry = admitted.code.clone();
        let state = state.clone();
        let slots = self.0.preparations.clone();
        let mut pr = admitted.pr.clone();
        entry
            .get_or_prepare(slots, turn, async move {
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
                Ok(Code {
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

#[cfg(test)]
mod tests {
    use super::*;
    fn admission() -> Admitted {
        let response: contracts::api::pr::ResolvePrResponse = serde_json::from_str(include_str!(
            "../../../../fixtures/pr-482/api-seed/default/pr-resolve.json"
        ))
        .unwrap();
        Admitted {
            revision: Revision::Manual {
                tenant: "reader".into(),
                pr_id: 1,
                repo_github_id: 1,
                base_tip: response.pr.base_sha.clone(),
                head: response.pr.head_sha.clone(),
            },
            pr: response.pr,
            pr_id: 1,
            repo_github_id: 1,
            checked_at: Instant::now(),
            code: Entry::new(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn symbol_admission_gives_simultaneous_readers_one_wait_each() {
        use crate::pipeline::navigation::reserve_on;
        let admitted = admission();
        let views = Views::default();
        views.publish(
            admitted.revision.clone(),
            Arc::new(Prepared {
                base_sha: admitted.pr.base_sha.clone(),
                mirror: Default::default(),
                visibility: Visibility::default(),
            }),
        );
        let slots = Arc::new(Semaphore::new(0));
        let reserve = || reserve_on(&slots, admitted.symbol_turn(&views));
        let start = Instant::now();
        let (first, second) = tokio::join!(reserve(), reserve());
        assert!(matches!(
            first,
            Err(crate::pipeline::lines::LinesError::SymbolBudget)
        ));
        assert!(matches!(
            second,
            Err(crate::pipeline::lines::LinesError::SymbolBudget)
        ));
        assert_eq!(start.elapsed(), Duration::from_secs(3));
        assert!(matches!(
            admitted.symbol_turn(&views).await,
            SymbolTurn::Ready(_)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn cold_symbol_wait_shares_one_deadline_for_election_and_permit() {
        use crate::pipeline::navigation::reserve_on;
        let admitted = admission();
        let views = Views::default();
        let slots = Arc::new(Semaphore::new(0));
        let initializer = admitted.code.gate.lock().await;
        let release = async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            drop(initializer);
        };
        let start = Instant::now();
        let (result, ()) = tokio::join!(reserve_on(&slots, admitted.symbol_turn(&views)), release);
        assert!(matches!(
            result,
            Err(crate::pipeline::lines::LinesError::SymbolBudget)
        ));
        assert_eq!(start.elapsed(), Duration::from_secs(3));
        assert!(admitted.code.gate.try_lock().is_ok());
    }

    #[tokio::test]
    async fn cancelled_initializer_keeps_its_slot_and_duplicate_reuses_its_code() {
        use crate::pipeline::navigation::{finish, reserve_on};
        let admitted = admission();
        let views = Views::default();
        let slots = Arc::new(Semaphore::new(2));
        let reserve = || reserve_on(&slots, admitted.symbol_turn(&views));
        let (SymbolTurn::Prepare(turn), permit) = reserve().await.unwrap() else {
            panic!("cold revision")
        };
        let (started, running) = tokio::sync::oneshot::channel();
        let (release, gate) = tokio::sync::oneshot::channel();
        let entry = admitted.code.clone();
        let code = Code {
            view: Arc::new(Prepared {
                base_sha: admitted.pr.base_sha.clone(),
                mirror: Default::default(),
                visibility: Visibility::default(),
            }),
            files: vec![],
            prepass: analysis::prepass::prepass(&admitted.pr.repo, &[], &[], &|_, _| None).unwrap(),
        };
        let request = tokio::spawn(finish(permit, async move {
            entry
                .get_or_prepare(Arc::new(Semaphore::new(1)), Some(turn), async move {
                    started.send(()).unwrap();
                    gate.await.unwrap();
                    Ok(code)
                })
                .await
                .unwrap()
        }));
        running.await.unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        let duplicate = reserve();
        tokio::pin!(duplicate);
        assert!(futures::poll!(&mut duplicate).is_pending());
        assert_eq!(slots.available_permits(), 1);
        release.send(()).unwrap();
        let (turn, _permit) = duplicate.await.unwrap();
        assert!(matches!(turn, SymbolTurn::Ready(_)));
        assert!(views.ready(&admitted.revision).is_some());
        assert!(admitted.code.gate.try_lock().is_ok());
    }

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
                x.get_or_prepare(slots, None, async move {
                    started.send(()).unwrap();
                    gate.await.unwrap();
                    Ok(1)
                })
                .await
            }
        });
        running.await.unwrap();
        let duplicate = x.get_or_prepare(slots.clone(), None, async {
            panic!("duplicate initialization")
        });
        tokio::pin!(duplicate);
        tokio::select! {biased; _ = &mut duplicate => panic!("X was still preparing"), _ = std::future::ready(()) => {}}
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        assert_eq!(slots.available_permits(), 1);
        assert_eq!(
            *tokio::time::timeout(
                Duration::from_secs(2),
                y.get_or_prepare(slots.clone(), None, async { Ok(2) })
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

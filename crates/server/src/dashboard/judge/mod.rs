//! LLM judgement of scanned items (plan §B, ADR-017): the ranking of a stored snapshot as `judge_work` jobs through
//! the job executor, reuse of stored judgements by the judged-input fingerprint and prompt version, the caps, and
//! the judgements the scorer reads. A failed or invalid judgement only leaves items provisional: it never fails the
//! refresh, hides an item or reaches GitHub.

mod input;
mod prompt;
mod shared;
pub(super) use shared::expires_at;
mod store;
#[cfg(test)]
mod tests;

use contracts::agent::JobKind;
use contracts::agent::judge_work::{
    InputError, JudgeItem, JudgeWorkInput, JudgeWorkOutput, MAX_ITEMS,
};
use contracts::agent::strict::StrictSchemaError;
use contracts::api::dashboard::{
    ItemKey, ItemTarget, OutdatedBecause, RankingLimit, RankingState, RefreshState, RefreshStatus,
    ScanStep, ScanStepKey, StepState,
};
use contracts::common::LlmLanguage;
use contracts::ids::{JobId, RefreshId};
use contracts::job::access::AgentAccess;
use contracts::job::result::{JobOutcome, JobResult};
use contracts::job::spec::{JobLimits, JobPriority, JobSpec, JobTarget};
use contracts::job::state::JobState;
use db::error::DbError;
use db::repo::Db;
use db::repo::dashboard::{
    JUDGEMENT_RETENTION_DAYS, JudgeCounts, JudgeSend, RankingUpdate, RankingWrite, RefreshProgress,
    RefreshRecord, SendCaps, SendReservation, StoredJudgement, TargetProof,
};
use db::repo::jobs::{JobStage, JudgeCapacity, MAX_REPAIR_RUNS};
use futures::StreamExt;
use futures::future::BoxFuture;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tokio::time::MissedTickBehavior;

use contracts::time::Timestamp;
use jiff::SignedDuration;
use jiff::tz::TimeZone;

use self::input::Candidate;
pub use self::input::JUDGE_INPUT_VERSION;
use self::store::Body;
use super::hub::AssessmentClaim;
use super::refresh::rank::{ItemJudgement, RankMode, RankRun, Ranker};
use super::refresh::{self, Scope};
use super::score::{Freshness, ScoreRules};
use super::snapshot::{self, Snapshot};
use crate::jobs::executor::{ExecutorError, JobHandle, JobRequest, JobUpdate};
use crate::model::{ModelContext, select_model_for_payer};
use crate::state::AppState;
use db::repo::dashboard::SharedPrAssessment;

/// Compare the same neutral input used for a paid request, including reader-local release context.
pub(super) fn same_assessed_input(
    old: &snapshot::StoredPr,
    current: &snapshot::StoredPr,
    key: &ItemKey,
    rules: &ScoreRules,
    at: Timestamp,
) -> bool {
    let assessed = |pr: &snapshot::StoredPr| {
        let score = super::score::score_pr(rules, &pr.facts, None, at).ok()?;
        let release = input::release_context(&score, &pr.facts.milestone_context);
        Some(input::neutral_pr(pr, key, release))
    };
    old.node_id == current.node_id
        && assessed(old).is_some_and(|previous| Some(previous) == assessed(current))
}

/// Version of the judge prompt and output schema; a mismatch makes a stored judgement stale.
pub const JUDGE_PROMPT_VERSION: u32 = 7;
/// Items sent to the judge per refresh at most, across its attempts and retries (plan §B.4).
pub const REFRESH_CAP: u32 = 48;
/// Items sent to the judge per user and local day at most, retries included (plan §B.4).
pub const DAILY_CAP: u32 = 120;
/// Further runs of a batch whose job failed or whose answer was rejected (as the pipeline's repair runs).
const RETRIES: u32 = MAX_REPAIR_RUNS;
/// How often a waiting judge job is looked at: credential pause, a running analysis job, the claim.
const TICK: Duration = Duration::from_secs(1);
/// A judge job still queued after this long, with the credential usable and no analysis job holding it, ends the
/// ranking: no runner is picking jobs up.
const UNCLAIMED_LIMIT: Duration = Duration::from_secs(10 * 60);
/// Display ids named in a failure message, at most.
const NAMED_ITEMS: usize = 5;
/// Job updates buffered between their reader task and the ranking.
const UPDATES_BUFFERED: usize = 16;

/// The ranking step: judges what the scorer asks about with `judge_work` jobs.
#[derive(Clone, Copy, Debug, Default)]
pub struct JudgeRanker;

impl Ranker for JudgeRanker {
    fn rank(&self, state: AppState, run: RankRun) -> BoxFuture<'static, ()> {
        Box::pin(rank(state, run))
    }

    fn judgements<'a>(
        &'a self,
        state: &'a AppState,
        scope: &'a Scope,
        snapshot: &'a Snapshot,
    ) -> BoxFuture<'a, Result<HashMap<ItemKey, ItemJudgement>, DbError>> {
        Box::pin(judgements(state, scope, snapshot))
    }
}

/// Why a ranking stopped before its end.
#[derive(Debug, thiserror::Error)]
enum RankError {
    /// The refresh is no longer ranking in this attempt: late results are dropped.
    #[error("the ranking was superseded, cancelled or restarted")]
    Stale,
    #[error("the dashboard data could not be read or written")]
    Db(#[from] DbError),
    #[error("the judge job could not be submitted or followed")]
    Executor(#[from] ExecutorError),
    #[error("the judge input could not be built")]
    Input(#[from] InputError),
    #[error("the judge prompt could not be rendered")]
    Prompt(#[from] crate::prompts::PromptError),
    #[error("the judge output schema is unavailable")]
    Schema(#[from] StrictSchemaError),
    #[error("the judgement could not be stored")]
    Json(#[from] serde_json::Error),
    #[error("the refresh holds no readable snapshot")]
    NoSnapshot,
    #[error("the LLM credential is not usable")]
    Unusable,
    #[error("the completed judge job used a different input or model")]
    DifferentJob,
    #[error("the judge job failed without an automatic retry")]
    JobFailed(contracts::job::result::JobFailureKind),
    #[error("a judge job was cancelled outside the ranking")]
    JobCancelled,
    #[error("no runner claimed the judge job in time")]
    Unclaimed,
}

impl RankError {
    /// The plain ranking failure message (`RankingStatus.message`).
    fn message(&self) -> &'static str {
        match self {
            Self::JobFailed(kind) => crate::api::settings::plain_failure(Some(
                db::repo::settings::CallFailure::Failed(*kind),
            )),
            Self::Unusable
            | Self::Db(db::error::DbError::CredentialUnlinked)
            | Self::Executor(ExecutorError::Db(db::error::DbError::CredentialUnlinked)) => {
                "Link your Codex account in Settings"
            }
            Self::JobCancelled => "A ranking job was cancelled",
            Self::Unclaimed => "No runner picked up the ranking job",
            Self::NoSnapshot => "The scan result could not be read",
            Self::Stale
            | Self::DifferentJob
            | Self::Db(_)
            | Self::Executor(_)
            | Self::Input(_)
            | Self::Prompt(_)
            | Self::Schema(_)
            | Self::Json(_) => "The ranking stopped on a server error",
        }
    }
}

/// How a ranking ends.
struct End {
    outcome: RankingState,
    message: Option<String>,
}

/// How a batch ended.
enum BatchEnd {
    /// Every item judged.
    Judged,
    /// Reconsider these items after a source change or a handoff, keeping each repair budget.
    Yielded(Vec<Queued>),
    /// These display ids stayed unjudged after the last run.
    Unjudged(Vec<String>),
    /// A further run of these items exceeded a cap (named) and was not sent.
    Capped(Vec<String>, RankingLimit),
}

type Claims = HashMap<String, AssessmentClaim>;

/// The catalogue observation used by this prompt, independent of the PR or issue read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CatalogueProof {
    Reader(super::score::SourceObservation),
    Public { repository: i64, floor: i64 },
}

impl CatalogueProof {
    fn for_item(source: input::Source<'_>, item: &JudgeItem) -> Option<Self> {
        let catalogue = match source {
            input::Source::Pr(pr) if item.facts.release_context.is_some() => {
                &pr.facts.milestone_context
            }
            input::Source::Issue(issue) => &issue.facts.milestone_context,
            _ => return None,
        };
        if catalogue.public_repository_id.is_none() {
            return catalogue.reader_access.map(Self::Reader);
        }
        let (repository, floor) = catalogue.public_proof()?;
        (item.facts.release_context.is_some() || item.facts.milestone.is_some())
            .then_some(Self::Public { repository, floor })
    }

    fn expired(self, now: Timestamp) -> bool {
        matches!(self, Self::Reader(proof) if shared::expires_at(proof.observed_at) <= now)
    }
}

/// An item queued for judgement.
#[derive(Clone, Debug)]
struct Queued {
    /// Snapshot floor and denial markers that belong to this exact queued payload.
    source: (i64, Vec<String>),
    scan_expires_at: Option<Timestamp>,
    catalogue: Option<CatalogueProof>,
    todos: Vec<db::repo::dashboard::TodoSource>,
    neutral: Option<shared::Neutral>,
    force: bool,
    item: JudgeItem,
    fingerprint: String,
    /// No readable judgement is stored.
    new: bool,
    /// Requested before this scan's bulk re-judge.
    requested: bool,
    /// Provisional points within a priority group.
    points: f64,
}

enum LookupStage {
    BeforeSelection,
    Selected,
}

#[derive(PartialEq)]
enum BatchScope {
    Public,
    Repository(String),
    Personal,
}

impl Queued {
    fn reader_catalogue(&self) -> bool {
        self.neutral
            .as_ref()
            .is_some_and(shared::Neutral::reader_catalogue)
    }

    fn batch_scope(&self) -> BatchScope {
        match &self.neutral {
            Some(n) if n.confirmed_public => BatchScope::Public,
            Some(_) => BatchScope::Repository(self.item.facts.place.clone()),
            None => BatchScope::Personal,
        }
    }
}

/// Ranks `run`'s snapshot and ends its ranking; a superseded or cancelled ranking (task aborted) cancels its jobs.
async fn rank(state: AppState, run: RankRun) {
    let mut guard = CancelOnDrop {
        state: state.clone(),
        refresh: run.refresh_id,
        attempt: run.attempt,
        armed: true,
    };
    let mut ranking = Ranking::new(&state, &run);
    let end = match ranking.run().await {
        Ok(None) => {
            guard.armed = false;
            return;
        }
        Ok(Some(end)) => Some(end),
        Err(RankError::Stale) => None,
        Err(error) => {
            tracing::warn!(%error, refresh = %run.refresh_id,
                "dashboard ranking stopped early; unjudged items keep their provisional scores");
            Some(End {
                outcome: RankingState::Failed,
                message: Some(error.message().to_owned()),
            })
        }
    };
    cancel_jobs(&state, run.refresh_id, Some(run.attempt)).await;
    guard.armed = false;
    let _writer = state.dashboard.readers().writer(&run.scope).await;
    match end {
        Some(end) => ranking.finish(end).await,
        None => tracing::debug!(refresh = %run.refresh_id, attempt = run.attempt,
            "dashboard ranking no longer current; its late results are dropped"),
    }
    refresh::continue_rejudges(&state, &run.scope, run.refresh_id, run.attempt, true).await;
}

/// A repair can move to a new batch or a rebuilt queue while the payer waits.
struct Repair {
    generation: u32,
    /// Keep the original catalogue proof bound to the exact input that required it.
    catalogue: Option<(CatalogueProof, String)>,
}

/// One ranking attempt in progress.
struct Ranking<'a> {
    state: &'a AppState,
    run: &'a RankRun,
    counts: JudgeCounts,
    live: RankingState,
    zone: TimeZone,
    /// The user's LLM text language, read when the ranking starts.
    language: LlmLanguage,
    /// Never-judged items left behind by the caps.
    left_provisional_keys: Vec<ItemKey>,
    /// Selected replacements still awaiting a judgement, bound to their original inputs.
    bulk_rejudges: std::collections::BTreeMap<ItemKey, String>,
    /// Fallback results for private answers rejected in this attempt stay with the payer.
    reader_only: HashMap<ItemKey, Option<TargetProof>>,
    repairs: HashMap<ItemKey, Repair>,
    private_access: shared::PrivateAccess,
    /// Since when the followed job waits for a runner (queued, credential usable, no analysis job running).
    unclaimed_since: Option<tokio::time::Instant>,
    /// Which cap left items provisional, as the ranking step's detail shows it while no other detail is given.
    provisional: Option<String>,
    left_provisional_by: Option<RankingLimit>,
}

impl<'a> Ranking<'a> {
    fn new(state: &'a AppState, run: &'a RankRun) -> Self {
        Self {
            state,
            run,
            counts: JudgeCounts::default(),
            live: RankingState::Running,
            zone: TimeZone::UTC,
            language: LlmLanguage::En,
            left_provisional_keys: Vec::new(),
            bulk_rejudges: Default::default(),
            reader_only: HashMap::new(),
            repairs: HashMap::new(),
            private_access: Default::default(),
            unclaimed_since: None,
            provisional: None,
            left_provisional_by: None,
        }
    }

    fn scope(&self) -> (&'a str, &'a str) {
        (&self.run.scope.tenant_id, &self.run.scope.user_id)
    }

    async fn run(&mut self) -> Result<Option<End>, RankError> {
        let (tenant, user) = self.scope();
        let dashboard = self.state.db.dashboard();
        retention(&self.state.db, self.state.dashboard.now()).await;
        let record = dashboard.refresh(tenant, user, self.run.refresh_id).await?;
        if record.state != RefreshState::Ranking || record.ranking_attempt != self.run.attempt {
            return Err(RankError::Stale);
        }
        self.counts.judged = record.counts.judged;
        if matches!(self.run.mode, RankMode::Rejudge | RankMode::Pending) {
            self.counts.left_provisional = record.counts.left_provisional;
            self.left_provisional_keys = record.progress.left_provisional_keys;
            self.left_provisional_by = record.progress.left_provisional_by;
        }
        self.zone = ranking_zone(self.state, tenant, user).await?;
        self.language = self.state.db.users().get(user).await?.language;
        let mut first = true;
        let mut batch = 0;
        let mut capped = HashSet::new();
        let per_refresh = matches!(self.run.mode, RankMode::Scan | RankMode::ScanWithRejudge)
            .then_some(REFRESH_CAP);
        let readers = self.state.dashboard.readers();
        loop {
            // Hold the same guard as a re-judge request until we commit the end of an empty drain.
            let writer = readers.writer(&self.run.scope).await;
            let (holder, snapshot) = snapshot::load(self.state, tenant, user)
                .await?
                .ok_or(RankError::NoSnapshot)?;
            if holder.id != self.run.refresh_id
                || holder.state != RefreshState::Ranking
                || holder.ranking_attempt != self.run.attempt
            {
                return Err(RankError::Stale);
            }
            let candidates = runtime_candidates(self.state, user, &snapshot, self.language).await?;
            self.private_access = self
                .private_scan_access(&holder, &snapshot, &candidates)
                .await?;
            let by_key: HashMap<_, _> = candidates.iter().map(|c| (&c.item.key, c)).collect();
            let keys: Vec<_> = candidates.iter().map(|c| c.item.key.clone()).collect();
            let mut rows = dashboard.judgements(tenant, user, &keys).await?;
            let scan = matches!(self.run.mode, RankMode::Scan | RankMode::ScanWithRejudge)
                .then_some(&self.private_access);
            let invalid = shared::invalid_imports(
                self.state,
                &self.run.scope,
                &candidates,
                &rows,
                &self.private_access.public,
                scan,
            )
            .await?;
            rows.retain(|row| {
                let key = &row.item_key;
                let proof = row
                    .private_request()
                    .or_else(|| self.reader_only.get(key).cloned().flatten());
                let verified = proof.filter(|p| {
                    self.private_access
                        .current(key, p, self.state.dashboard.now())
                });
                by_key.get(key).is_some_and(|c| {
                    shared::usable_record_at(
                        c,
                        row,
                        verified.map(|p| p.repository_id).or_else(|| {
                            invalid.verified_repository(key, self.state.dashboard.now())
                        }),
                    )
                })
            });
            for row in &rows {
                if let Some(proof) = self.private_access.request_proof(row) {
                    self.grant_reader(row.item_key.clone(), proof);
                }
            }
            let requested: HashSet<_> = rows
                .iter()
                .filter(|r| r.rejudge_requested_at.is_some())
                .map(|r| r.item_key.clone())
                .collect();
            let stored: HashMap<_, _> = rows
                .into_iter()
                .filter(|r| !invalid.affected.contains(&r.item_key))
                .map(|r| (r.item_key.clone(), r))
                .collect();
            let now = self.state.dashboard.now();
            dashboard.mark_seen(tenant, user, &keys, now).await?;
            let bulk = first && self.run.mode == RankMode::ScanWithRejudge;
            let (mut queue, reused) = self.queue(&snapshot, &candidates, &stored, &requested, bulk);
            // A yield can drop the old payload before we learn of a denial. Check every
            // reconstructed repair before accepting another paid prompt or a pending click.
            for q in &queue {
                let key = &q.item.key;
                if let Some((proof, fingerprint)) =
                    self.repairs.get(key).and_then(|r| r.catalogue.as_ref())
                    && (Some(*proof) != q.catalogue
                        || proof.expired(now)
                        || *fingerprint != q.fingerprint)
                {
                    self.reader_only.insert(key.clone(), None);
                }
            }
            let blocked: Vec<_> = requested
                .iter()
                .filter(|key| self.withheld(key))
                .cloned()
                .collect();
            if !blocked.is_empty() {
                dashboard
                    .request_rejudgements(tenant, user, &blocked, None, None)
                    .await?;
                readers.rejudges_dispatched(
                    &self.run.scope,
                    holder.id,
                    holder.ranking_attempt,
                    blocked.iter(),
                );
            }
            // A stale scan can still list a directly denied target. Its sibling may need a
            // personal replacement, but the denied target itself needs new evidence.
            queue.retain(|q| {
                !self.withheld(&q.item.key)
                    && (!invalid.denied_targets.contains(&q.item.key)
                        || q.requested
                        || q.neutral
                            .as_ref()
                            .is_some_and(|n| self.private_access.can_lookup(n, now)))
            });
            self.counts.reused = reused;
            if self.run.mode == RankMode::Rejudge {
                let targets = readers
                    .rejudge_targets(&self.run.scope, holder.id, holder.ranking_attempt)
                    .unwrap_or_default();
                queue.retain(|q| targets.contains(&q.item.key));
            }
            let pending = &snapshot.pending_event_items;
            if self.run.mode == RankMode::Pending {
                queue
                    .retain(|q| pending.contains(&q.item.key) && !stored.contains_key(&q.item.key));
                let previously_capped = self.left_provisional_keys.len();
                self.left_provisional_keys
                    .retain(|key| !queue.iter().any(|q| &q.item.key == key));
                let reconsidered = count(previously_capped - self.left_provisional_keys.len());
                self.counts.left_provisional =
                    self.counts.left_provisional.saturating_sub(reconsidered);
                if self.counts.left_provisional == 0 {
                    self.left_provisional_by = None;
                }
            }
            if !pending.is_empty()
                && (self.run.mode == RankMode::Pending
                    || (per_refresh.is_some()
                        && !queue.iter().any(|q| q.new && pending.contains(&q.item.key))))
            {
                // A scan leaves unsent event keys for a dedicated attempt with the daily allowance.
                dashboard
                    .clear_event_ranking(tenant, user, holder.id)
                    .await?;
            }
            if !first {
                queue.retain(|q| !capped.contains(&q.item.key));
                if queue.is_empty() {
                    self.finish(End {
                        outcome: RankingState::Finished,
                        message: None,
                    })
                    .await;
                    refresh::continue_rejudges(
                        self.state,
                        &self.run.scope,
                        holder.id,
                        holder.ranking_attempt,
                        true,
                    )
                    .await;
                    return Ok(None);
                }
            }
            drop(writer);

            if let Some(end) = self
                .rank_queue(queue, per_refresh, &mut batch, &mut capped)
                .await?
            {
                return Ok(Some(end));
            }
            first = false;
        }
    }

    async fn rank_queue(
        &mut self,
        queue: Vec<Queued>,
        per_refresh_cap: Option<u32>,
        batch: &mut u32,
        capped: &mut HashSet<ItemKey>,
    ) -> Result<Option<End>, RankError> {
        let (tenant, user) = self.scope();
        let dashboard = self.state.db.dashboard();
        let queue = self
            .reuse_shared(queue, LookupStage::BeforeSelection)
            .await?;
        let sent = dashboard
            .sent_totals(
                tenant,
                user,
                self.run.refresh_id,
                day_start(self.state.dashboard.now(), &self.zone),
            )
            .await?;
        let per_refresh = per_refresh_cap.map_or(u32::MAX, |cap| cap.saturating_sub(sent.refresh));
        let per_day = DAILY_CAP.saturating_sub(sent.day);
        let room = usize::try_from(per_refresh.min(per_day)).unwrap_or(usize::MAX);
        // Reserve room for explicit clicks and new items before selecting any bulk requests.
        let required = queue.iter().filter(|q| q.requested || q.new).count();
        let mut bulk_room = room.saturating_sub(required);
        let (mut queue, bulk_deferred): (Vec<_>, Vec<_>) = queue.into_iter().partition(|q| {
            if q.requested || q.new {
                return true;
            }
            if bulk_room == 0 {
                return false;
            }
            bulk_room -= 1;
            self.bulk_rejudges
                .insert(q.item.key.clone(), q.fingerprint.clone());
            true
        });
        let take = queue.len().min(room);
        let mut deferred: std::collections::VecDeque<_> = queue.split_off(take).into();
        deferred.extend(bulk_deferred);
        let reused = self.counts.reused;
        let lines = vec![format!(
            "ranking: {take} items to judge, {reused} judgements reused"
        )];
        let total = self.counts.judged + count(take);
        self.note(Some(total), None, &lines).await?;
        self.write_state().await?;
        self.publish().await;
        tracing::info!(user_id = %user, refresh = %self.run.refresh_id, attempt = self.run.attempt,
            queued = take, reused, deferred = deferred.len(), "dashboard ranking started");
        let mut not_ranked: Vec<String> = Vec::new();
        while !queue.is_empty() {
            let (selected, mut claims) = self.next_batch(&mut queue).await?;
            // Another payer may have published between our first lookup and acquiring this batch.
            // next_batch groups equal generations. Only an actual hit before the first
            // send frees capacity. A stale observation still needs its slot on rebuild.
            let unpaid = self.generation(&selected[0]) == 0;
            let reused = self.counts.reused;
            let selected = self.reuse_shared(selected, LookupStage::Selected).await?;
            let free = if unpaid {
                usize::try_from(self.counts.reused - reused).unwrap_or_default()
            } else {
                0
            }
            .min(deferred.len());
            for next in deferred.drain(..free) {
                if !next.requested && !next.new {
                    self.bulk_rejudges
                        .insert(next.item.key.clone(), next.fingerprint.clone());
                }
                queue.push(next);
            }
            if selected.is_empty() {
                continue;
            }
            *batch += 1;
            let reason = match self
                .batch(*batch, &selected, per_refresh_cap, &mut claims)
                .await?
            {
                BatchEnd::Judged => continue,
                BatchEnd::Yielded(pending) => {
                    queue.extend(pending);
                    continue;
                }
                BatchEnd::Unjudged(ids) => {
                    not_ranked = ids;
                    "a batch could not be judged".to_owned()
                }
                BatchEnd::Capped(ids, cap) => {
                    self.left_provisional_by = Some(cap);
                    not_ranked = ids;
                    self.left_provisional_keys
                        .extend(queue.iter().filter(|q| q.new).map(|q| q.item.key.clone()));
                    limit_note(cap)
                }
            };
            let unsent = queue.len();
            if unsent == 0 {
                break;
            }
            self.counts.left_provisional += count(unsent);
            self.write_state().await?;
            self.note(
                None,
                None,
                &[format!("{} left provisional: {reason}", items(unsent))],
            )
            .await?;
            break;
        }
        deferred.retain(|q| q.requested || q.new);
        if !deferred.is_empty() {
            if self.run.mode != RankMode::Rejudge {
                self.counts.left_provisional += count(deferred.len());
            }
            capped.extend(deferred.iter().map(|q| q.item.key.clone()));
            self.left_provisional_keys.extend(
                deferred
                    .iter()
                    .filter(|q| q.new)
                    .map(|q| q.item.key.clone()),
            );
            let cap = if per_day < per_refresh {
                RankingLimit::Daily
            } else {
                RankingLimit::PerRefresh
            };
            let note = format!(
                "{} left provisional: {}",
                items(deferred.len()),
                limit_note(cap)
            );
            self.left_provisional_by = Some(cap);
            self.provisional = Some(note.clone());
            self.note(None, None, &[note]).await?;
            self.write_state().await?;
        }
        if not_ranked.is_empty() {
            return Ok(None);
        }
        let named = not_ranked
            .iter()
            .take(NAMED_ITEMS)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let more = not_ranked.len().saturating_sub(NAMED_ITEMS);
        let message = if more > 0 {
            format!(
                "{} items could not be judged ({named} and {more} more)",
                not_ranked.len()
            )
        } else {
            format!("{} items could not be judged ({named})", not_ranked.len())
        };
        self.note(
            None,
            None,
            &[format!("not ranked: {}", not_ranked.join(", "))],
        )
        .await?;
        Ok(Some(End {
            outcome: RankingState::Failed,
            message: Some(message),
        }))
    }

    async fn private_scan_access(
        &self,
        holder: &RefreshRecord,
        snapshot: &Snapshot,
        candidates: &[Candidate<'_>],
    ) -> Result<shared::PrivateAccess, DbError> {
        // Retry, single-item and event rankings can use historical snapshots without a new access check.
        let generation = snapshot.private_generation.unwrap_or(0);
        let fresh = snapshot.private_generation.is_some()
            && matches!(self.run.mode, RankMode::Scan | RankMode::ScanWithRejudge)
            && self.run.attempt == 0
            && snapshot.prs_reread_at.is_none()
            && snapshot
                .last_event_at
                .is_none_or(|at| at <= holder.started_at);
        if candidates.is_empty() {
            return Ok(Default::default());
        }
        let (tenant, user) = self.scope();
        let floor = self
            .reader_only
            .values()
            .flatten()
            .map(|p| p.generation)
            .chain(
                snapshot
                    .issues
                    .iter()
                    .filter_map(|i| Some(i.access?.generation)),
            )
            .fold(generation, i64::min);
        let denied = self
            .state
            .db
            .dashboard()
            .denial_versions(tenant, user, floor)
            .await?;
        let mut access = shared::PrivateAccess::from_scan(
            candidates,
            fresh.then_some((holder.started_at, snapshot.scanned_at)),
            generation,
            denied,
        );
        access.public = shared::public_observations(snapshot, candidates);
        Ok(access)
    }

    /// Rebuild private source evidence from the snapshot protected by the caller's reader writer.
    async fn reload_private_access(&mut self) -> Result<Snapshot, RankError> {
        let (tenant, user) = self.scope();
        let (holder, snapshot) = snapshot::load(self.state, tenant, user)
            .await?
            .ok_or(RankError::NoSnapshot)?;
        if holder.id != self.run.refresh_id
            || holder.ranking_attempt != self.run.attempt
            || holder.state != RefreshState::Ranking
        {
            return Err(RankError::Stale);
        }
        let candidates = runtime_candidates(self.state, user, &snapshot, self.language).await?;
        self.private_access = self
            .private_scan_access(&holder, &snapshot, &candidates)
            .await?;
        Ok(snapshot)
    }

    fn grant_reader(&mut self, key: ItemKey, proof: TargetProof) {
        // A proof rebuilt from a stripped snapshot cannot reopen a withheld repair in this attempt.
        if !matches!(self.reader_only.get(&key), Some(None)) {
            self.reader_only.insert(key, Some(proof));
        }
    }

    fn personal(&self, key: &ItemKey) -> bool {
        matches!(self.reader_only.get(key), Some(Some(proof)) if proof.local)
    }

    fn withheld(&self, key: &ItemKey) -> bool {
        let now = self.state.dashboard.now();
        if self.private_access.catalogue_withheld(key, now) {
            return true;
        }
        match self.reader_only.get(key) {
            Some(proof) => proof
                .as_ref()
                .is_none_or(|p| !self.private_access.current(key, p, now)),
            None => {
                self.private_access.denied_targets.contains(key)
                    // Only PRs can renew missing evidence during this ranking.
                    || (self.private_access.unverified(key) && matches!(key.target(), ItemTarget::Issue { .. }))
                    || self
                        .private_access
                        .scan_expiry(key)
                        .is_some_and(|at| at <= now)
            }
        }
    }

    fn reserved_pull(&self, queued: &Queued) -> Option<db::repo::dashboard::ReservedPull> {
        let neutral = queued.neutral.as_ref()?;
        let proof = self
            .reader_only
            .get(&queued.item.key)
            .and_then(Option::as_ref)
            .filter(|_| neutral.repository_id.is_none());
        Some(db::repo::dashboard::ReservedPull {
            identity: neutral.identity(proof.map(|p| p.repository_id))?,
            reader_verified: proof.is_some(),
            proof: proof.cloned(),
        })
    }

    fn can_send(&self, queued: &Queued) -> bool {
        let key = &queued.item.key;
        self.private_access.matches(queued)
            && (queued.neutral.is_none() || self.reserved_pull(queued).is_some())
            && queued
                .catalogue
                .is_none_or(|p| !p.expired(self.state.dashboard.now()))
            && !self.withheld(key)
            && (!self.private_access.requires_reader(key)
                || self.reader_only.contains_key(key)
                || (!self.private_access.unverified(key)
                    && queued
                        .scan_expires_at
                        .is_some_and(|at| self.state.dashboard.now() < at)))
    }

    async fn reuse_shared(
        &mut self,
        mut queue: Vec<Queued>,
        stage: LookupStage,
    ) -> Result<Vec<Queued>, RankError> {
        let (tenant, _) = self.scope();
        let now = self.state.dashboard.now();
        let keys: Vec<_> = queue
            .iter()
            .filter(|q| !q.force && !self.personal(&q.item.key))
            .filter_map(|q| {
                q.neutral
                    .as_ref()
                    .filter(|n| self.private_access.can_lookup(n, now))
                    .map(|n| n.lookup_key())
            })
            .collect();
        let mut hits = shared::lookup(
            &self.state.db,
            &self.run.scope,
            &keys,
            &self.private_access.public,
        )
        .await?;
        // Events and plug-in rereads can replace the snapshot while a ranking waits. Re-prove every
        // source against the current document and serialize the reader's import with those writes.
        let unknown: HashSet<_> = queue
            .iter()
            .filter(|q| {
                self.private_access.unverified(&q.item.key)
                    && !self.reader_only.contains_key(&q.item.key)
                    && !self.withheld(&q.item.key)
            })
            .map(|q| q.item.key.clone())
            .collect();
        let _writer = if !unknown.is_empty() || !hits.is_empty() {
            let writer = self.state.dashboard.readers().writer(&self.run.scope).await;
            let snapshot = self.reload_private_access().await?;
            hits.values_mut().for_each(|rows| {
                rows.retain(|r| {
                    shared::matches_public_sources(&self.private_access.public, &r.version.public)
                })
            });
            queue.retain_mut(|q| {
                if matches!(stage, LookupStage::BeforeSelection) {
                    self.private_access
                        .renew_observation(q, self.generation(q) == 0);
                }
                self.private_access.matches(q)
            });
            let requested = queue
                .iter()
                .filter(|q| (q.requested && !q.force) || unknown.contains(&q.item.key))
                .filter_map(|q| {
                    let n = q
                        .neutral
                        .as_ref()
                        .filter(|_| self.private_access.requires_reader(&q.item.key))?;
                    Some((q.item.key.clone(), n.variant.clone()))
                })
                .collect();
            let local = self
                .private_access
                .open(
                    &mut hits,
                    self.state,
                    &self.run.scope,
                    &snapshot,
                    self.language,
                    &requested,
                )
                .await?;
            self.counts.reused += self
                .reuse_verified_payers(&mut queue, &local.grants)
                .await?;
            self.reader_only
                .extend(local.denied_targets.into_iter().map(|k| (k, None)));
            for (key, proof) in local.grants {
                self.grant_reader(key, proof);
            }
            Some(writer)
        } else {
            None
        };
        queue.retain(|q| self.can_send(q));
        let mut cached = Vec::new();
        for q in &queue {
            if !q.force
                && let Some(n) = &q.neutral
                && let Some(answers) = hits.get(&q.item.key)
                && let Some((id, record)) = shared::versioned_projection(
                    n,
                    answers,
                    q.requested,
                    self.state.dashboard.now(),
                )?
            {
                cached.push((id, record));
            }
        }
        if cached.is_empty() {
            return Ok(queue);
        }
        let imported: HashSet<_> = self
            .state
            .db
            .dashboard()
            .import_assessments(
                tenant,
                &self.run.scope.user_id,
                Some((self.run.refresh_id, self.run.attempt)),
                &cached,
                || self.state.dashboard.now(),
            )
            .await?
            .into_iter()
            .collect();
        for key in &imported {
            self.repairs.remove(key);
        }
        self.counts.reused += count(imported.len());
        Ok(queue
            .into_iter()
            .filter(|q| !imported.contains(&q.item.key))
            .collect())
    }

    /// Reconsider payer rows missed before the authenticated read supplied a partial PR's repository ID.
    async fn reuse_verified_payers(
        &mut self,
        queue: &mut Vec<Queued>,
        grants: &HashMap<ItemKey, TargetProof>,
    ) -> Result<u32, DbError> {
        let targets: HashMap<_, _> = queue
            .iter()
            .filter(|q| q.new && !q.requested)
            .filter_map(|q| {
                Some((
                    q.item.key.clone(),
                    (q.neutral.as_ref()?, grants.get(&q.item.key)?),
                ))
            })
            .collect();
        let keys: Vec<_> = targets.keys().cloned().collect();
        let (tenant, user) = self.scope();
        let dashboard = self.state.db.dashboard();
        let mut reused = HashSet::new();
        let mut outdated = HashSet::new();
        for row in dashboard.judgements(tenant, user, &keys).await? {
            let Some(&(neutral, proof)) = targets.get(&row.item_key) else {
                continue;
            };
            if proof.expires_at <= self.state.dashboard.now()
                || !neutral.can_renew(&row, proof)
                || body_of(&row).is_none()
                || !dashboard
                    .renew_payer_binding(tenant, user, &row, proof)
                    .await?
            {
                continue;
            }
            if self.run.mode == RankMode::ScanWithRejudge && !fresh(&row, &neutral.fingerprint()) {
                outdated.insert(row.item_key);
            } else {
                self.repairs.remove(&row.item_key);
                reused.insert(row.item_key);
            }
        }
        queue.retain_mut(|q| {
            if outdated.contains(&q.item.key) {
                q.new = false;
                q.force = true;
            }
            !reused.contains(&q.item.key)
        });
        Ok(count(reused.len()))
    }

    fn generation(&self, q: &Queued) -> u32 {
        self.repairs.get(&q.item.key).map_or(0, |r| r.generation)
    }

    /// Take immediately available work first. Only if every remaining key is held do we wait
    /// for the first available claim, holding no other family's lock.
    async fn next_batch(
        &self,
        queue: &mut Vec<Queued>,
    ) -> Result<(Vec<Queued>, Claims), RankError> {
        let (tenant, user) = self.scope();
        let readers = self.state.dashboard.readers();
        let mut acquired: Option<(String, AssessmentClaim)> = None;
        loop {
            let mut first = None;
            let mut claims = Claims::new();
            let mut waiting = Vec::new();
            let selected: Vec<_> = queue
                .extract_if(.., |q| {
                    // The job has one generation, even when a handoff mixed repairs with fresh work.
                    let scope = (q.batch_scope(), self.generation(q));
                    if first.as_ref().is_some_and(|group| *group != scope) {
                        return false;
                    }
                    if let Some(n) = q.neutral.as_ref().filter(|n| {
                        !self.personal(&q.item.key)
                            && self
                                .private_access
                                .can_lookup(n, self.state.dashboard.now())
                    }) {
                        let claim = if acquired
                            .as_ref()
                            .is_some_and(|(family, _)| family == &n.family)
                        {
                            acquired.take().map(|(_, claim)| claim)
                        } else {
                            let slot = readers.assessment_slot(tenant, &n.family);
                            let claim = slot.clone().try_claim();
                            if claim.is_none() {
                                waiting.push((n.family.clone(), slot));
                            }
                            claim
                        };
                        let Some(claim) = claim else {
                            return false;
                        };
                        claims.insert(n.family.clone(), claim);
                    }
                    first = Some(scope);
                    true
                })
                .take(MAX_ITEMS)
                .collect();
            if !selected.is_empty() {
                return Ok((selected, claims));
            }
            let ready = match self.state.db.llm_credentials().get(user).await {
                Ok(c) => {
                    c.linked
                        && c.unusable_since.is_none()
                        && !c.claims_paused(Timestamp::now())
                        && self.state.db.jobs().judge_capacity(user).await?
                            == JudgeCapacity::Available
                }
                Err(DbError::NotFound) => false,
                Err(e) => return Err(e.into()),
            };
            if ready {
                let mut waits: futures::stream::FuturesUnordered<_> = waiting
                    .into_iter()
                    .map(|(family, slot)| async move { (family, slot.wait().await) })
                    .collect();
                tokio::select! {
                    claim = waits.next() => acquired = claim,
                    _ = tokio::time::sleep(TICK * 2) => {}
                }
            } else {
                tokio::time::sleep(TICK).await;
            }
        }
    }

    /// Requests first, followed by never-judged items by provisional score, and the count of fresh answers reused.
    fn queue(
        &mut self,
        snapshot: &Snapshot,
        candidates: &[Candidate<'_>],
        stored: &HashMap<ItemKey, StoredJudgement>,
        requests: &HashSet<ItemKey>,
        rejudge_outdated: bool,
    ) -> (Vec<Queued>, u32) {
        let rules = ScoreRules::new(&snapshot.own_login, &snapshot.settings);
        // A renewed source may eject an admitted replacement from the inner queue.
        // Consume its admission once. rank_queue rechecks access and both caps before
        // recording the replacements that are still eligible on this drain.
        let admitted = std::mem::take(&mut self.bulk_rejudges);
        let mut queue = Vec::new();
        let mut reused = 0;
        for candidate in candidates.iter().filter(|c| c.asked()) {
            let record = stored.get(&candidate.item.key).filter(|r| {
                !r.input_fingerprint.ends_with(":provisional")
                    || candidate
                        .neutral
                        .as_ref()
                        .is_some_and(|n| !older(r) && n.compatible(r))
            });
            let body = record.and_then(body_of);
            let requested = requests.contains(&candidate.item.key);
            if let Some(record) =
                record.filter(|r| !requested && body.is_some() && candidate_fresh(r, candidate))
            {
                if record.refresh_id != Some(self.run.refresh_id) {
                    reused += 1;
                }
                continue;
            }
            if !requested
                && matches!(candidate.source, input::Source::Pr(pr) if pr.auto_judge_blocked)
            {
                continue;
            }
            let localization = candidate
                .neutral
                .as_ref()
                .is_some_and(|n| record.is_some_and(|r| !older(r) && n.compatible(r)))
                && body
                    .as_ref()
                    .is_some_and(|b| b.language != Some(self.language) || b.why.is_empty());
            if localization && !requested {
                reused += 1;
                continue;
            }
            let fingerprint = candidate
                .neutral
                .as_ref()
                .map_or_else(|| candidate.fingerprint.clone(), |n| n.fingerprint());
            if body.is_some()
                && !requested
                && !rejudge_outdated
                && admitted.get(&candidate.item.key) != Some(&fingerprint)
            {
                continue;
            }
            let inherited = record
                .zip(body.as_ref())
                .map(|(record, body)| body.judgement(record.judged_at, Freshness::Inherited));
            let points = candidate
                .score(&rules, inherited.as_ref(), snapshot.scanned_at)
                .map_or(candidate.scored.points, |scored| scored.points);
            let mut item = candidate
                .neutral
                .as_ref()
                .map_or_else(|| candidate.item.clone(), |n| n.item.clone());
            let todo_source = self.private_access.todo(&item.key);
            // Personal issue and mixed-batch answers lack immutable whole-prompt provenance.
            if let Some(task) = todo_source
                && record.is_some_and(|row| row.input_fingerprint == candidate.fingerprint)
                && let Some(previous) = body
                    .as_ref()
                    .filter(|b| b.todo_source.as_ref() == Some(task))
            {
                item.previous = Some(input::previous(previous, self.language));
            }
            let todos = todo_source
                .into_iter()
                .chain(
                    item.suggested_merges
                        .iter()
                        .filter_map(|key| self.private_access.todo(key)),
                )
                .cloned()
                .collect();
            queue.push(Queued {
                catalogue: CatalogueProof::for_item(candidate.source, &item),
                scan_expires_at: self.private_access.scan_expiry(&item.key),
                source: (
                    self.private_access.floor(&item.key),
                    self.private_access.paid_markers(&item.key, None),
                ),
                todos,
                item,
                fingerprint,
                neutral: candidate.neutral.clone(),
                force: body.is_some() && !localization,
                new: body.is_none(),
                requested,
                points,
            });
        }
        queue.sort_by(|a, b| {
            b.requested
                .cmp(&a.requested)
                .then_with(|| a.new.cmp(&b.new))
                .then_with(|| b.points.total_cmp(&a.points))
                .then_with(|| a.item.key.cmp(&b.item.key))
        });
        (queue, reused)
    }

    /// Judges one batch, running it again for the items whose answer failed or was rejected while runs are left
    /// and the caps allow it. Every run's items are counted against the caps before its job is submitted.
    async fn batch(
        &mut self,
        batch: u32,
        items: &[Queued],
        per_refresh: Option<u32>,
        claims: &mut Claims,
    ) -> Result<BatchEnd, RankError> {
        let ids = |pending: &[&Queued]| pending.iter().map(|q| q.item.id.clone()).collect();
        let mut pending: Vec<&Queued> = items.iter().collect();
        for generation in self.generation(&items[0])..=RETRIES {
            claims.retain(|family, _| {
                pending
                    .iter()
                    .any(|q| q.neutral.as_ref().is_some_and(|n| &n.family == family))
            });
            let job = JobId::new_random();
            let cap = match self.reserve(job, &pending, per_refresh).await? {
                SendReservation::Reserved => None,
                SendReservation::Stale => return Err(RankError::Stale),
                SendReservation::SourcesChanged => {
                    return Ok(BatchEnd::Yielded(pending.into_iter().cloned().collect()));
                }
                SendReservation::OverRefreshCap => Some(RankingLimit::PerRefresh),
                SendReservation::OverDailyCap => Some(RankingLimit::Daily),
            };
            if let Some(cap) = cap {
                tracing::info!(refresh = %self.run.refresh_id, batch, generation, items = pending.len(), ?cap,
                    "dashboard judge batch not sent: the ranking cap is reached");
                self.left_provisional_keys
                    .extend(pending.iter().filter(|q| q.new).map(|q| q.item.key.clone()));
                return Ok(BatchEnd::Capped(ids(&pending), cap));
            }
            let input = JudgeWorkInput {
                items: pending.iter().map(|q| q.item.clone()).collect(),
            };
            let submitted = self
                .submit(job, batch, generation, &input, pending[0].neutral.as_ref())
                .await;
            if !matches!(&submitted, Ok(handle) if handle.job_id == job) {
                self.release(job).await?;
            }
            let handle = submitted?;
            let Some(result) = self.follow(&handle, claims).await? else {
                // A handoff stops following the job. Read the committed cancellation,
                // including usage carried from a pause before it returned to the queue.
                let cancelled = self
                    .state
                    .db
                    .jobs()
                    .get(handle.job_id)
                    .await?
                    .result
                    .filter(|r| matches!(r.outcome, JobOutcome::Cancelled))
                    .ok_or(RankError::JobCancelled)?;
                return Ok(self.yield_cancelled(pending, generation, &cancelled));
            };
            if matches!(result.outcome, JobOutcome::Cancelled) {
                let _writer = self.state.dashboard.readers().writer(&self.run.scope).await;
                self.reload_private_access().await?;
                if pending.iter().any(|q| !self.can_send(q)) {
                    return Ok(self.yield_cancelled(pending, generation, &result));
                }
            }
            pending = self.apply(handle.job_id, &input, pending, result).await?;
            if pending.is_empty() {
                break;
            }
            self.advance_repairs(&pending, generation);
            tracing::info!(refresh = %self.run.refresh_id, batch, generation, items = pending.len(),
                "dashboard judge batch left items unjudged; judging them again while runs are left");
        }
        Ok(if pending.is_empty() {
            BatchEnd::Judged
        } else {
            BatchEnd::Unjudged(ids(&pending))
        })
    }

    /// Match the daily refund rule. A cancelled job can have spent tokens before a usage pause.
    fn yield_cancelled(
        &mut self,
        pending: Vec<&Queued>,
        generation: u32,
        result: &JobResult,
    ) -> BatchEnd {
        if result
            .usage
            .is_some_and(|u| u.input_tokens != 0 || u.output_tokens != 0)
        {
            self.advance_repairs(&pending, generation);
        }
        // Even exhausted items can reuse another payer's answer. The generation bound in
        // batch prevents them from reserving another run if that lookup misses.
        BatchEnd::Yielded(pending.into_iter().cloned().collect())
    }

    fn advance_repairs(&mut self, pending: &[&Queued], generation: u32) {
        for q in pending {
            self.repairs.insert(
                q.item.key.clone(),
                Repair {
                    generation: generation + 1,
                    catalogue: q.catalogue.map(|proof| (proof, q.fingerprint.clone())),
                },
            );
        }
    }

    /// Counts `items` as sent against both caps; the limit reached when they do not fit (nothing counted).
    async fn reserve(
        &mut self,
        job_id: JobId,
        items: &[&Queued],
        per_refresh: Option<u32>,
    ) -> Result<SendReservation, RankError> {
        let (tenant, user) = self.scope();
        let _writer = self.state.dashboard.readers().writer(&self.run.scope).await;
        self.reload_private_access().await?;
        let sent_at = self.state.dashboard.now();
        let mut markers = std::collections::BTreeMap::new();
        let mut catalogues = std::collections::BTreeMap::new();
        let mut expires_at = None;
        for q in items {
            let key = &q.item.key;
            if let Some(CatalogueProof::Public { repository, floor }) = q.catalogue {
                markers.entry(floor).or_insert_with(Vec::new).extend(
                    db::repo::dashboard::PrivateSource::public_catalogue_markers(repository),
                );
            }
            if let Some(CatalogueProof::Reader(catalogue)) = q.catalogue {
                expires_at = expires_at
                    .into_iter()
                    .chain(Some(shared::expires_at(catalogue.observed_at)))
                    .min();
                catalogues
                    .entry(catalogue.generation)
                    .or_insert_with(std::collections::BTreeSet::new)
                    .insert(catalogue.repository_id);
            }
            let grant = self
                .reader_only
                .get(key)
                .and_then(Option::as_ref)
                .filter(|_| !q.reader_catalogue());
            let expiry = grant.map(|p| p.expires_at).or_else(|| {
                self.private_access
                    .scan_expiry(key)
                    .into_iter()
                    .chain(q.scan_expires_at)
                    .min()
            });
            expires_at = expires_at.into_iter().chain(expiry).min();
            let floor = grant.map_or(q.source.0, |proof| proof.generation);
            let keys = self.private_access.paid_markers(key, grant);
            if !keys.is_empty() {
                markers.entry(floor).or_insert_with(Vec::new).extend(keys);
            }
        }
        let mut todos = items
            .iter()
            .flat_map(|q| q.todos.iter().cloned())
            .collect::<Vec<_>>();
        todos.sort_unstable_by_key(|task| task.id);
        todos.dedup();
        for task in &todos {
            markers.entry(task.generation).or_default().extend([
                db::repo::dashboard::TODO_OPT_OUT.to_owned(),
                db::repo::dashboard::todo_project_marker(&task.project),
            ]);
        }
        let pulls = items
            .iter()
            .filter_map(|q| Some((q.item.key.clone(), self.reserved_pull(q)?)))
            .collect();
        let sources = db::repo::dashboard::SendSources {
            pulls,
            groups: markers,
            catalogues,
            expires_at,
            todos,
        };
        let reserved = self
            .state
            .db
            .dashboard()
            .reserve_sends(
                tenant,
                user,
                self.run.refresh_id,
                self.run.attempt,
                JudgeSend {
                    private_sources: Some((&sources, &|| items.iter().all(|q| self.can_send(q)))),
                    job_id,
                    items: count(items.len()),
                    sent_at,
                    day_start: day_start(sent_at, &self.zone),
                },
                SendCaps {
                    per_refresh,
                    per_day: DAILY_CAP,
                },
            )
            .await?;
        if reserved == SendReservation::SourcesChanged {
            // The settings or snapshot can change after the first read but before SQLite grants the reservation.
            // Rebuild the source set so this exact payload leaves the queue before another attempt.
            self.reload_private_access().await?;
        } else if reserved == SendReservation::Reserved {
            self.state.dashboard.readers().rejudges_dispatched(
                &self.run.scope,
                self.run.refresh_id,
                self.run.attempt,
                items.iter().map(|q| &q.item.key),
            );
        }
        Ok(reserved)
    }

    async fn release(&self, job: JobId) -> Result<(), RankError> {
        let (tenant, user) = self.scope();
        if self
            .state
            .db
            .dashboard()
            .release_send(tenant, user, job, self.state.dashboard.now())
            .await?
        {
            tracing::info!(user_id = %user, refresh = %self.run.refresh_id, %job,
                "unused dashboard judge reservation released after submission");
        }
        Ok(())
    }

    async fn submit(
        &self,
        job_id: JobId,
        batch: u32,
        generation: u32,
        input: &JudgeWorkInput,
        neutral: Option<&shared::Neutral>,
    ) -> Result<JobHandle, RankError> {
        crate::jobs::payer::require_linked(&self.state.db, &self.run.scope.user_id)
            .await
            .map_err(|error| match error {
                crate::jobs::payer::PayerError::Missing => RankError::Unusable,
                crate::jobs::payer::PayerError::Db(error) => RankError::Db(error),
            })?;
        let payer = contracts::ids::UserId(self.run.scope.user_id.clone());
        let spec = JobSpec {
            job_id,
            attempt: 0,
            kind: JobKind::JudgeWork,
            target: JobTarget::Dashboard {
                refresh_id: self.run.refresh_id,
            },
            prompt: if let Some(n) = neutral {
                prompt::render_neutral(input, self.language, n.confirmed_public)?
            } else {
                prompt::render(input, self.language)?
            },
            output_schema: contracts::agent::output_schema(JobKind::JudgeWork)?,
            flow_file: None,
            assessment: None,
            pr_data: None,
            model: if let Some(n) = neutral {
                n.model.clone()
            } else {
                select_model_for_payer(
                    &self.state.db,
                    &payer,
                    JobKind::JudgeWork,
                    &ModelContext::default(),
                )
                .await?
            },
            limits: JobLimits::default(),
            payer,
            session: None,
            working_session: None,
            context_pack: None,
            skills: Vec::new(),
            access: AgentAccess::default(),
        };
        let handle = self
            .state
            .executor
            .submit(JobRequest {
                spec,
                priority: JobPriority::Interactive,
                stage: JobStage::Judge {
                    refresh: self.run.refresh_id,
                    batch,
                },
                generation,
                pr_repo: None,
            })
            .await?;
        tracing::debug!(refresh = %self.run.refresh_id, job = %handle.job_id, batch, generation,
            items = input.items.len(), "dashboard judge job submitted");
        Ok(handle)
    }

    /// Follows a judge job to its result, keeping the ranking state in step with it. The job's updates are read
    /// by their own task: a read suspended by a tick could otherwise hold a database connection the tick needs.
    async fn follow(
        &mut self,
        handle: &JobHandle,
        claims: &Claims,
    ) -> Result<Option<JobResult>, RankError> {
        let (sender, mut updates) = mpsc::channel(UPDATES_BUFFERED);
        let mut stream = self.state.executor.events(handle);
        let _reader = AbortOnDrop(
            tokio::spawn(async move {
                while let Some(update) = stream.next().await {
                    if sender.send(update).await.is_err() {
                        break;
                    }
                }
            })
            .abort_handle(),
        );
        self.unclaimed_since = None;
        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                update = updates.recv() => match update {
                    Some(Ok(JobUpdate::Finished { result, .. })) => return Ok(Some(result)),
                    Some(Ok(_)) => {},
                    Some(Err(error)) => return Err(error.into()),
                    None => return Err(ExecutorError::Closed.into()),
                },
                _ = ticks.tick() => {},
            }
            if self.observe(handle.job_id, claims).await? {
                return Ok(None);
            }
        }
    }

    /// Reports payer pauses and counts time while a queued judge job is eligible for a claim.
    async fn observe(&mut self, job: JobId, claims: &Claims) -> Result<bool, RankError> {
        let db = &self.state.db;
        let record = db.jobs().get(job).await?;
        let (live, unclaimed) = match record.state {
            JobState::Paused => (RankingState::Paused, false),
            JobState::Queued => {
                let credential = match db.llm_credentials().get(&record.spec.payer.0).await {
                    Ok(c) if c.linked && c.unusable_since.is_none() => c,
                    Ok(_) | Err(DbError::NotFound) => return Err(RankError::Unusable),
                    Err(error) => return Err(error.into()),
                };
                if credential.claims_paused(Timestamp::now()) {
                    (RankingState::Paused, false)
                } else {
                    match db.jobs().judge_capacity(&record.spec.payer.0).await? {
                        JudgeCapacity::Available => (RankingState::Running, true),
                        JudgeCapacity::WaitingForAnalysis => {
                            (RankingState::WaitingForAnalysis, false)
                        }
                        JudgeCapacity::Occupied => (RankingState::Running, false),
                    }
                }
            }
            JobState::Claimed
            | JobState::Running
            | JobState::Succeeded
            | JobState::Failed
            | JobState::Cancelled => (RankingState::Running, false),
        };
        self.unclaimed_since = unclaimed.then(|| {
            self.unclaimed_since
                .unwrap_or_else(tokio::time::Instant::now)
        });
        let expired = self
            .unclaimed_since
            .is_some_and(|since| since.elapsed() >= UNCLAIMED_LIMIT);
        let blocked = !unclaimed && matches!(record.state, JobState::Paused | JobState::Queued);
        let handoff = blocked && claims.values().any(AssessmentClaim::has_ready_waiter);
        if (expired || handoff)
            && db
                .jobs()
                .cancel_waiting_judge(job, self.state.dashboard.now())
                .await?
        {
            // A runner that claimed concurrently wins the transaction. Only an unclaimed job can yield.
            if handoff {
                return Ok(true);
            }
            tracing::warn!(refresh = %self.run.refresh_id, %job,
                "dashboard judge job was never claimed; the ranking ends and items stay provisional");
            return Err(RankError::Unclaimed);
        }
        if live != self.live {
            self.live = live;
            self.write_state().await?;
            tracing::debug!(refresh = %self.run.refresh_id, state = ?live, "dashboard ranking state changed");
            self.publish().await;
        }
        Ok(false)
    }

    /// Stores the valid answers of a finished job; returns the items to judge again.
    async fn apply<'q>(
        &mut self,
        job: JobId,
        input: &JudgeWorkInput,
        pending: Vec<&'q Queued>,
        result: JobResult,
    ) -> Result<Vec<&'q Queued>, RankError> {
        let output = match result.outcome {
            JobOutcome::Succeeded { output } => output,
            JobOutcome::Failed { kind, .. } => {
                tracing::warn!(refresh = %self.run.refresh_id, %job, ?kind, "dashboard judge job failed");
                return if kind.retryable() {
                    Ok(pending)
                } else {
                    Err(RankError::JobFailed(kind))
                };
            }
            JobOutcome::UsageLimited { .. } => return Ok(pending),
            JobOutcome::Cancelled => return Err(RankError::JobCancelled),
        };
        let answer: JudgeWorkOutput = match serde_json::from_value(output) {
            Ok(answer) => answer,
            Err(error) => {
                tracing::warn!(refresh = %self.run.refresh_id, %job, %error,
                    "dashboard judge answer is not in the judge_work shape; its items are judged again");
                return Ok(pending);
            }
        };
        // A result can contain generated prose influenced by any sibling in the actual prompt.
        let public_sources = pending
            .iter()
            .map(|q| {
                let source = q.neutral.as_ref().filter(|n| n.confirmed_public)?;
                Some((q.item.key.clone(), source.public_source?))
            })
            .collect::<Option<std::collections::BTreeMap<_, _>>>();
        let public_inputs = public_sources.as_ref().map(|_| pending.clone());
        let private_sources = self
            .private_access
            .batch_sources(&pending, self.state.dashboard.now())
            .filter(|sources| !sources.keys().any(|key| self.personal(key)));
        let singleton_todo = match pending.as_slice() {
            [q] if matches!(q.item.key.target(), ItemTarget::Todo(_)) => q.todos.first().cloned(),
            _ => None,
        };
        let validated = answer.validate(input);
        if validated.unknown_answers > 0 {
            tracing::info!(%job, unknown = validated.unknown_answers,
                "dashboard judge answered items outside its batch; those answers are dropped");
        }
        let mut valid = Vec::new();
        let mut again = Vec::new();
        for ((key, outcome), queued) in validated.items.into_iter().zip(pending) {
            match outcome {
                Ok(answer) => valid.push((queued, answer)),
                Err(reason) => {
                    tracing::info!(%job, item = %key, %reason,
                        "dashboard judge answer of an item rejected; the item stays provisional");
                    again.push(queued);
                }
            }
        }
        if valid.is_empty() {
            return Ok(again);
        }
        let spec = self.state.db.jobs().get(job).await?.spec;
        // An idempotent submission can return an earlier job. Only publish under the model and prompt it ran.
        if let Some(neutral) = valid.first().and_then(|(q, _)| q.neutral.as_ref())
            && (spec.model != neutral.model
                || spec.prompt
                    != prompt::render_neutral(input, self.language, neutral.confirmed_public)?)
        {
            return Err(RankError::DifferentJob);
        }
        if singleton_todo.is_some() && spec.prompt != prompt::render(input, self.language)? {
            return Err(RankError::DifferentJob);
        }
        let model = spec.model.model;
        let now = self.state.dashboard.now();
        let (tenant, user) = self.scope();
        let mut sources = self
            .state
            .db
            .dashboard()
            .reserved_sources(tenant, user, job)
            .await?
            .ok_or(RankError::DifferentJob)?;
        if valid
            .iter()
            .any(|(q, _)| q.neutral.is_some() && !sources.pulls.contains_key(&q.item.key))
        {
            return Err(RankError::DifferentJob);
        }
        let mut shared_answers = Vec::new();
        let judgements = valid
            .into_iter()
            .map(|(queued, answer)| {
                let mut body = Body::of(answer, &queued.item, self.language);
                body.todo_source.clone_from(&singleton_todo);
                if let Some(pull) = sources.pulls.remove(&queued.item.key) {
                    body.pull_identity = Some(pull.identity);
                    body.pull_proof = pull.proof;
                }
                body.todo_sources = Some(sources.todos.clone());
                let body = serde_json::to_value(body)?;
                if (public_sources.is_some() || private_sources.is_some())
                    && let Some(n) = &queued.neutral
                {
                    shared_answers.push(SharedPrAssessment {
                        version: Default::default(),
                        item_key: queued.item.key.clone(),
                        family: n.family.clone(),
                        variant: n.variant.clone(),
                        body: if let Some(sources) = &private_sources {
                            shared::private_body(sources, &body)?
                        } else {
                            serde_json::json!({"public_sources": public_sources, "answer": body})
                        },
                        model: model.clone(),
                        judged_at: now,
                    });
                }
                Ok(StoredJudgement {
                    item_key: queued.item.key.clone(),
                    input_fingerprint: queued.fingerprint.clone(),
                    input_version: JUDGE_INPUT_VERSION,
                    prompt_version: JUDGE_PROMPT_VERSION,
                    body,
                    refresh_id: Some(self.run.refresh_id),
                    job_id: Some(job),
                    model: model.clone(),
                    judged_at: now,
                    last_seen_at: now,
                    rejudge_requested_at: None,
                })
            })
            .collect::<Result<Vec<_>, serde_json::Error>>()?;
        let mut counts = self.counts;
        counts.judged += count(judgements.len());
        // Counts and judgements in one transaction fenced by the attempt: a late answer is never stored.
        let writer = self.state.dashboard.readers().writer(&self.run.scope).await;
        // A click or reread can revoke an input while the producer waits. Publish only under the
        // same current proofs as an import. Its paid judgement still belongs to this user.
        if private_sources.is_some() || public_sources.is_some() {
            let (tenant, user) = self.scope();
            let (holder, current) = snapshot::load(self.state, tenant, user)
                .await?
                .ok_or(RankError::NoSnapshot)?;
            let candidates = runtime_candidates(self.state, user, &current, self.language).await?;
            let access = self
                .private_scan_access(&holder, &current, &candidates)
                .await?;
            if let Some(sources) = &private_sources {
                let proof = access.proof(sources, self.state.dashboard.now());
                for answer in &mut shared_answers {
                    answer.version.proof = proof;
                }
            } else if public_inputs
                .iter()
                .flatten()
                .any(|q| !access.still_public(q))
            {
                shared_answers.clear();
            }
        }
        let before = self.bulk_rejudges.len();
        self.bulk_rejudges
            .retain(|key, _| !judgements.iter().any(|j| &j.item_key == key));
        let progress = if self.bulk_rejudges.len() < before {
            let (tenant, user) = self.scope();
            let mut record = self
                .state
                .db
                .dashboard()
                .refresh(tenant, user, self.run.refresh_id)
                .await?;
            record.progress.bulk_rejudge_keys = self.bulk_rejudges.keys().cloned().collect();
            Some((record.progress, record.log))
        } else {
            None
        };
        self.write(
            RankingState::Running,
            counts,
            &judgements,
            &shared_answers,
            progress
                .as_ref()
                .map(|(progress, log)| (progress, log.as_slice())),
        )
        .await?;
        drop(writer);
        for row in &judgements {
            self.repairs.remove(&row.item_key);
        }
        self.counts = counts;
        self.live = RankingState::Running;
        self.publish().await;
        Ok(again)
    }

    /// Records the live state and counts; `Stale` once the refresh is no longer ranking in this attempt.
    async fn write_state(&self) -> Result<(), RankError> {
        self.write(self.live, self.counts, &[], &[], None).await
    }

    /// One fenced ranking write (see `Dashboard::write_ranking`); `Stale` once the refresh is no longer ranking in
    /// this attempt, and then nothing is written.
    async fn write(
        &self,
        state: RankingState,
        counts: JudgeCounts,
        judgements: &[StoredJudgement],
        shared: &[SharedPrAssessment],
        progress: Option<(&RefreshProgress, &[String])>,
    ) -> Result<(), RankError> {
        let (tenant, user) = self.scope();
        let write = RankingWrite {
            state,
            counts,
            judgements,
            shared,
            progress,
        };
        let update = self
            .state
            .db
            .dashboard()
            .write_ranking(
                tenant,
                user,
                self.run.refresh_id,
                self.run.attempt,
                &write,
                || self.state.dashboard.now(),
            )
            .await;
        match update {
            Ok(RankingUpdate::Applied) => Ok(()),
            Ok(RankingUpdate::Stale) | Err(DbError::Conflict) => Err(RankError::Stale),
            Err(error) => Err(error.into()),
        }
    }

    /// Writes the ranking step's total (when given) and detail (else the provisional note), and appends log lines.
    async fn note(
        &self,
        total: Option<u32>,
        detail: Option<&str>,
        lines: &[String],
    ) -> Result<(), RankError> {
        let (tenant, user) = self.scope();
        let dashboard = self.state.db.dashboard();
        let record = dashboard.refresh(tenant, user, self.run.refresh_id).await?;
        let mut progress = record.progress;
        progress.left_provisional_by = self.left_provisional_by;
        progress
            .left_provisional_keys
            .clone_from(&self.left_provisional_keys);
        progress.bulk_rejudge_keys = self.bulk_rejudges.keys().cloned().collect();
        if !progress.steps.iter().any(|s| s.key == ScanStepKey::Ranking) {
            progress.steps.push(ScanStep {
                key: ScanStepKey::Ranking,
                state: StepState::Running,
                done: None,
                total: None,
                detail: None,
            });
        }
        for step in progress
            .steps
            .iter_mut()
            .filter(|s| s.key == ScanStepKey::Ranking)
        {
            if total.is_some() {
                step.total = total;
            }
            step.detail = detail
                .map(str::to_owned)
                .or_else(|| self.provisional.clone());
        }
        let at = self.state.dashboard.now().to_zoned(self.zone.clone());
        let mut log = record.log;
        log.extend(
            lines
                .iter()
                .map(|line| format!("{} {line}", at.strftime("%H:%M:%S"))),
        );
        self.write(self.live, self.counts, &[], &[], Some((&progress, &log)))
            .await
    }

    async fn publish(&self) {
        refresh::publish(self.state, &self.run.scope, self.run.refresh_id).await;
    }

    /// Ends the ranking with `end`; a late end of a superseded attempt is dropped.
    async fn finish(&self, end: End) {
        if let Some(message) = &end.message
            && let Err(error) = self
                .note(None, Some(message), &[format!("ranking failed: {message}")])
                .await
        {
            tracing::debug!(%error, refresh = %self.run.refresh_id, "dashboard ranking failure text not recorded");
        }
        let (tenant, user) = self.scope();
        let ended = self
            .state
            .db
            .dashboard()
            .finish_ranking(
                tenant,
                user,
                self.run.refresh_id,
                self.run.attempt,
                end.outcome,
                self.counts,
                self.state.dashboard.now(),
            )
            .await;
        match ended {
            Ok(RankingUpdate::Applied) => {
                tracing::info!(user_id = %user, refresh = %self.run.refresh_id,
                outcome = ?end.outcome, judged = self.counts.judged, reused = self.counts.reused,
                left_provisional = self.counts.left_provisional, "dashboard ranking ended")
            }
            Ok(RankingUpdate::Stale) | Err(DbError::Conflict) => {
                tracing::debug!(refresh = %self.run.refresh_id,
                "dashboard ranking ended after it was superseded; its end is dropped")
            }
            Err(error) => tracing::warn!(%error, refresh = %self.run.refresh_id,
                "dashboard ranking end could not be stored; the refresh shows it ranking until Retry or restart"),
        }
        self.publish().await;
    }
}

/// Log text for the cap that leaves items provisional.
fn limit_note(cap: RankingLimit) -> String {
    match cap {
        RankingLimit::Daily => format!("today's ranking limit ({DAILY_CAP})"),
        RankingLimit::PerRefresh => format!("this refresh's ranking limit ({REFRESH_CAP})"),
    }
}

/// `n item(s)`.
fn items(n: usize) -> String {
    if n == 1 {
        "1 item".to_owned()
    } else {
        format!("{n} items")
    }
}

/// The stored judgements that apply to the snapshot's items now: only items the scorer asks about, current when
/// the fingerprint and both versions match, else inherited (provisional).
async fn runtime_candidates<'a>(
    state: &AppState,
    user: &str,
    snapshot: &'a Snapshot,
    language: LlmLanguage,
) -> Result<Vec<Candidate<'a>>, DbError> {
    let model = select_model_for_payer(
        &state.db,
        &contracts::ids::UserId(user.to_owned()),
        JobKind::JudgeWork,
        &ModelContext::default(),
    )
    .await?;
    let mut candidates = input::candidates(snapshot, language);
    shared::prepare(&mut candidates, &model, language)?;
    Ok(candidates)
}

fn candidate_fresh(record: &StoredJudgement, candidate: &Candidate<'_>) -> bool {
    fresh(record, &candidate.fingerprint)
        || candidate
            .neutral
            .as_ref()
            .is_some_and(|n| fresh(record, &n.fingerprint()))
}

async fn judgements(
    state: &AppState,
    scope: &Scope,
    snapshot: &Snapshot,
) -> Result<HashMap<ItemKey, ItemJudgement>, DbError> {
    let language = state.db.users().get(&scope.user_id).await?.language;
    let candidates = runtime_candidates(state, &scope.user_id, snapshot, language).await?;
    let asked: HashMap<&ItemKey, &Candidate<'_>> = candidates
        .iter()
        .filter(|c| c.asked())
        .map(|c| (&c.item.key, c))
        .collect();
    let keys: Vec<ItemKey> = asked.keys().map(|key| (*key).clone()).collect();
    let stored = state
        .db
        .dashboard()
        .judgements(&scope.tenant_id, &scope.user_id, &keys)
        .await?;
    let observed = shared::public_observations(snapshot, &candidates);
    let invalid =
        shared::invalid_imports(state, scope, &candidates, &stored, &observed, None).await?;
    let mut applying = HashMap::new();
    let family_keys: Vec<_> = asked
        .values()
        .filter_map(|c| {
            c.neutral
                .as_ref()
                .filter(|n| n.confirmed_public)
                .map(|n| n.lookup_key())
        })
        .collect();
    let hits = shared::lookup(&state.db, scope, &family_keys, &observed).await?;
    let mut stored: HashMap<_, _> = stored
        .into_iter()
        .filter(|r| {
            !invalid.affected.contains(&r.item_key)
                && invalid
                    .import_deadlines
                    .get(&r.item_key)
                    .is_none_or(|at| *at > state.dashboard.now())
                && asked.get(&r.item_key).is_some_and(|c| {
                    shared::usable_record_at(
                        c,
                        r,
                        invalid.verified_repository(&r.item_key, state.dashboard.now()),
                    )
                })
        })
        .map(|r| (r.item_key.clone(), r))
        .collect();
    for (&key, c) in &asked {
        if let Some(n) = &c.neutral
            && stored
                .get(key)
                .is_none_or(|r| !older(r) && n.compatible(r) && !candidate_fresh(r, c))
            && let Some(answers) = hits.get(key)
            && let Some(mut view) = shared::projection(n, answers, false, state.dashboard.now())?
        {
            view.rejudge_requested_at = stored.get(key).and_then(|r| r.rejudge_requested_at);
            stored.insert(key.clone(), view);
        }
    }
    for record in stored.into_values() {
        let (Some(candidate), Some(body)) = (asked.get(&record.item_key), body_of(&record)) else {
            continue;
        };
        let compatible = candidate
            .neutral
            .as_ref()
            .is_some_and(|n| !older(&record) && n.compatible(&record));
        if record.input_fingerprint.ends_with(":provisional") && !compatible {
            continue;
        }
        let neutral = record.input_fingerprint.contains(':') && candidate.neutral.is_some();
        let foreign = neutral && (body.language != Some(language) || body.why.is_empty());
        let missing_language = foreign && compatible;
        let freshness = if missing_language {
            Freshness::OtherLanguage
        } else if candidate_fresh(&record, candidate) {
            Freshness::Current
        } else {
            Freshness::Inherited
        };
        let mut judgement = body.judgement(record.judged_at, freshness);
        if neutral {
            judgement
                .parts
                .retain(|p| candidate.scored.asks.contains(&p.component));
            if foreign {
                if !missing_language {
                    judgement.parts.clear();
                }
                for part in &mut judgement.parts {
                    part.basis.clear();
                }
                judgement.eligibility = None;
                judgement.also.clear();
                judgement.alarm = false;
            }
        }
        applying.insert(
            record.item_key.clone(),
            ItemJudgement {
                judgement,
                missing_language,
                text: (!foreign).then(|| body.text(record.judged_at, freshness)),
                outdated_because: if older(&record) {
                    Some(OutdatedBecause::PromptChanged)
                } else if freshness == Freshness::Inherited
                    && (!neutral
                        || candidate
                            .neutral
                            .as_ref()
                            .is_some_and(|n| n.facts_changed(&record)))
                {
                    Some(OutdatedBecause::FactsChanged)
                } else {
                    None
                },
                rejudge_requested: record.rejudge_requested_at.is_some(),
            },
        );
    }
    Ok(applying)
}

/// Why the user's single-item re-judge request could not be accepted.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RejudgeError {
    #[error("the item's judgement is not outdated")]
    NotOutdated,
    #[error("refresh the dashboard to confirm access to this issue")]
    RefreshIssue,
    #[error("today's ranking limit has been reached")]
    DailyCap,
    #[error(transparent)]
    Db(#[from] DbError),
}

/// Persists one click under the user's writer guard, or returns false for an already scheduled item.
pub(super) async fn request_rejudge(
    state: &AppState,
    scope: &Scope,
    key: &ItemKey,
    localize: bool,
) -> Result<bool, RejudgeError> {
    let (tenant, user) = (&scope.tenant_id, &scope.user_id);
    let (holder, snapshot) = snapshot::load(state, tenant, user)
        .await?
        .ok_or(DbError::NotFound)?;
    let same_repo = |a: &contracts::common::RepoRef, b: &contracts::common::RepoRef| {
        a.owner.eq_ignore_ascii_case(&b.owner) && a.name.eq_ignore_ascii_case(&b.name)
    };
    let present = match key.target() {
        ItemTarget::PullRequest { repo, number } => snapshot
            .pull_requests
            .iter()
            .any(|pr| pr.facts.number == number && same_repo(&pr.facts.repo, &repo)),
        ItemTarget::Issue { repo, number } => snapshot
            .issues
            .iter()
            .any(|issue| issue.facts.number == number && same_repo(&issue.facts.repo, &repo)),
        ItemTarget::Todo(id) => snapshot.todos.iter().any(|todo| todo.facts.id == id),
    };
    if !present {
        return Err(DbError::NotFound.into());
    }
    let language = state.db.users().get(user).await?.language;
    let candidates = runtime_candidates(state, user, &snapshot, language).await?;
    let candidate = candidates
        .iter()
        .find(|c| c.asked() && c.item.key == *key)
        .ok_or(RejudgeError::NotOutdated)?;
    let dashboard = state.db.dashboard();
    let keys = std::slice::from_ref(key);
    let previous = dashboard
        .judgements(tenant, user, keys)
        .await?
        .into_iter()
        .next();
    let observed = shared::public_observations(&snapshot, &candidates);
    let admission = shared::invalid_imports(
        state,
        scope,
        &candidates,
        previous.as_slice(),
        &observed,
        None,
    )
    .await?;
    let mut record = previous.clone().filter(|r| {
        shared::usable_record_at(
            candidate,
            r,
            admission.verified_repository(key, state.dashboard.now()),
        )
    });
    let invalid = admission.affected.contains(key);
    if localize
        && invalid
        && candidate
            .neutral
            .as_ref()
            .is_some_and(|n| n.confirmed_public)
    {
        // A public translation needs a currently usable source, including for a warm reader copy.
        record = None;
    }
    if localize && let Some(r) = &record {
        if !invalid && candidate_fresh(r, candidate) && body_of(r).is_some() {
            return Ok(false);
        }
        // The item changed since this button was rendered. An outdated rejudge is a separate action.
        if !candidate
            .neutral
            .as_ref()
            .is_some_and(|n| !older(r) && n.compatible(r))
        {
            return Err(RejudgeError::NotOutdated);
        }
    }
    let mut authorization = None;
    // A private localization is an explicit current-access check, independent of the age of the saved view.
    if let Some(n) = &candidate.neutral {
        let compatible = record.as_ref().is_none_or(|r| {
            !older(r) && n.compatible(r) && (invalid || !candidate_fresh(r, candidate))
        });
        let lookup =
            compatible && (n.confirmed_public || (localize && record.is_some() && n.is_private()));
        let mut hits = if lookup {
            shared::lookup(&state.db, scope, &[n.lookup_key()], &observed).await?
        } else {
            HashMap::new()
        };
        if matches!(candidate.source, input::Source::Pr(pr) if !(pr.bound_public() && n.confirmed_public))
        {
            let generation = snapshot.private_generation.unwrap_or(0);
            let pending = record.as_ref().and_then(StoredJudgement::private_request);
            let floor = pending
                .as_ref()
                .map_or(generation, |p| generation.min(p.generation));
            let denied = dashboard.denial_versions(tenant, user, floor).await?;
            let mut check = shared::PrivateAccess::for_recheck(
                &candidates,
                state.dashboard.now(),
                generation,
                denied,
                pending.as_ref().map(|p| (key, p)),
            )
            .open(
                &mut hits,
                state,
                scope,
                &snapshot,
                language,
                &[(key.clone(), n.variant.clone())].into(),
            )
            .await?;
            let mut proof = check
                .grants
                .remove(key)
                .filter(|p| p.expires_at > state.dashboard.now())
                .ok_or(DbError::NotFound)?;
            proof.local = pending.is_some_and(|p| p.local)
                || invalid
                || check.affected.contains(key)
                || !localize
                || !n.is_private();
            if record.is_none() {
                record = previous
                    .filter(|r| shared::usable_record_at(candidate, r, Some(proof.repository_id)));
            }
            if n.repository_id.is_none()
                && let Some(row) = &record
                && n.can_renew(row, &proof)
                && dashboard
                    .renew_payer_binding(tenant, user, row, &proof)
                    .await?
                && localize
                && candidate_fresh(row, candidate)
                && body_of(row).is_some()
            {
                return Ok(false);
            }
            authorization = Some(proof);
        }
        if let Some(answers) = hits.get(key)
            && let Some((id, view)) =
                shared::versioned_projection(n, answers, false, state.dashboard.now())?
            && (candidate_fresh(&view, candidate) || record.is_none())
        {
            let exact = candidate_fresh(&view, candidate);
            let accepted = dashboard
                .import_assessments(tenant, user, None, &[(id, view.clone())], || {
                    state.dashboard.now()
                })
                .await?;
            if !accepted.is_empty() {
                if exact {
                    return Ok(false);
                }
                record = Some(view);
            }
        }
    }
    let record = record
        .filter(|r| (invalid || !candidate_fresh(r, candidate)) && body_of(r).is_some())
        .ok_or(RejudgeError::NotOutdated)?;
    if let input::Source::Issue(issue) = candidate.source {
        let proof = issue
            .access
            .filter(|p| {
                p.repository_id > 0 && shared::expires_at(p.observed_at) > state.dashboard.now()
            })
            .ok_or(RejudgeError::RefreshIssue)?;
        let denied = dashboard
            .denied_since(tenant, user, proof.generation)
            .await?;
        use db::repo::dashboard::PrivateSource;
        if denied.contains(key.as_str())
            || denied.contains(&PrivateSource::SignIn.marker())
            || denied.contains(&PrivateSource::Repository(proof.repository_id).marker())
        {
            return Err(RejudgeError::RefreshIssue);
        }
    }
    if holder.state == RefreshState::Ranking {
        let targets =
            state
                .dashboard
                .readers()
                .rejudge_targets(scope, holder.id, holder.ranking_attempt);
        if holder.progress.bulk_rejudge_keys.contains(key)
            || (record.rejudge_requested_at.is_some()
                && targets.is_none_or(|targets| targets.contains(key)))
        {
            if let (Some(requested), Some(proof)) = (record.rejudge_requested_at, authorization) {
                dashboard
                    .request_rejudgements(tenant, user, keys, requested, Some(proof))
                    .await?;
            }
            return Ok(false);
        }
    }
    let zone = ranking_zone(state, tenant, user).await?;
    let now = state.dashboard.now();
    if dashboard
        .sent_today(tenant, user, day_start(now, &zone))
        .await?
        >= DAILY_CAP
    {
        return Err(RejudgeError::DailyCap);
    }
    dashboard
        .request_rejudgements(tenant, user, keys, Some(now), authorization)
        .await?;
    Ok(true)
}

/// The judgement was made with other versions of the prompt or the judged inputs.
fn older(record: &StoredJudgement) -> bool {
    record.prompt_version != JUDGE_PROMPT_VERSION || record.input_version != JUDGE_INPUT_VERSION
}

/// Same judged inputs and versions: the stored judgement is reused as is.
fn fresh(record: &StoredJudgement, fingerprint: &str) -> bool {
    record.input_fingerprint == fingerprint && !older(record)
}

fn body_of(record: &StoredJudgement) -> Option<Body> {
    serde_json::from_value(record.body.clone())
        .inspect_err(|error| {
            tracing::warn!(%error, item = %record.item_key,
                "stored dashboard judgement is unreadable; the item is judged again");
        })
        .ok()
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// The user's configured ranking time zone, or UTC.
pub(crate) async fn ranking_zone(
    state: &AppState,
    tenant: &str,
    user: &str,
) -> Result<TimeZone, DbError> {
    let settings = super::settings::effective(&state.db, tenant, user).await?;
    Ok(settings
        .time_zone
        .as_deref()
        .and_then(super::zone::parse)
        .unwrap_or(TimeZone::UTC))
}

/// Start of the local day of `now` (the daily cap counts from it).
pub(crate) fn day_start(now: Timestamp, zone: &TimeZone) -> Timestamp {
    now.to_zoned(zone.clone())
        .start_of_day()
        .map(|day| Timestamp::from(day.timestamp()))
        .unwrap_or(now - SignedDuration::from_hours(24))
}

/// Counts the never-judged items still in the current snapshot that hit a ranking cap.
pub(crate) async fn capped_count(
    state: &AppState,
    tenant: &str,
    user: &str,
) -> Result<u32, DbError> {
    let Some((holder, snapshot)) = snapshot::load(state, tenant, user).await? else {
        return Ok(0);
    };
    if holder.state == RefreshState::Ranking || holder.progress.left_provisional_keys.is_empty() {
        return Ok(0);
    }
    let capped: HashSet<_> = holder.progress.left_provisional_keys.iter().collect();
    let language = state.db.users().get(user).await?.language;
    let candidates = runtime_candidates(state, user, &snapshot, language).await?;
    let capped_candidates: HashMap<_, _> = candidates
        .iter()
        .filter(|candidate| candidate.asked() && capped.contains(&candidate.item.key))
        .map(|c| (c.item.key.clone(), c))
        .collect();
    let keys: Vec<_> = capped_candidates.keys().cloned().collect();
    let mut judged = state.db.dashboard().judgements(tenant, user, &keys).await?;
    let invalid = shared::invalid_imports(
        state,
        &Scope {
            tenant_id: tenant.into(),
            user_id: user.into(),
        },
        &candidates,
        &judged,
        &shared::public_observations(&snapshot, &candidates),
        None,
    )
    .await?;
    judged.retain(|row| {
        capped_candidates.get(&row.item_key).is_some_and(|c| {
            shared::usable_record_at(
                c,
                row,
                invalid.verified_repository(&row.item_key, state.dashboard.now()),
            )
        })
    });
    Ok(count(
        keys.len().saturating_sub(
            judged
                .iter()
                .filter(|r| !invalid.affected.contains(&r.item_key) && body_of(r).is_some())
                .count(),
        ),
    ))
}

/// Deletes judgements not seen for [`JUDGEMENT_RETENTION_DAYS`]; a failure only delays it to the next ranking.
async fn retention(db: &Db, now: Timestamp) {
    match db
        .dashboard()
        .delete_unseen_judgements(now - SignedDuration::from_hours(24 * JUDGEMENT_RETENTION_DAYS))
        .await
    {
        Ok(0) => {}
        Ok(deleted) => tracing::info!(deleted, "dashboard judgements of long unseen items deleted"),
        Err(error) => tracing::warn!(%error,
            "old dashboard judgements could not be deleted; the next ranking tries again"),
    }
}

/// Requests cancellation of the refresh's unfinished judge jobs (of `attempt` only, when given), so an ended
/// ranking leaves no job behind. Failures are logged; such a job is never claimed (its refresh no longer ranks).
pub async fn cancel_jobs(state: &AppState, refresh: RefreshId, attempt: Option<u32>) {
    let live = state
        .db
        .jobs()
        .list_for_refresh(
            refresh,
            &[
                JobState::Queued,
                JobState::Claimed,
                JobState::Running,
                JobState::Paused,
            ],
        )
        .await;
    let live = match live {
        Ok(live) => live,
        Err(error) => {
            tracing::warn!(%error, %refresh,
                "judge jobs of an ended dashboard ranking could not be listed; they are never claimed");
            Vec::new()
        }
    };
    for job in live
        .into_iter()
        .filter(|job| attempt.is_none_or(|a| job.round == a))
    {
        match state.executor.cancel(&JobHandle { job_id: job.id }).await {
            Ok(()) => tracing::info!(%refresh, job = %job.id,
                "judge job of an ended dashboard ranking cancelled"),
            Err(error) => tracing::warn!(%error, %refresh, job = %job.id,
                "judge job of an ended dashboard ranking could not be cancelled"),
        }
    }
    match state
        .db
        .dashboard()
        .release_unsubmitted_sends(refresh, attempt, state.dashboard.now())
        .await
    {
        Ok(0) => {}
        Ok(released) => {
            tracing::info!(%refresh, released, "unsubmitted dashboard sends refunded after ranking ended")
        }
        Err(error) => {
            tracing::warn!(%error, %refresh, "unsubmitted dashboard sends could not be refunded after ranking ended")
        }
    }
}

/// Stops a task when dropped (the ranking's job-update reader ends with the ranking).
struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Cancels the attempt's judge jobs when the ranking task is dropped before its end (R3 cancel, supersede).
struct CancelOnDrop {
    state: AppState,
    refresh: RefreshId,
    attempt: u32,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(refresh = %self.refresh,
                "judge jobs of a stopped dashboard ranking not cancelled: no runtime; they are never claimed");
            return;
        };
        let (state, refresh, attempt) = (self.state.clone(), self.refresh, self.attempt);
        runtime.spawn(async move { cancel_jobs(&state, refresh, Some(attempt)).await });
    }
}

/// The wire status of a stored refresh with what only the jobs know: when a paused ranking continues.
pub async fn status(state: &AppState, record: &RefreshRecord) -> RefreshStatus {
    let mut status = refresh::status_of(record);
    if let Some(ranking) = status
        .ranking
        .as_mut()
        .filter(|ranking| ranking.state == RankingState::Paused)
    {
        ranking.resumes_at = match state.db.llm_credentials().get(&record.user_id).await {
            Ok(credential) => credential
                .paused_until
                .filter(|until| *until > Timestamp::now()),
            Err(error) => {
                tracing::debug!(%error, "LLM credential pause not read for the ranking status");
                None
            }
        };
    }
    status
}

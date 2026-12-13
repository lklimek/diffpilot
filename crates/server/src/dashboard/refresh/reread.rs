//! Targeted re-read (ADR-022 §5): after a plug-in's change signal, the changed pull requests of a user's current
//! snapshot are read again from GitHub with the scan's details query alone (no search, no enumeration, no context
//! reads, no ranking job) and written back while that snapshot is still current.

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use contracts::api::dashboard::{ItemKey, RefreshFailureCode, RefreshState};
use contracts::time::Timestamp;
use db::error::DbError;

use super::facts::{self, PrContext};
use super::{Scope, history};
use crate::dashboard::plugin::PrKey;
use crate::dashboard::score::ScoreRules;
use crate::dashboard::snapshot::{self, Snapshot, StoredPr};
use crate::dashboard::snooze;
use crate::github::work::{
    ItemRef, PR_BATCH, PrCandidate, PullDetail, PullRead, TokenSource, UserTokens, WorkClient,
    WorkError,
};
use crate::state::AppState;

/// Pull requests re-read per user and change signal: four detail batches, as one details step of the scan.
pub(crate) const REREAD_LIMIT: usize = PR_BATCH * 4;

/// A re-read could not run.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RereadError {
    /// GitHub or the user's token failed.
    #[error("GitHub could not be read")]
    Github(#[from] WorkError),
    /// The database failed.
    #[error("the dashboard snapshot could not be read or written")]
    Db(#[from] DbError),
    /// Some requested pull requests were not read.
    #[error("the GitHub details read was incomplete ({missing} pull requests missing)")]
    Incomplete { missing: usize },
}

/// Bind names only to verified snapshot identities. Signed lifecycle requests may use a renamed spelling.
pub(super) fn reader_access(
    state: &AppState,
    scope: &Scope,
    stored: Option<&Snapshot>,
    signed: impl Iterator<Item = (ItemRef, i64)>,
) -> crate::github::work::ReaderAccess {
    let tracked = stored
        .into_iter()
        .flat_map(|snap| snap.pull_requests.iter())
        .map(|pr| (pr.item_ref(), pr.binding(), pr.binding_class()));
    state.dashboard.readers().sources.track(
        crate::github::work::ReaderAccess::new(
            state.db.clone(),
            &scope.tenant_id,
            &scope.user_id,
            tracked,
            signed,
        )
        .track_repositories(
            stored
                .into_iter()
                .flat_map(|snap| snap.issues.iter())
                .filter_map(|issue| {
                    Some((issue.facts.repo.clone(), issue.membership_repository_id?))
                }),
        ),
    )
}

/// Reconstructs just the currently visible sources of a committed private assessment using the
/// requesting user's Q2 response. Missing, closed or partial source reads cannot authorize that source.
pub(crate) async fn assessment_sources(
    state: &AppState,
    scope: &Scope,
    snapshot: &Snapshot,
    keys: &std::collections::BTreeSet<contracts::api::dashboard::ItemKey>,
) -> Result<Snapshot, WorkError> {
    // ItemKey is case-normalized. Carry the reader's original repository spelling through Q2 and
    // apply(), which both key transport results by the exact ItemRef that was requested.
    let mut remaining = keys.clone();
    let pulls: Vec<_> = snapshot
        .pull_requests
        .iter()
        .filter_map(|pr| {
            let item = ItemRef {
                repo: pr.facts.repo.clone(),
                number: pr.facts.number,
            };
            item.pr_key()
                .is_some_and(|key| remaining.remove(&key))
                .then_some(item)
        })
        .collect();
    let client = WorkClient::new(
        state.config.github.api_url.clone(),
        UserTokens {
            state: state.clone(),
            user_id: scope.user_id.clone(),
        },
    )?
    .with_access(reader_access(
        state,
        scope,
        Some(snapshot),
        std::iter::empty(),
    ))
    .with_deadline(tokio::time::Instant::now() + crate::github::work::HTTP_TIMEOUT);
    let mut found = BTreeMap::new();
    let previous = PriorSources::new(snapshot);
    for chunk in pulls.chunks(PR_BATCH) {
        let read = read_changes(
            state,
            scope,
            &previous,
            &BTreeMap::new(),
            &client,
            chunk,
            false,
        )
        .await?;
        found.extend(
            read.fetched
                .found
                .into_iter()
                .filter(|(_, p)| !p.incomplete),
        );
        if let Some(error) = read.error {
            if error.sign_in_required() || matches!(error, WorkError::Observation(_)) {
                return Err(error);
            }
            break;
        }
    }
    let mut current = snapshot.clone();
    current.issues.clear();
    current.todos.clear();
    current.pull_requests.retain(|pr| {
        found.contains_key(&ItemRef {
            repo: pr.facts.repo.clone(),
            number: pr.facts.number,
        })
    });
    let rules = ScoreRules::new(&current.own_login, &current.settings);
    apply(
        &client,
        &rules,
        &mut current,
        &found,
        &PullRenames::new(),
        state.dashboard.now(),
    );
    current.pull_requests.retain(|pr| !pr.auto_judge_blocked);
    Ok(current)
}

/// What a re-read did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reread {
    /// Nothing to do or not now (no snapshot, none of its pull requests changed, a scan runs, the rate limit).
    Skipped(&'static str),
    /// The snapshot was written back with `updated` pull requests read again and `closed` ones dropped.
    Written {
        /// Re-read and still open.
        updated: usize,
        /// Closed or merged meanwhile.
        closed: usize,
    },
}

/// Re-reads the user's pull requests in `changed`; failures are logged at debug level (the next full refresh reads
/// everything again).
pub(crate) async fn changed_prs(state: &AppState, scope: &Scope, changed: &HashSet<PrKey>) {
    match reread(state, scope, changed).await {
        Ok(Reread::Written { updated, closed }) => {
            tracing::info!(user_id = %scope.user_id, updated, closed,
                "dashboard pull requests re-read after a plug-in change signal");
        }
        Ok(Reread::Skipped(why)) => {
            tracing::trace!(user_id = %scope.user_id, why, "dashboard re-read skipped");
        }
        Err(error) => {
            tracing::debug!(user_id = %scope.user_id, %error, error_chain = ?error,
                "dashboard re-read after a plug-in change signal failed; the next refresh reads them");
        }
    }
}

/// Re-reads at most [`REREAD_LIMIT`] of the user's pull requests in `changed`.
pub(crate) async fn reread(
    state: &AppState,
    scope: &Scope,
    changed: &HashSet<PrKey>,
) -> Result<Reread, RereadError> {
    let readers = state.dashboard.readers();
    let _writer = readers.writer(scope).await;
    if readers
        .limited_until(scope, state.dashboard.now())
        .is_some()
    {
        return Ok(Reread::Skipped("GitHub rate limit"));
    }
    let result = read_locked(state, scope, changed).await;
    if let Err(RereadError::Github(error)) = &result {
        readers.remember_limit(scope, error, state.dashboard.now());
    }
    result
}

async fn read_locked(
    state: &AppState,
    scope: &Scope,
    changed: &HashSet<PrKey>,
) -> Result<Reread, RereadError> {
    let dashboard = state.db.dashboard();
    let now = state.dashboard.now();
    let (record, mut stored) = match read_current(state, scope).await? {
        Ok(snapshot) => snapshot,
        Err(reason) => return Ok(Reread::Skipped(reason.description())),
    };
    let pulls: Vec<_> = stored
        .pull_requests
        .iter()
        .filter(|pr| changed.contains(&PrKey::new(&pr.facts.repo, pr.facts.number)))
        .take(REREAD_LIMIT)
        .map(StoredPr::item_ref)
        .collect();
    if pulls.is_empty() {
        return Ok(Reread::Skipped("none of the user's pull requests changed"));
    }
    let tokens = UserTokens {
        state: state.clone(),
        user_id: scope.user_id.clone(),
    };
    let client = WorkClient::new(state.config.github.api_url.clone(), tokens)?.with_access(
        reader_access(state, scope, Some(&stored), std::iter::empty()),
    );
    let read = read_changes(
        state,
        scope,
        &PriorSources::new(&stored),
        &BTreeMap::new(),
        &client,
        &pulls,
        true,
    )
    .await?;
    let fetched = read.into_result()?;
    if fetched.found.len() != pulls.len() || !fetched.notes.is_empty() {
        return Err(RereadError::Incomplete {
            missing: pulls.len() - fetched.found.len(),
        });
    }
    let rules = ScoreRules::new(&stored.own_login, &stored.settings);
    let (updated, closed, _) = apply(
        &client,
        &rules,
        &mut stored,
        &fetched.found,
        &PullRenames::new(),
        now,
    );
    stored.prs_reread_at = Some(now);
    match dashboard
        .replace_current_snapshot(&scope.tenant_id, &scope.user_id, record.id, &stored)
        .await
    {
        Ok(()) => {
            snooze::end_ended(state, scope, &stored).await;
            Ok(Reread::Written { updated, closed })
        }
        Err(DbError::Conflict) => Ok(Reread::Skipped("a newer snapshot")),
        Err(error) => Err(error.into()),
    }
}

/// Index the prior assessed facts, including targets whose first authenticated binding may arrive during the scan.
pub(super) struct PriorSources<'a> {
    pulls: BTreeMap<ItemKey, Vec<&'a StoredPr>>,
    rules: ScoreRules,
    scanned_at: Timestamp,
}

impl<'a> PriorSources<'a> {
    pub(super) fn new(snapshot: &'a Snapshot) -> Self {
        let mut pulls: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for pr in &snapshot.pull_requests {
            if let Some(key) = pr.item_ref().pr_key() {
                pulls.entry(key).or_default().push(pr);
            }
        }
        Self {
            pulls,
            scanned_at: snapshot.scanned_at,
            rules: ScoreRules::new(&snapshot.own_login, &snapshot.settings),
        }
    }

    /// Repository transitions are fenced at receipt. Compare assessed facts only for the same target.
    fn invalidated(
        &self,
        item: &ItemRef,
        signed: Option<i64>,
        detail: &PullDetail,
    ) -> Option<BTreeSet<String>> {
        let base = detail.base_repository.as_ref()?;
        let id = base.github_id().filter(|id| *id > 0)?;
        let current = ItemRef::parse(&base.name_with_owner, item.number)?;
        let matches_lookup = match signed {
            Some(expected) => expected == id,
            None => super::scan::same_repo(&current.repo, &item.repo),
        };
        if !matches_lookup {
            return None;
        }
        let key = current.pr_key()?;
        let mut previous = self
            .pulls
            .get(&key)?
            .iter()
            .filter(|pr| pr.binding().is_none_or(|old| old == id));
        let changed = match detail.state.as_str() {
            "MERGED" | "CLOSED" => previous.next().is_some(),
            "OPEN" if base.visibility_for(&current.repo).is_some() => previous.any(|pr| {
                let fresh = refreshed_pr(pr, &current, detail, &self.rules);
                !crate::dashboard::judge::same_assessed_input(
                    pr,
                    &fresh,
                    &key,
                    &self.rules,
                    self.scanned_at,
                )
            }),
            _ => false,
        };
        changed.then(|| {
            [
                key.as_str().to_owned(),
                db::repo::dashboard::PrivateSource::Pull(id, item.number).marker(),
            ]
            .into()
        })
    }
}

/// Register completed sources before a sibling fetch can delay or cancel a read.
pub(super) async fn read_changes<T: TokenSource>(
    state: &AppState,
    scope: &Scope,
    prior: &PriorSources<'_>,
    event_ids: &BTreeMap<PrKey, i64>,
    client: &WorkClient<T>,
    pulls: &[ItemRef],
    stacks: bool,
) -> Result<PullRead, WorkError> {
    let writes = std::sync::Mutex::new(Vec::new());
    let read = client
        .read_details(pulls, stacks, |item, detail| {
            let signed = event_ids.get(&PrKey::new(&item.repo, item.number)).copied();
            if let Some(sources) = prior.invalidated(item, signed, detail) {
                let write =
                    state
                        .db
                        .queue_source_denials(&scope.tenant_id, &scope.user_id, sources);
                writes
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(write);
            }
        })
        .await;
    for write in writes
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        write.await.map_err(|_| WorkError::Interrupted)??;
    }
    Ok(read)
}

pub(super) enum SnapshotUnavailable {
    Scanning,
    Skipped(&'static str),
}

impl SnapshotUnavailable {
    pub(super) fn description(&self) -> &'static str {
        match self {
            Self::Scanning => "a scan runs",
            Self::Skipped(reason) => reason,
        }
    }
}

/// Reads the current snapshot only when a scan or GitHub backoff does not take precedence.
pub(super) async fn read_current(
    state: &AppState,
    scope: &Scope,
) -> Result<
    Result<(db::repo::dashboard::RefreshRecord, snapshot::Snapshot), SnapshotUnavailable>,
    DbError,
> {
    let dashboard = state.db.dashboard();
    let now = state.dashboard.now();
    if let Some(latest) = dashboard
        .latest_refresh(&scope.tenant_id, &scope.user_id)
        .await?
    {
        if latest.state == RefreshState::Scanning {
            return Ok(Err(SnapshotUnavailable::Scanning));
        }
        let limited = latest.failure.as_ref().is_some_and(|failure| {
            failure.code == RefreshFailureCode::GithubRateLimited
                && failure.retry_at.is_some_and(|at| at > now)
        });
        if limited {
            return Ok(Err(SnapshotUnavailable::Skipped("GitHub rate limit")));
        }
    }
    let Some((record, document)) = dashboard
        .latest_snapshot::<Value>(&scope.tenant_id, &scope.user_id)
        .await?
    else {
        return Ok(Err(SnapshotUnavailable::Skipped("no snapshot")));
    };
    let Some(mut stored) = snapshot::readable(document) else {
        return Ok(Err(SnapshotUnavailable::Skipped("unreadable snapshot")));
    };
    snapshot::restore_bindings(state, &scope.tenant_id, &scope.user_id, &mut stored).await?;
    Ok(Ok((record, stored)))
}

pub(super) struct PullRename {
    pub(super) current: ItemRef,
    pub(super) previous: Vec<ItemRef>,
}

pub(super) type PullRenames = BTreeMap<ItemRef, PullRename>;

/// Replaces the pull requests read again with their new facts, keeping what only the scan's other reads know
/// (relations, stack relations, ownership verdict, milestone catalogue). From those same reads, drop closed
/// entries from the ranking and reconcile the chart's lifecycle events, including unranked pull requests.
/// Returns (updated ranked items, closed ranked items, history changed).
pub(super) fn apply<T: TokenSource>(
    client: &WorkClient<T>,
    rules: &ScoreRules,
    stored: &mut Snapshot,
    found: &BTreeMap<ItemRef, PullDetail>,
    renames: &PullRenames,
    now: Timestamp,
) -> (usize, usize, bool) {
    let history_changed = history::apply(rules, stored, found, renames, now);
    let aliases: BTreeMap<_, _> = renames
        .iter()
        .flat_map(|(read, rename)| {
            rename
                .previous
                .iter()
                .map(move |item| (PrKey::new(&item.repo, item.number), read))
        })
        .collect();
    let mut renamed = HashSet::new();
    let mut updated = 0;
    let mut closed = 0;
    stored.pull_requests.retain_mut(|pr| {
        let item = ItemRef {
            repo: pr.facts.repo.clone(),
            number: pr.facts.number,
        };
        let key = PrKey::new(&item.repo, item.number);
        let read = aliases.get(&key).copied().unwrap_or(&item);
        let Some(detail) = found.get(read) else {
            return true;
        };
        if detail.state != "OPEN" {
            closed += 1;
            return false;
        }
        let item = renames.get(read).map_or(read, |rename| &rename.current);
        let repository = detail.base_repository.as_ref().and_then(|r| r.github_id());
        if pr
            .node_id
            .as_ref()
            .zip(detail.id.as_ref())
            .is_some_and(|(old, new)| old != new)
            || pr
                .binding()
                .zip(repository)
                .is_some_and(|(old, new)| old != new)
        {
            closed += 1;
            return false;
        }
        // An incomplete read or pre-upgrade row cannot renew discovery membership.
        if pr.node_id.as_deref().is_none_or(str::is_empty)
            || detail.id.is_none()
            || repository.is_none()
        {
            if !pr.auto_judge_blocked
                || pr.repository_id.is_some()
                || pr.internal_repository_id.is_some()
                || pr.partial_repository_id.is_some()
            {
                pr.denial_repository_class = pr.binding_class().map(str::to_owned);
                pr.denial_repository_id = pr.binding();
                let classified = pr
                    .repository_id
                    .filter(|_| pr.confirmed_public != pr.private);
                if let Some(id) = classified.or(pr.internal_repository_id) {
                    pr.withheld_catalogue_repository_id = Some(id);
                    pr.withheld_catalogue_internal = classified.is_none();
                }
                pr.repository_id = None;
                pr.internal_repository_id = None;
                pr.partial_repository_id = None;
                pr.confirmed_public = false;
                pr.private_observed_at = None;
                pr.private_watermark = None;
                pr.auto_judge_blocked = true;
                updated += 1;
            }
            return true;
        }
        if renames.contains_key(read) && !renamed.insert(PrKey::new(&item.repo, item.number)) {
            return false;
        }
        let mut new = refreshed_pr(pr, item, detail, rules);
        if new.repository_id.is_none() && new.internal_repository_id.is_none() {
            let binding = read
                .pr_key()
                .and_then(|key| client.scan_evidence(read, &key).0);
            let (id, class) = binding.map_or_else(
                || (pr.binding(), pr.binding_class()),
                |b| (Some(b.repository_id), b.visibility),
            );
            new.denial_repository_id = id;
            new.denial_repository_class = class.map(str::to_owned);
        }
        *pr = new;
        updated += 1;
        true
    });
    (updated, closed, history_changed)
}

fn refreshed_pr(
    pr: &StoredPr,
    item: &ItemRef,
    detail: &PullDetail,
    rules: &ScoreRules,
) -> StoredPr {
    let candidate = PrCandidate {
        node_id: None,
        title: String::new(),
        url: String::new(),
        updated_at: None,
        relations: BTreeMap::new(),
    };
    let old = &pr.facts;
    let same_catalogue = detail.base_repository.as_ref().is_some_and(|r| {
        let previous = match r.visibility_for(&item.repo) {
            Some("INTERNAL") if pr.auto_judge_blocked && pr.withheld_catalogue_internal => {
                pr.withheld_catalogue_repository_id
            }
            Some("PUBLIC" | "PRIVATE")
                if pr.auto_judge_blocked
                    && !pr.withheld_catalogue_internal
                    && pr.private == r.is_private =>
            {
                pr.withheld_catalogue_repository_id
            }
            Some("PUBLIC") if pr.confirmed_public && !pr.private => pr.repository_id,
            Some("PRIVATE") if pr.private && !pr.confirmed_public => pr.repository_id,
            Some("INTERNAL") => pr.internal_repository_id,
            _ => None,
        };
        previous.is_some_and(|id| id > 0 && Some(id) == r.github_id())
            && super::scan::same_repo(&old.repo, &item.repo)
    });
    let mut new = facts::pr(
        rules,
        item,
        detail,
        PrContext {
            candidate: &candidate,
            blockers: None,
            owned: old.owned_change,
            milestones: if same_catalogue {
                old.milestone_context.clone()
            } else {
                Default::default()
            },
        },
    );
    new.auto_judge_blocked = pr.auto_judge_blocked
        && (detail.incomplete
            || (new.repository_id.is_none() && new.internal_repository_id.is_none()));
    new.facts.relations.clone_from(&old.relations);
    new.facts.dependents.clone_from(&old.dependents);
    new.facts.stacked_on.clone_from(&old.stacked_on);
    new
}

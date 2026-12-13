//! Targeted re-read (ADR-022 §5): after a plug-in's change signal, the changed pull requests of a user's current
//! snapshot are read again from GitHub with the scan's details query alone (no search, no enumeration, no context
//! reads, no ranking job) and written back while that snapshot is still current.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use contracts::api::dashboard::{ItemKey, RefreshFailureCode, RefreshState};
use contracts::time::Timestamp;
use db::error::DbError;
use serde_json::Value;

use super::facts::{self, PrContext};
use super::{Scope, history};
use crate::dashboard::plugin::PrKey;
use crate::dashboard::score::ScoreRules;
use crate::dashboard::snapshot::{self, Snapshot, StoredPr};
use crate::dashboard::snooze;
use crate::github::work::{
    ItemRef, PR_BATCH, PrCandidate, PullDetail, PullRead, UserTokens, WorkClient, WorkError,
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

/// Current authenticated PR facts and source changes established by the same Q2 read.
pub(crate) struct AssessmentRead {
    /// Only complete observations can authorize private reuse.
    pub current: Snapshot,
    /// Source keys explicitly absent or invalidated by complete observations.
    pub denied: BTreeSet<ItemKey>,
}

/// Reconstructs just the currently visible sources of a committed private assessment using the
/// requesting user's Q2 response. Missing, closed or partial source reads cannot authorize that source.
pub(crate) async fn assessment_sources(
    state: &AppState,
    scope: &Scope,
    snapshot: &Snapshot,
    keys: &std::collections::BTreeSet<contracts::api::dashboard::ItemKey>,
) -> Result<AssessmentRead, WorkError> {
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
    )?;
    let mut found = BTreeMap::new();
    let mut denied = BTreeSet::new();
    let deadline = tokio::time::Instant::now() + crate::github::work::HTTP_TIMEOUT;
    for chunk in pulls.chunks(PR_BATCH) {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        let read = client.pull_details(chunk, Some(deadline)).await;
        denied.extend(denied_sources(snapshot, &read, &BTreeMap::new()));
        found.extend(
            read.fetched
                .found
                .into_iter()
                .filter(|(_, detail)| !detail.incomplete),
        );
        if read.error.is_some() {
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
        &rules,
        &mut current,
        &found,
        &PullRenames::new(),
        state.dashboard.now(),
    );
    Ok(AssessmentRead { current, denied })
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
    let item = |pr: &StoredPr| ItemRef {
        repo: pr.facts.repo.clone(),
        number: pr.facts.number,
    };
    let pulls: Vec<_> = stored
        .pull_requests
        .iter()
        .filter(|pr| changed.contains(&PrKey::new(&pr.facts.repo, pr.facts.number)))
        .take(REREAD_LIMIT)
        .map(item)
        .collect();
    if pulls.is_empty() {
        return Ok(Reread::Skipped("none of the user's pull requests changed"));
    }
    let tokens = UserTokens {
        state: state.clone(),
        user_id: scope.user_id.clone(),
    };
    let client = WorkClient::new(state.config.github.api_url.clone(), tokens)?;
    let read = client.reread_pulls(&pulls).await;
    reconcile_sources(state, scope, &stored, &read, &BTreeMap::new()).await?;
    let fetched = read.into_result()?;
    if fetched.found.len() != pulls.len() || !fetched.notes.is_empty() {
        return Err(RereadError::Incomplete {
            missing: pulls.len() - fetched.found.len(),
        });
    }
    let rules = ScoreRules::new(&stored.own_login, &stored.settings);
    let (updated, closed, _) = apply(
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

/// Fence observations independently of whether the aggregate can replace the display snapshot.
pub(super) async fn reconcile_sources(
    state: &AppState,
    scope: &Scope,
    stored: &Snapshot,
    read: &PullRead,
    event_ids: &BTreeMap<PrKey, i64>,
) -> Result<(), DbError> {
    let sources = denied_sources(stored, read, event_ids);
    if !sources.is_empty() {
        state
            .db
            .dashboard()
            .deny_sources(&scope.tenant_id, &scope.user_id, &sources)
            .await?;
    }
    Ok(())
}

fn denied_sources(
    stored: &Snapshot,
    read: &PullRead,
    event_ids: &BTreeMap<PrKey, i64>,
) -> BTreeSet<ItemKey> {
    let rules = ScoreRules::new(&stored.own_login, &stored.settings);
    let mut sources = BTreeSet::new();
    let observations = read.absent.iter().map(|item| (item, None)).chain(
        read.fetched
            .found
            .iter()
            .filter(|(_, detail)| !detail.incomplete)
            .map(|(item, detail)| (item, Some(detail))),
    );
    for (item, detail) in observations {
        let signed = event_ids.get(&PrKey::new(&item.repo, item.number)).copied();
        sources.extend(
            stored
                .pull_requests
                .iter()
                .filter_map(|pr| invalidated_source(pr, item, signed, detail, &rules)),
        );
    }
    sources
}

/// Resolves an observation to the key in existing manifests. Signed events identify it across renames.
fn invalidated_source(
    pr: &StoredPr,
    item: &ItemRef,
    signed_id: Option<i64>,
    detail: Option<&PullDetail>,
    rules: &ScoreRules,
) -> Option<ItemKey> {
    let stored_id = pr.repository_id.filter(|id| *id > 0)?;
    let tracked = pr.private
        && !pr.confirmed_public
        && pr.facts.number == item.number
        && match signed_id {
            Some(id) => id == stored_id,
            None => super::scan::same_repo(&pr.facts.repo, &item.repo),
        };
    if !tracked {
        return None;
    }
    let stored = ItemRef {
        repo: pr.facts.repo.clone(),
        number: item.number,
    };
    let key = stored.pr_key()?;
    let Some(detail) = detail else {
        return Some(key);
    };
    let base = detail.base_repository.as_ref()?;
    let current = ItemRef::parse(&base.name_with_owner, item.number)?;
    let current_id = base.github_id().filter(|id| *id > 0)?;
    if signed_id.is_some_and(|id| id != current_id) {
        return None;
    }
    let visibility = base.visibility_for(&current.repo);
    let changed = current_id != stored_id
        || !super::scan::same_repo(&current.repo, &stored.repo)
        || matches!(detail.state.as_str(), "MERGED" | "CLOSED")
        || matches!(visibility, Some("PUBLIC" | "INTERNAL"))
        || (detail.state == "OPEN"
            && visibility == Some("PRIVATE")
            && !crate::dashboard::judge::same_private_input(
                pr,
                &refreshed_pr(pr, &current, detail, rules),
                &key,
            ));
    changed.then_some(key)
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
    let Some(stored) = snapshot::readable(document) else {
        return Ok(Err(SnapshotUnavailable::Skipped("unreadable snapshot")));
    };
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
pub(super) fn apply(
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
        if renames.contains_key(read) && !renamed.insert(PrKey::new(&item.repo, item.number)) {
            return false;
        }
        *pr = refreshed_pr(pr, item, detail, rules);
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
        title: String::new(),
        url: String::new(),
        updated_at: None,
        relations: BTreeMap::new(),
    };
    let old = &pr.facts;
    let same_catalogue = detail.base_repository.as_ref().is_some_and(|r| {
        let previous = match r.visibility_for(&item.repo) {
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
    new.facts.relations.clone_from(&old.relations);
    new.facts.dependents.clone_from(&old.dependents);
    new.facts.stacked_on.clone_from(&old.stacked_on);
    new
}

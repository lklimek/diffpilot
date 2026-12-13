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

fn stored_repository_class(
    confirmed_public: bool,
    private: bool,
    internal_repository_id: Option<i64>,
) -> Option<&'static str> {
    if confirmed_public {
        Some("PUBLIC")
    } else if internal_repository_id.is_some() {
        Some("INTERNAL")
    } else if private {
        Some("PRIVATE")
    } else {
        None
    }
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
        .filter_map(|pr| {
            let class =
                stored_repository_class(pr.confirmed_public, pr.private, pr.internal_repository_id);
            Some((pr.item_ref(), pr.binding()?, class))
        });
    state
        .dashboard
        .readers()
        .sources
        .track(crate::github::work::ReaderAccess::new(
            state.db.clone(),
            &scope.tenant_id,
            &scope.user_id,
            tracked,
            signed,
        ))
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
            if matches!(error, WorkError::Observation(_)) {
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
        &rules,
        &mut current,
        &found,
        &PullRenames::new(),
        state.dashboard.now(),
    );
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

/// Index the previous private facts once across all physical Q2 batches in a scan.
pub(super) struct PriorSources<'a> {
    pulls: BTreeMap<(i64, u32), Vec<&'a StoredPr>>,
    rules: ScoreRules,
}

impl<'a> PriorSources<'a> {
    pub(super) fn new(snapshot: &'a Snapshot) -> Self {
        let mut pulls: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for pr in &snapshot.pull_requests {
            if !pr.confirmed_public
                && let Some(id) = pr.binding()
            {
                pulls.entry((id, pr.facts.number)).or_default().push(pr);
            }
        }
        Self {
            pulls,
            rules: ScoreRules::new(&snapshot.own_login, &snapshot.settings),
        }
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
            let Some(id) = detail.base_repository.as_ref().and_then(|r| r.github_id()) else {
                return;
            };
            let Some(previous) = prior.pulls.get(&(id, item.number)) else {
                return;
            };
            let signed = event_ids.get(&PrKey::new(&item.repo, item.number)).copied();
            let mut sources = BTreeSet::new();
            for pr in previous {
                if let Some(key) = invalidated_source(pr, item, id, signed, detail, &prior.rules) {
                    sources.insert(key.as_str().to_owned());
                    sources
                        .insert(db::repo::dashboard::PrivateSource::Pull(id, item.number).marker());
                }
            }
            if !sources.is_empty() {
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

/// Resolves an observation to the key in existing manifests. Signed events identify it across renames.
fn invalidated_source(
    pr: &StoredPr,
    item: &ItemRef,
    id: i64,
    signed_id: Option<i64>,
    detail: &PullDetail,
    rules: &ScoreRules,
) -> Option<ItemKey> {
    if signed_id.is_some_and(|signed| signed != id)
        || (signed_id.is_none() && !super::scan::same_repo(&pr.facts.repo, &item.repo))
    {
        return None;
    }
    let stored = ItemRef {
        repo: pr.facts.repo.clone(),
        number: item.number,
    };
    let key = stored.pr_key()?;
    let base = detail.base_repository.as_ref()?;
    let current = ItemRef::parse(&base.name_with_owner, item.number)?;
    let visibility = base.visibility_for(&current.repo);
    // Repository transitions have already fenced their immutable ID at response receipt.
    let changed = super::scan::same_repo(&current.repo, &stored.repo)
        && (matches!(detail.state.as_str(), "MERGED" | "CLOSED")
            || (detail.state == "OPEN"
                && matches!(visibility, Some("PRIVATE" | "INTERNAL"))
                && !crate::dashboard::judge::same_private_input(
                    pr,
                    &refreshed_pr(pr, &current, detail, rules),
                    &key,
                )));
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
    if new.repository_id.is_none() && new.internal_repository_id.is_none() {
        new.denial_repository_id = pr.binding();
    }
    new.auto_judge_blocked = pr.auto_judge_blocked
        && (detail.incomplete
            || (new.repository_id.is_none() && new.internal_repository_id.is_none()));
    new.facts.relations.clone_from(&old.relations);
    new.facts.dependents.clone_from(&old.dependents);
    new.facts.stacked_on.clone_from(&old.stacked_on);
    new
}

#[cfg(test)]
mod unit {
    use super::stored_repository_class;

    #[test]
    fn stored_repository_class_prefers_verified_visibility() {
        assert_eq!(stored_repository_class(true, false, None), Some("PUBLIC"));
        assert_eq!(stored_repository_class(false, true, None), Some("PRIVATE"));
        assert_eq!(
            stored_repository_class(false, true, Some(43)),
            Some("INTERNAL")
        );
        assert_eq!(
            stored_repository_class(false, false, Some(43)),
            Some("INTERNAL")
        );
        assert_eq!(stored_repository_class(false, false, None), None);
    }
}

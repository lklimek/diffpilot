//! The stored snapshot document of a refresh (scan facts, not scores) and what R1/R1b serve from it: the items are
//! scored when read, with the judgements present then and at the snapshot's scan time, so the order changes only
//! when judgements land (plan §D "one snapshot document per refresh").

mod page;
mod view;

use contracts::api::dashboard::{
    DashboardSettings, HistoryEvent, ItemKey, ItemTarget, KindCounts, ScanNote, TodosState,
    TodosStatus,
};
use contracts::time::Timestamp;
use db::error::DbError;
use db::repo::dashboard::{AlarmIdentity, RefreshRecord, Snooze};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::score::{IssueFacts, PrFacts, TodoFacts};
use super::settings;
use crate::state::AppState;

pub(crate) use page::decode_cursor;
pub use page::{CursorError, NO_SNAPSHOT, etag, etag_matches, page, revision};
pub use view::{View, ViewItem, build};
pub(crate) use view::{build_excluded_page, waiting};

/// Version of [`Snapshot`]; a stored document of another version reads as no snapshot (refresh again).
pub const SNAPSHOT_VERSION: u32 = 1;

/// One refresh's scan, as stored (`dashboard_refreshes.snapshot`). Untrusted text is capped at scan time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Unanswered mentions from the scan, independent of scoring.
    #[serde(default)]
    pub mentions: Vec<contracts::api::dashboard::Mention>,
    /// Structured gaps in mention reads for this snapshot.
    #[serde(default)]
    pub mention_coverage: contracts::api::dashboard::MentionCoverage,
    /// [`SNAPSHOT_VERSION`].
    pub version: u32,
    /// The signed-in login at scan time.
    pub own_login: String,
    /// The settings the scan used (display ids and rules stay those of the scan).
    pub settings: DashboardSettings,
    /// Latest committed private-source denial before this scan started Q2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_generation: Option<i64>,
    /// When the scan finished; scores are computed at this time.
    pub scanned_at: Timestamp,
    /// Open pull requests.
    pub pull_requests: Vec<StoredPr>,
    /// Open issues.
    pub issues: Vec<StoredIssue>,
    /// Open MemCan TODOs (read now, or kept from the previous snapshot).
    pub todos: Vec<StoredTodo>,
    /// State of the TODO rows.
    pub todos_state: TodosState,
    /// Chart events of the 12-week window.
    pub history: Vec<HistoryEvent>,
    /// What the scan missed or approximated.
    pub notes: Vec<ScanNote>,
    /// Configured repositories and owners the token cannot see.
    pub unreachable: Vec<String>,
    /// What the scan read before exclusion.
    pub checked: KindCounts,
    /// The pull requests carry GitHub's merge state and the user's write access; false in snapshots stored before
    /// they were recorded.
    #[serde(default)]
    pub merge_states_recorded: bool,
    /// When pull requests of this snapshot were last re-read after a plug-in's change signal (ADR-022); absent
    /// while none was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prs_reread_at: Option<Timestamp>,
    /// Latest GitHub webhook event applied to this dashboard.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_at: Option<Timestamp>,
    /// Times of webhook additions within the current local day.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub event_additions: Vec<Timestamp>,
    /// New webhook items awaiting judgement by a scan or an event ranking.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_event_items: Vec<ItemKey>,
    /// TODO rows hidden because the current settings hide TODOs (read time only, never stored).
    #[serde(skip)]
    pub todos_hidden: bool,
    /// The user's snoozes that have not ended (read time only, never stored; owner SN1).
    #[serde(skip)]
    pub snoozes: Vec<Snooze>,
    /// Reader-only alarm preferences, overlaid on every read and never persisted in the scan document.
    #[serde(skip)]
    pub p0_suppressions: std::collections::BTreeSet<ItemKey>,
}

/// Opaque identifier shared by an alarm control and its mutation precondition.
pub(crate) fn alarm_token(identity: &AlarmIdentity) -> String {
    hex::encode(crate::secrets::sha256(identity.as_str().as_bytes()))
}

impl Snapshot {
    /// Map current locators to the immutable item identities observed by this reader.
    pub(crate) fn alarm_targets(&self) -> impl Iterator<Item = (ItemKey, Option<AlarmIdentity>)> {
        let pulls = self.pull_requests.iter().filter_map(|pr| {
            Some((
                pr.item_ref().pr_key()?,
                pr.node_id.as_deref().and_then(AlarmIdentity::github),
            ))
        });
        let issues = self.issues.iter().filter_map(|issue| {
            let item = ItemTarget::Issue {
                repo: issue.facts.repo.clone(),
                number: issue.facts.number,
            };
            Some((
                ItemKey::new(&item).ok()?,
                issue.node_id.as_deref().and_then(AlarmIdentity::github),
            ))
        });
        let todos = self.todos.iter().filter_map(|todo| {
            let id = todo.facts.id;
            Some((
                ItemKey::new(&ItemTarget::Todo(id)).ok()?,
                Some(AlarmIdentity::todo(id)),
            ))
        });
        pulls.chain(issues).chain(todos)
    }
}

/// A pull request of the snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredPr {
    /// The viewer approved this head and has no subsequent review or conversation action.
    #[serde(default)]
    pub review_complete: bool,
    /// Immutable GitHub pull request node established at discovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    /// Scoring facts.
    pub facts: PrFacts,
    /// GitHub-native stack membership at the latest GitHub read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<contracts::api::dashboard::Stack>,
    /// From a private repository.
    pub private: bool,
    /// Head commit at scan time (review links compare it with the analysed head).
    pub head_sha: String,
    /// Head repository for check/status events from forks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_repository: Option<contracts::common::RepoRef>,
    /// Base commit at scan time (the PR badge takes Ready to merge only at this base); none in a snapshot stored
    /// before it was kept.
    #[serde(default)]
    pub base_sha: Option<String>,
    /// Opened (the awaiting fallback when the request time is unknown).
    pub created_at: Timestamp,
    /// Stable identity from the PR detail read, when GitHub returned one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_id: Option<i64>,
    /// Q2 identity of the reader's catalogue after an incomplete read or denial cleared the assessment binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withheld_catalogue_repository_id: Option<i64>,
    /// INTERNAL cannot be inferred from GitHub's isPrivate flag when the active binding is cleared.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub withheld_catalogue_internal: bool,
    /// Positive PR/repository binding from an otherwise partial detail, usable for personal results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_repository_id: Option<i64>,
    /// Authenticated repository binding for denial checks on incomplete details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denial_repository_id: Option<i64>,
    /// Last visibility verified for the denial-only identity. Older bindings have no class evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denial_repository_class: Option<String>,
    /// An INTERNAL repository identity preserves the reader's catalogue across Q2 rereads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_repository_id: Option<i64>,
    /// A later same-scan observation invalidated these retained PR facts for automatic assessment.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_judge_blocked: bool,
    /// Last committed assessment before this scan started Q2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_watermark: Option<i64>,
    /// Earliest authenticated Q2 observation in the full scan for this private repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_observed_at: Option<Timestamp>,
    /// Confirmed PUBLIC by the GitHub detail read. Old snapshots have no visibility evidence.
    #[serde(default)]
    pub confirmed_public: bool,
    /// Provider CI state before applying dashboard check preferences; absent on older scans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_ci: Option<super::score::CiEffective>,
    /// Failing build, test and lint checks.
    pub ci_red: Vec<String>,
    /// Running build, test and lint checks.
    pub ci_pending: Vec<String>,
    /// Ignored checks not passing, as `name (STATE)` (K17 R4; info only); empty in a snapshot stored before.
    #[serde(default)]
    pub ci_ignored: Vec<String>,
    /// Issues it closes (`closingIssuesReferences`, first 5); empty in a snapshot stored before they were kept.
    #[serde(default)]
    pub linked_issues: Vec<StoredLinkedIssue>,
}

impl StoredPr {
    pub(super) fn bound_public(&self) -> bool {
        self.confirmed_public
            && !self.private
            && !self.auto_judge_blocked
            && self.repository_id.is_some_and(|id| id > 0)
    }

    pub(super) fn binding_class(&self) -> Option<&'static str> {
        match (
            self.repository_id,
            self.internal_repository_id,
            self.denial_repository_id,
        ) {
            (Some(_), _, _) if self.confirmed_public && !self.private => Some("PUBLIC"),
            (Some(_), _, _) if self.private && !self.confirmed_public => Some("PRIVATE"),
            (None, Some(_), _) => Some("INTERNAL"),
            (_, _, Some(id)) if self.binding() == Some(id) => ["PRIVATE", "PUBLIC", "INTERNAL"]
                .into_iter()
                .find(|class| self.denial_repository_class.as_deref() == Some(*class)),
            _ => None,
        }
    }

    pub(super) fn item_ref(&self) -> crate::github::work::ItemRef {
        crate::github::work::ItemRef {
            repo: self.facts.repo.clone(),
            number: self.facts.number,
        }
    }

    pub(super) fn binding(&self) -> Option<i64> {
        self.repository_id
            .or(self.internal_repository_id)
            .or(self.partial_repository_id)
            .or(self.denial_repository_id)
            .filter(|id| *id > 0)
    }
}

/// An issue a pull request closes. The scan reads no repository for it: it is shown under the pull request's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredLinkedIssue {
    /// Number.
    pub number: u32,
    /// Title (capped like other titles).
    pub title: String,
}

/// An issue of the snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredIssue {
    /// GitHub issue node selected by membership discovery.
    #[serde(default)]
    pub node_id: Option<String>,
    /// Repository independently confirmed by the membership scan.
    #[serde(default)]
    pub membership_repository_id: Option<i64>,
    /// Scoring facts.
    pub facts: IssueFacts,
    /// From a private repository, as far as the scan saw (pull request details tell a repository's privacy).
    pub private: bool,
    /// Immutable repository and start of the authenticated read admitting paid issue work.
    #[serde(default)]
    pub access: Option<super::score::SourceObservation>,
    /// Comment count.
    pub comments: u32,
    /// Opened; absent in snapshots stored before it was recorded.
    #[serde(default)]
    pub opened_at: Option<Timestamp>,
}

/// A MemCan TODO of the snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredTodo {
    /// Scoring facts (`changed_at` = the change time of plan §G).
    pub facts: TodoFacts,
    /// MemCan project.
    pub project: String,
    /// Description, plain text, at most 500 characters.
    pub description: Option<String>,
    /// Owner.
    pub owner: Option<String>,
    /// Number of blocking TODOs.
    pub blocked_by: usize,
    /// Change key (plan §G) to find the change time in the next refresh.
    pub change_key: String,
}

/// The user's current snapshot with its refresh; `None` before the first scan, and for a document of an unknown
/// version or shape (logged; the next refresh stores a readable one). TODO rows are left out while the user's
/// current settings hide TODOs (T19), whatever the scan stored; hidden mentions are left out and the snoozes that
/// have not ended are attached (owner SN1).
pub async fn load(
    state: &AppState,
    tenant_id: &str,
    user_id: &str,
) -> Result<Option<(RefreshRecord, Snapshot)>, DbError> {
    let Some((record, document)) = state
        .db
        .dashboard()
        .latest_snapshot::<Value>(tenant_id, user_id)
        .await?
    else {
        return Ok(None);
    };
    let Some(mut snapshot) = readable(document) else {
        return Ok(None);
    };
    restore_bindings(state, tenant_id, user_id, &mut snapshot).await?;
    admit_catalogues(state, user_id, &mut snapshot).await?;
    let settings = settings::effective(&state.db, tenant_id, user_id).await?;
    if settings.include_todos {
        let projects = settings.memcan_projects();
        snapshot
            .todos
            .retain(|task| projects.contains(&task.project));
        snapshot.checked.todo = u32::try_from(snapshot.todos.len()).unwrap_or(u32::MAX);
    } else {
        hide_todos(&mut snapshot);
    }
    let hidden = state
        .db
        .dashboard()
        .hidden_mentions(tenant_id, user_id)
        .await?;
    snapshot
        .mentions
        .retain(|mention| !hidden.contains(&mention.id));
    let now = state.dashboard.now();
    let snoozes = state.db.dashboard().snoozes(tenant_id, user_id).await?;
    snapshot.snoozes = snoozes
        .into_iter()
        .filter(|s| super::snooze::ended(s, &snapshot, &[], now).is_none())
        .collect();
    let suppressed = state
        .db
        .dashboard()
        .p0_suppressions(tenant_id, user_id)
        .await?;
    if !suppressed.is_empty() {
        snapshot.p0_suppressions = snapshot
            .alarm_targets()
            .filter_map(|(key, identity)| suppressed.contains(&identity?).then_some(key))
            .collect();
    }
    Ok(Some((record, snapshot)))
}

pub(super) async fn restore_bindings(
    state: &AppState,
    tenant_id: &str,
    user_id: &str,
    snapshot: &mut Snapshot,
) -> Result<(), DbError> {
    let mut unbound: std::collections::HashMap<_, _> = snapshot
        .pull_requests
        .iter_mut()
        .filter(|pr| pr.binding_class().is_none())
        .filter_map(|pr| Some((pr.item_ref().pr_key()?, pr)))
        .collect();
    let keys: Vec<_> = unbound.keys().cloned().collect();
    for (key, proof) in state
        .db
        .dashboard()
        .pending_target_bindings(tenant_id, user_id, &keys)
        .await?
    {
        if let Some(pr) = unbound.get_mut(&key)
            && proof.repository_id > 0
            && pr.binding().is_none_or(|id| id == proof.repository_id)
        {
            pr.denial_repository_id = Some(proof.repository_id);
            pr.denial_repository_class = proof.visibility;
        }
    }
    Ok(())
}

/// Strip unverifiable catalogue fields before computing any ranking input, including known score parts.
async fn admit_catalogues(
    state: &AppState,
    user: &str,
    snapshot: &mut Snapshot,
) -> Result<(), DbError> {
    let catalogues = snapshot
        .pull_requests
        .iter_mut()
        .map(|pr| {
            (
                pr.binding(),
                pr.confirmed_public && !pr.private,
                &mut pr.facts.milestone_context,
            )
        })
        .chain(snapshot.issues.iter_mut().map(|issue| {
            (
                issue.membership_repository_id,
                !issue.private,
                &mut issue.facts.milestone_context,
            )
        }));
    let mut proofs = db::repo::dashboard::GithubProofFloors::default();
    let mut checked = Vec::new();
    let now = state.dashboard.now();
    use db::repo::dashboard::PrivateSource;
    for (repository, public, ctx) in catalogues {
        let (floor, markers, expiry) = if let Some((id, floor)) = ctx.public_proof()
            && public
            && Some(id) == repository
        {
            (
                floor,
                Vec::from(PrivateSource::public_catalogue_markers(id)),
                None,
            )
        } else {
            ctx.public_repository_id = None;
            let Some(proof) = ctx.reader_access.filter(|p| {
                Some(p.repository_id) == repository
                    && p.repository_id > 0
                    && super::judge::expires_at(p.observed_at) > now
            }) else {
                *ctx = Default::default();
                continue;
            };
            (
                proof.generation,
                Vec::from(PrivateSource::catalogue_markers(proof.repository_id)),
                Some(super::judge::expires_at(proof.observed_at)),
            )
        };
        proofs.require(floor, markers.iter().cloned());
        checked.push((ctx, floor, markers, expiry));
    }
    let versions = state
        .db
        .dashboard()
        .github_denial_versions(user, &proofs)
        .await?;
    let now = state.dashboard.now();
    for (ctx, floor, markers, expiry) in checked {
        if expiry.is_some_and(|at| at <= now)
            || markers
                .iter()
                .any(|m| versions.get(m).is_some_and(|g| *g > floor))
        {
            *ctx = Default::default();
        }
    }
    Ok(())
}

/// Drops the TODO rows, as a scan with TODOs off stores them.
fn hide_todos(snapshot: &mut Snapshot) {
    snapshot.todos_hidden = true;
    snapshot.todos.clear();
    snapshot.checked.todo = 0;
    snapshot.todos_state = TodosState {
        status: TodosStatus::Off,
        read_at: None,
        failed_at: None,
    };
}

/// The snapshot in `document`, if it has this version and shape.
pub(crate) fn readable(document: Value) -> Option<Snapshot> {
    let version = document.get("version").and_then(Value::as_u64);
    if version != Some(u64::from(SNAPSHOT_VERSION)) {
        tracing::warn!(
            ?version,
            "stored dashboard snapshot has another version; shown as none until the next refresh"
        );
        return None;
    }
    let mut snapshot: Snapshot = serde_json::from_value(document)
        .inspect_err(|error| {
            tracing::warn!(%error, "stored dashboard snapshot is unreadable; shown as none until the next refresh");
        })
        .ok()?;
    for pr in &mut snapshot.pull_requests {
        if pr.node_id.as_deref().is_none_or(str::is_empty) {
            pr.auto_judge_blocked = true;
        }
    }
    for issue in &mut snapshot.issues {
        let has_node = issue.node_id.as_deref().is_some_and(|id| !id.is_empty());
        if !has_node {
            // A legacy repository ID can still revoke an outstanding send.
            issue.membership_repository_id = issue
                .membership_repository_id
                .or_else(|| issue.access.map(|proof| proof.repository_id));
        }
        issue.access = issue
            .access
            .filter(|p| has_node && issue.membership_repository_id == Some(p.repository_id));
    }
    Some(snapshot)
}

/// The configured repositories and owners the token could not see at the latest scan (Settings marks).
pub async fn unreachable(
    state: &AppState,
    tenant_id: &str,
    user_id: &str,
) -> Result<Vec<String>, DbError> {
    Ok(load(state, tenant_id, user_id)
        .await?
        .map(|(_, snapshot)| snapshot.unreachable)
        .unwrap_or_default())
}

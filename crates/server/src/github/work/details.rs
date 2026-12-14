//! Alias-batched GraphQL lookups: pull request details (Q2), issue milestones (Q9), history details (Q13) and the
//! reach diagnostic (Q15).

use std::collections::{BTreeMap, HashSet};

use contracts::api::dashboard::{ScanNote, Stack, StackPosition};
use contracts::common::RepoRef;
use contracts::time::Timestamp;
use serde::Deserialize;
use serde_json::Value;

use super::access::Field;
use super::batch::{Lookup, PR_BATCH, literal};
use super::client::{TokenSource, WorkClient, WorkError};
use super::{Fetched, ItemRef, Milestone, note, repo_name, timestamp};

/// Issues per milestone batch (Q9; the skill's size).
const ISSUE_BATCH: usize = 50;
/// Repositories and owners per reach batch (Q15).
const REACH_BATCH: usize = 50;

/// The selection of Q2 (the skill's `PR_DETAIL_QUERY` plus the head and base commits, the repository's privacy and
/// name).
pub(super) const PULL_FRAGMENT: &str = " fragment Pull on PullRequest { number title url state isDraft id \
isCrossRepository body additions deletions createdAt closedAt mergedAt updatedAt mergeable mergeStateStatus reviewDecision \
baseRefName baseRefOid headRefName headRefOid milestone { title number state } \
stackEntry { position stack { id baseRefName size entries(first: 100) { pageInfo { hasNextPage endCursor } \
nodes { position pullRequest { number state } } } } } \
baseRepository { nameWithOwner fullDatabaseId isPrivate visibility viewerPermission defaultBranchRef { name } } \
headRepository { nameWithOwner } author { __typename login } \
labels(first: 20) { nodes { name } } participants { totalCount } \
closingIssuesReferences(first: 5) { nodes { number title labels(first: 10) { nodes { name } } } } \
assignees(first: 10) { nodes { login } } \
reviewRequests(first: 20) { totalCount nodes { requestedReviewer { __typename ... on User { login } \
... on Bot { login } ... on Team { name } } } } \
reviews(last: 20) { totalCount nodes { author { __typename login } state submittedAt commit { oid } } } \
comments(last: 30) { nodes { author { __typename login } body createdAt } } \
reviewThreads(first: 100) { nodes { isResolved isOutdated \
comments(first: 5) { nodes { author { __typename login } body createdAt } } } } \
timelineItems(last: 50, itemTypes: [REVIEW_REQUESTED_EVENT]) { nodes { ... on ReviewRequestedEvent { \
createdAt requestedReviewer { __typename ... on User { login } ... on Bot { login } } } } } \
commits(last: 1) { nodes { commit { statusCheckRollup { state contexts(first: 100) { \
pageInfo { hasNextPage } nodes { __typename ... on CheckRun { name status conclusion startedAt \
checkSuite { workflowRun { workflow { name } } } } ... on StatusContext { context state createdAt } } } } } } } }";

/// A GraphQL connection's nodes.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", bound(deserialize = "N: Deserialize<'de>"))]
pub struct Nodes<N> {
    /// `totalCount`, when selected.
    #[serde(default)]
    pub total_count: Option<u32>,
    /// The nodes.
    #[serde(default)]
    pub nodes: Vec<N>,
}

/// An actor (`User`, `Bot`, `Mannequin`, …).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Actor {
    /// GraphQL type name.
    #[serde(rename = "__typename", default)]
    pub typename: String,
    /// Login.
    #[serde(default)]
    pub login: Option<String>,
}

/// A node with a `login`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Login {
    /// Login.
    pub login: String,
}

/// A node with an `oid`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Oid {
    /// Object id.
    pub oid: String,
}

/// A node with a `name`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Name {
    /// Name.
    pub name: String,
}

/// `{ totalCount }`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Count {
    /// The count.
    pub total_count: u32,
}

/// The base repository of a pull request.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRepository {
    full_database_id: Option<Value>,
    /// `owner/name`.
    pub name_with_owner: String,
    /// Private repository (OD11: shown to this user only).
    pub is_private: bool,
    /// GitHub repository visibility. Only PUBLIC permits mixing unrelated repositories in a judge batch.
    pub visibility: Option<String>,
    /// Default branch.
    pub default_branch_ref: Option<Name>,
    /// The signed-in user's permission (`ADMIN`, `MAINTAIN`, `WRITE`, `TRIAGE`, `READ`); null when unknown.
    #[serde(default)]
    pub viewer_permission: Option<String>,
}

fn verified_repository_id(value: &Value, repo: &RepoRef) -> Option<i64> {
    let identity = PullRepository::deserialize(value).ok()?;
    identity.visibility_for(repo)?;
    identity.github_id().filter(|id| *id > 0)
}

impl PullRepository {
    pub(crate) fn visibility_for(&self, repo: &RepoRef) -> Option<&'static str> {
        if !self.name_with_owner.eq_ignore_ascii_case(&repo_name(repo)) {
            return None;
        }
        match (self.visibility.as_deref(), self.is_private) {
            (Some("PUBLIC"), false) => Some("PUBLIC"),
            (Some("PRIVATE"), true) => Some("PRIVATE"),
            (Some("INTERNAL"), _) => Some("INTERNAL"),
            _ => None,
        }
    }

    /// Stable GitHub repository identity from the details read.
    pub(crate) fn github_id(&self) -> Option<i64> {
        let id = self.full_database_id.as_ref()?;
        id.as_i64().or_else(|| id.as_str()?.parse().ok())
    }
}

/// An issue a pull request closes.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct LinkedIssue {
    /// Number.
    pub number: u32,
    /// Title.
    pub title: String,
    /// Labels.
    pub labels: Nodes<Name>,
}

/// A requested reviewer: user, bot (login) or team (name).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewRequest {
    /// The reviewer; null when GitHub hides it.
    pub requested_reviewer: Option<Reviewer>,
}

/// A requested reviewer.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Reviewer {
    /// `User`, `Bot`, `Team`, …
    #[serde(rename = "__typename", default)]
    pub typename: String,
    /// Login of a user or bot.
    #[serde(default)]
    pub login: Option<String>,
    /// Name of a team.
    #[serde(default)]
    pub name: Option<String>,
}

/// A submitted review.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewNode {
    /// Text of the review.
    #[serde(default)]
    pub body: String,
    /// GitHub permalink.
    #[serde(default)]
    pub url: String,
    /// Author.
    pub author: Option<Actor>,
    /// `APPROVED`, `CHANGES_REQUESTED`, `COMMENTED`, …
    pub state: String,
    /// Submission time (null for a pending review).
    pub submitted_at: Option<Timestamp>,
    /// Commit reviewed (null when GitHub no longer has it or the query does not select it).
    #[serde(default)]
    pub commit: Option<Oid>,
}

/// A comment (conversation or thread).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Comment {
    /// GitHub permalink.
    #[serde(default)]
    pub url: String,
    /// Author.
    pub author: Option<Actor>,
    /// Text (untrusted).
    #[serde(default)]
    pub body: String,
    /// When.
    pub created_at: Timestamp,
}

/// A review thread with its first comments.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewThread {
    /// Resolved.
    pub is_resolved: bool,
    /// Outdated by later commits.
    pub is_outdated: bool,
    /// First five comments.
    pub comments: Nodes<Comment>,
}

/// A `ReviewRequestedEvent`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineRequest {
    /// When.
    #[serde(default)]
    pub created_at: Option<Timestamp>,
    /// Who was asked.
    #[serde(default)]
    pub requested_reviewer: Option<Reviewer>,
}

/// The last commit's `{ commit { statusCheckRollup } }`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct CommitNode {
    /// The commit.
    pub commit: CommitRollup,
}

/// A commit's CI rollup.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitRollup {
    /// Null without any check or status.
    pub status_check_rollup: Option<StatusRollup>,
}

/// CI rollup of the head commit.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct StatusRollup {
    /// `SUCCESS`, `FAILURE`, `PENDING`, `ERROR`, `EXPECTED`.
    pub state: String,
    /// The first 100 check runs and statuses.
    pub contexts: Contexts,
}

/// Check runs and statuses of a rollup.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Contexts {
    /// More than 100 exist.
    pub page_info: HasNextPage,
    /// The contexts.
    pub nodes: Vec<CheckContext>,
}

/// `pageInfo { hasNextPage }`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HasNextPage {
    /// More pages.
    pub has_next_page: bool,
}

/// A check run (`name`, `status`, `conclusion`) or a commit status (`context`, `state`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckContext {
    /// `CheckRun` or `StatusContext`.
    #[serde(rename = "__typename", default)]
    pub typename: String,
    /// Check run name.
    #[serde(default)]
    pub name: Option<String>,
    /// Check run status.
    #[serde(default)]
    pub status: Option<String>,
    /// Check run conclusion.
    #[serde(default)]
    pub conclusion: Option<String>,
    /// Check run start.
    #[serde(default)]
    pub started_at: Option<Timestamp>,
    /// Workflow of a check run (`checkSuite.workflowRun.workflow.name`).
    #[serde(default, deserialize_with = "workflow_name", rename = "checkSuite")]
    pub workflow: Option<String>,
    /// Status context name.
    #[serde(default)]
    pub context: Option<String>,
    /// Status state.
    #[serde(default)]
    pub state: Option<String>,
    /// Status time.
    #[serde(default)]
    pub created_at: Option<Timestamp>,
}

fn workflow_name<'de, De: serde::Deserializer<'de>>(
    deserializer: De,
) -> Result<Option<String>, De::Error> {
    let suite = Value::deserialize(deserializer)?;
    Ok(suite["workflowRun"]["workflow"]["name"]
        .as_str()
        .map(str::to_owned))
}

/// A pull request's head repository.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadRepository {
    /// Repository owner and name.
    pub name_with_owner: String,
}

/// Current facts of an issue.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IssueDetail {
    pub(crate) id: Option<String>,
    pub(crate) state: String,
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) author: Option<Actor>,
    pub(crate) labels: Nodes<Name>,
    pub(crate) milestone: Option<Milestone>,
    pub(crate) created_at: Timestamp,
    pub(crate) updated_at: Timestamp,
    pub(crate) comments: Count,
    #[serde(skip)]
    pub(crate) private: Option<bool>,
    #[serde(skip)]
    pub(crate) repository_id: Option<i64>,
}

/// Details of one open pull request (Q2).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullDetail {
    /// Immutable GitHub pull request node.
    pub id: Option<String>,
    /// A selected assessment field was omitted or GitHub reported a partial result. Local reads can still show the returned facts.
    #[serde(skip)]
    pub(crate) incomplete: bool,
    /// Number.
    pub number: u32,
    /// Title.
    pub title: String,
    /// Web URL.
    pub url: String,
    /// `OPEN`, `CLOSED`, `MERGED`.
    pub state: String,
    /// Draft.
    pub is_draft: bool,
    /// Head in a fork.
    pub is_cross_repository: bool,
    /// Description (untrusted).
    #[serde(default)]
    pub body: String,
    /// Added lines.
    pub additions: u64,
    /// Deleted lines.
    pub deletions: u64,
    /// Opened.
    pub created_at: Timestamp,
    /// Closed (merged or not).
    pub closed_at: Option<Timestamp>,
    /// Merged.
    pub merged_at: Option<Timestamp>,
    /// Last update.
    pub updated_at: Timestamp,
    /// `MERGEABLE`, `CONFLICTING`, `UNKNOWN`.
    pub mergeable: String,
    /// `CLEAN`, `BLOCKED`, `BEHIND`, …
    pub merge_state_status: String,
    /// `APPROVED`, `CHANGES_REQUESTED`, `REVIEW_REQUIRED` or null.
    pub review_decision: Option<String>,
    /// Base branch.
    pub base_ref_name: String,
    /// Head branch.
    pub head_ref_name: String,
    /// Head commit.
    pub head_ref_oid: String,
    /// Base commit.
    #[serde(default)]
    pub base_ref_oid: Option<String>,
    stack_entry: Option<PullStackEntry>,
    /// Milestone.
    pub milestone: Option<Milestone>,
    /// Base repository.
    pub base_repository: Option<PullRepository>,
    /// Head repository, absent if the fork was deleted.
    #[serde(default)]
    pub head_repository: Option<HeadRepository>,
    /// Author (null for a deleted account).
    pub author: Option<Actor>,
    /// Labels (first 20).
    pub labels: Nodes<Name>,
    /// Participants.
    pub participants: Count,
    /// Issues it closes (first 5).
    pub closing_issues_references: Nodes<LinkedIssue>,
    /// Assignees (first 10).
    pub assignees: Nodes<Login>,
    /// Pending review requests (first 20).
    pub review_requests: Nodes<ReviewRequest>,
    /// Last 20 reviews.
    pub reviews: Nodes<ReviewNode>,
    /// Last 30 conversation comments.
    pub comments: Nodes<Comment>,
    /// Review threads (first 100).
    pub review_threads: Nodes<ReviewThread>,
    /// Last 50 review requests.
    pub timeline_items: Nodes<TimelineRequest>,
    /// The head commit's CI.
    pub commits: Nodes<CommitNode>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct PullStackEntry {
    position: u32,
    stack: Option<PullStack>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullStack {
    id: String,
    base_ref_name: String,
    size: u32,
    entries: StackEntries,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StackEntries {
    nodes: Option<Vec<Option<StackMember>>>,
    page_info: Option<StackPageInfo>,
}

impl StackEntries {
    fn next_cursor(&self) -> Option<&str> {
        let info = self.page_info.as_ref().filter(|page| page.has_next_page)?;
        info.end_cursor.as_deref()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StackPageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StackMember {
    position: u32,
    pull_request: Option<StackPull>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct StackPull {
    number: u32,
    state: String,
}

impl PullDetail {
    /// The GitHub-native stack and its open layers above this pull request.
    pub(crate) fn stack(&self) -> Option<Stack> {
        let entry = self.stack_entry.as_ref()?;
        let stack = entry.stack.as_ref()?;
        if stack.size < 2 || entry.position == 0 || entry.position > stack.size {
            return None;
        }
        let mut dependents: Vec<_> = stack
            .entries
            .nodes
            .iter()
            .flatten()
            .flatten()
            .filter(|member| member.position > entry.position)
            .filter_map(|member| {
                member
                    .pull_request
                    .as_ref()
                    .filter(|pr| pr.state == "OPEN")
                    .map(|pr| (member.position, pr.number))
            })
            .collect();
        dependents.sort_unstable();
        let position = if dependents.is_empty() {
            StackPosition::Top
        } else if self.base_ref_name == stack.base_ref_name {
            // GitHub retargets the next open layer to the stack's base when the bottom merges.
            StackPosition::Bottom
        } else {
            StackPosition::Middle
        };
        Some(Stack {
            position,
            size: stack.size,
            dependents: dependents.into_iter().map(|(_, number)| number).collect(),
        })
    }
}

/// History facts of one pull request (Q13).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryPr {
    /// `OPEN`, `CLOSED`, `MERGED`.
    pub state: String,
    /// Opened.
    pub created_at: Timestamp,
    /// Closed (merged or not).
    pub closed_at: Option<Timestamp>,
    /// Merged.
    pub merged_at: Option<Timestamp>,
    /// Author login.
    pub author: Option<String>,
    /// Submission times of the last 20 reviews per scanned login that reviewed it.
    pub reviews: BTreeMap<String, Vec<Timestamp>>,
}

/// What the reach diagnostic (Q15) found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reach {
    /// Repositories the token cannot see.
    pub invisible_repositories: Vec<RepoRef>,
    /// Owners the token cannot see.
    pub invisible_owners: Vec<String>,
    /// Visible repositories that are private.
    pub private_repositories: Vec<RepoRef>,
    /// Immutable identities of repositories verified by the reach query.
    pub repository_ids: BTreeMap<String, i64>,
    /// One note per invisible repository or owner, and per lookup that failed.
    pub notes: Vec<ScanNote>,
}

#[derive(Clone)]
enum ReachKey {
    Repo(RepoRef),
    Owner(String),
}

fn left_out(item: &ItemRef, what: &str, issue: bool) -> ScanNote {
    let key = if issue {
        item.issue_key()
    } else {
        item.pr_key()
    };
    note(
        format!("{what} of {item} could not be read from GitHub; left out of this refresh"),
        key,
    )
}

/// Per-PR observations retained when the aggregate Q2 or Q17 request fails.
pub(crate) struct PullRead<T = PullDetail> {
    pub(crate) fetched: Fetched<T>,
    pub(crate) absent: Vec<ItemRef>,
    pub(crate) error: Option<WorkError>,
}

impl<T> Default for PullRead<T> {
    fn default() -> Self {
        Self {
            fetched: Fetched::default(),
            absent: Vec::new(),
            error: None,
        }
    }
}

impl<T> PullRead<T> {
    pub(crate) fn into_result(mut self) -> Result<Fetched<T>, WorkError> {
        // A later PR-level denial supersedes this lookup's first page.
        for pr in self.absent {
            if self.fetched.found.remove(&pr).is_some() {
                self.fetched.notes.push(left_out(&pr, "Details", false));
            }
        }
        self.error.map_or(Ok(self.fetched), Err)
    }
}

// A nullable parent may be explicitly null; a selected member within a returned object must exist.
fn selected(value: &Value, path: &[&str]) -> bool {
    if path.is_empty() || value.is_null() {
        return true;
    }
    if let Some(nodes) = value.as_array() {
        return nodes.iter().all(|node| selected(node, path));
    }
    value
        .get(path[0])
        .is_some_and(|child| selected(child, &path[1..]))
}

fn assessed_check(check: &Value) -> bool {
    let fields: &[&str] = match check["__typename"].as_str() {
        Some("CheckRun") if selected(check, &["checkSuite", "workflowRun", "workflow", "name"]) => {
            &["name", "status", "conclusion", "startedAt"]
        }
        Some("StatusContext") => &["context", "state", "createdAt"],
        _ => return false,
    };
    fields.iter().all(|field| check.get(field).is_some())
}

fn assessed_commit(node: &Value) -> bool {
    let Some(rollup) = node.pointer("/commit/statusCheckRollup") else {
        return false;
    };
    rollup.is_null()
        || rollup
            .pointer("/contexts/nodes")
            .and_then(Value::as_array)
            .is_some_and(|checks| checks.iter().all(assessed_check))
}

/// The display decoder tolerates partial replies. Proof requires all selected nullable/defaulted
/// members that supply the neutral input and repository eligibility, including nested CI contexts.
fn assessed_fields_present(pr: &Value) -> bool {
    let paths: &[&[&str]] = &[
        &["body"],
        &["reviewDecision"],
        &["milestone", "title"],
        &["author", "login"],
        &["author", "__typename"],
        &["baseRepository", "fullDatabaseId"],
        &["baseRepository", "visibility"],
        &["baseRepository", "defaultBranchRef", "name"],
        &["labels", "nodes", "name"],
        &["reviewThreads", "nodes", "isResolved"],
    ];
    paths.iter().all(|path| selected(pr, path))
        && pr
            .pointer("/commits/nodes")
            .and_then(Value::as_array)
            .is_some_and(|nodes| nodes.iter().all(assessed_commit))
}

impl<T: TokenSource> WorkClient<T> {
    /// Details of pull requests (Q2), ten per query. Missing lookups are left out with a note.
    pub async fn pull_requests(&self, pulls: &[ItemRef]) -> Result<Fetched<PullDetail>, WorkError> {
        self.reread_pulls(pulls).await.into_result()
    }

    pub(crate) async fn reread_pulls(&self, pulls: &[ItemRef]) -> PullRead {
        self.read_details(pulls, true, |_, _| {}).await
    }

    /// The callback sees each complete Q2 detail before a split retry, stack page or unrelated await.
    pub(crate) async fn read_details(
        &self,
        pulls: &[ItemRef],
        stacks: bool,
        observe: impl Fn(&ItemRef, &PullDetail),
    ) -> PullRead {
        let mut read = self.pull_details(pulls, observe).await;
        if stacks && read.error.is_none() {
            for pr in pulls {
                if let Some(stack) = read
                    .fetched
                    .found
                    .get_mut(pr)
                    .and_then(|detail| detail.stack_entry.as_mut())
                    .and_then(|entry| entry.stack.as_mut())
                {
                    match self.read_remaining_stack_entries(pr, stack).await {
                        Ok(true) => read.absent.push(pr.clone()),
                        Ok(false) => {}
                        Err(error) => {
                            read.error = Some(error);
                            break;
                        }
                    }
                }
            }
        }
        read
    }

    async fn pull_details(
        &self,
        pulls: &[ItemRef],
        observe: impl Fn(&ItemRef, &PullDetail),
    ) -> PullRead {
        self.read_pulls(pulls, PULL_FRAGMENT, "...Pull", |pr, value, complete| {
            match PullDetail::deserialize(value) {
                Ok(mut detail) if detail.number == pr.number => {
                    detail.incomplete = !complete || !assessed_fields_present(value);
                    if !detail.incomplete {
                        observe(pr, &detail);
                    }
                    Some(detail)
                }
                Err(error) => {
                    tracing::debug!(%pr, category = ?error.classify(), "GitHub pull request details did not parse");
                    None
                }
                _ => None,
            }
        })
        .await
    }

    async fn read_pulls<V>(
        &self,
        pulls: &[ItemRef],
        fragment: &str,
        fields: &str,
        decode: impl Fn(&ItemRef, &Value, bool) -> Option<V>,
    ) -> PullRead<V> {
        use std::sync::{Mutex, PoisonError};
        let read = Mutex::new(PullRead::default());
        let answers = self
            .batched_observing(
                pulls,
                PR_BATCH,
                fragment,
                |pr| Field::pull(pr, fields),
                |pr, lookup| {
                    let mut read = read.lock().unwrap_or_else(PoisonError::into_inner);
                    match lookup {
                        Lookup::Absent(_) => read.absent.push(pr.clone()),
                        Lookup::Value { value, complete } => {
                            if let Some(detail) = value
                                .get("pullRequest")
                                .filter(|v| !v.is_null())
                                .and_then(|v| decode(pr, v, complete))
                            {
                                read.fetched.found.insert(pr.clone(), detail);
                            }
                        }
                    }
                },
            )
            .await;
        let mut read = read.into_inner().unwrap_or_else(PoisonError::into_inner);
        read.error = answers.err();
        read.fetched.notes = pulls
            .iter()
            .filter(|pr| !read.fetched.found.contains_key(pr))
            .map(|pr| left_out(pr, "Details", false))
            .collect();
        read
    }

    /// Extends the stack and returns true only when the repository or PR lookup proves absence.
    async fn read_remaining_stack_entries(
        &self,
        pr: &ItemRef,
        stack: &mut PullStack,
    ) -> Result<bool, WorkError> {
        let mut cursors = HashSet::new();
        while let Some(cursor) = stack.entries.next_cursor() {
            if !cursors.insert(cursor.to_owned()) {
                break;
            }
            let lookup = Field::pull(
                pr,
                format!(
                    "stackEntry {{ stack {{ id entries(first: 100, after: {}) {{ pageInfo {{ hasNextPage endCursor }} nodes {{ position pullRequest {{ number state }} }} }} }} }}",
                    literal(cursor)
                ),
            );
            let mut data = match self.fields("", &[lookup], 1).await {
                Ok(data) => data,
                Err(error) if error.ends_refresh() => return Err(error),
                Err(_) => {
                    tracing::debug!(%pr, category = "read_failed", "could not read the next GitHub stack page");
                    break;
                }
            };
            let scoped = data.scoped_to(&["a0"]);
            let value = match data.take_lookup("a0", scoped, "pullRequest") {
                Lookup::Absent(_) => return Ok(true),
                Lookup::Value { value, .. } => value,
            };
            let page = &value["pullRequest"]["stackEntry"]["stack"];
            if page["id"].as_str() != Some(stack.id.as_str()) {
                break;
            }
            let Ok(StackEntries {
                nodes: Some(nodes),
                page_info,
            }) = serde_json::from_value(page["entries"].clone())
            else {
                break;
            };
            if nodes.is_empty() {
                break;
            }
            let members = stack.entries.nodes.get_or_insert_default();
            members.extend(nodes);
            if members.len() >= stack.size as usize {
                break;
            }
            stack.entries.page_info = page_info;
        }
        Ok(false)
    }

    /// Q17 retains definitive absences independently of the merge state and any later batch failure.
    pub(crate) async fn merge_states(&self, pulls: &[ItemRef]) -> PullRead<String> {
        self.read_pulls(pulls, "", "mergeStateStatus", |_, value, _| {
            value["mergeStateStatus"].as_str().map(str::to_owned)
        })
        .await
    }

    /// Q9 reads ranked issue facts in batches of ten. A null issue in a visible repository is absent.
    pub(crate) async fn issues<V>(
        &self,
        issues: &[ItemRef],
        observe: impl Fn(&ItemRef, Option<IssueDetail>) -> V,
    ) -> Result<Fetched<V>, WorkError> {
        let answers = self
            .batched_observing(issues, PR_BATCH, "", |issue| {
                Field::repository(
                    &issue.repo,
                    format!(
                        "isPrivate issue(number: {}) {{ state title body
                 author {{ login }} labels(first: 20) {{ nodes {{ name }} }}
                 comments {{ totalCount }}
                 milestone {{ title number state }} createdAt updatedAt number id }} nameWithOwner fullDatabaseId visibility",
                        issue.number
                    ),
                ).numbered_issue(issue.number)
            }, |item, result| {
                let detail = match result {
                    Lookup::Absent(_) => Some(None),
                    Lookup::Value { value, complete: true } => value.get("issue")
                        .filter(|v| v["number"].as_u64() == Some(u64::from(item.number)))
                        .filter(|v| ["author", "milestone"].iter().all(|field| v.get(field).is_some()))
                        .and_then(|v| IssueDetail::deserialize(v).ok())
                        .filter(|d| matches!(d.state.as_str(), "OPEN" | "CLOSED"))
                        .and_then(|mut detail| {
                            detail.private = value["isPrivate"].as_bool().map(|p| p || value["visibility"] == "INTERNAL");
                            detail.repository_id = verified_repository_id(&value, &item.repo);
                            // An incomplete open identity cannot confirm a replacement or renew access.
                            (detail.state == "CLOSED" || (detail.repository_id.is_some()
                                && detail.id.as_deref().is_some_and(|id| !id.is_empty())))
                                .then_some(Some(detail))
                        }),
                    Lookup::Value { .. } => None,
                };
                (item.clone(), detail.map(|d| observe(item, d)))
            }).await?;
        let mut fetched = Fetched::default();
        for (item, result) in answers.resolved {
            if let Some(result) = result {
                fetched.found.insert(item, result);
            } else {
                fetched.notes.push(left_out(&item, "Details", true));
            }
        }
        for issue in answers.failed {
            fetched.notes.push(left_out(&issue, "Details", true));
        }
        Ok(fetched)
    }

    /// Legacy milestone-only lookup, fifty issues per query. The scanner uses `issues`.
    pub async fn issue_milestones(
        &self,
        issues: &[ItemRef],
    ) -> Result<Fetched<Option<Milestone>>, WorkError> {
        let answers = self
            .batched(issues, ISSUE_BATCH, "", |issue| {
                Field::repository(
                    &issue.repo,
                    format!(
                        "issue(number: {}) {{ milestone {{ title number state }} }}",
                        issue.number
                    ),
                )
            })
            .await?;
        let mut fetched = Fetched::default();
        for (issue, value) in answers.resolved {
            let parsed = value["issue"].as_object().map(|found| {
                serde_json::from_value::<Option<Milestone>>(found["milestone"].clone())
            });
            match parsed {
                Some(Ok(milestone)) => {
                    fetched.found.insert(issue, milestone);
                }
                _ => fetched.notes.push(left_out(&issue, "The milestone", true)),
            }
        }
        for issue in answers.failed {
            fetched.notes.push(left_out(&issue, "The milestone", true));
        }
        Ok(fetched)
    }

    /// Creation, close and merge times of pull requests plus the review times of each of `logins` (Q13).
    pub async fn history_details(
        &self,
        pulls: &[ItemRef],
        logins: &[String],
    ) -> Result<Fetched<HistoryPr>, WorkError> {
        let reviews: String = logins
            .iter()
            .enumerate()
            .map(|(index, login)| {
                format!(
                    " r{index}: reviews(author: {}, last: 20) {{ nodes {{ submittedAt }} }}",
                    literal(login)
                )
            })
            .collect();
        let answers = self
            .batched(pulls, PR_BATCH, "", |pr| {
                Field::pull_with_parent(
                    &pr.repo,
                    pr.number,
                    "nameWithOwner fullDatabaseId isPrivate visibility ",
                    &format!(
                        "number state createdAt closedAt mergedAt author {{ login }}{reviews}"
                    ),
                )
                .history()
            })
            .await?;
        let mut fetched = Fetched::default();
        for (pr, value) in answers.resolved {
            let found = &value["pullRequest"];
            let (Some(state), Some(created_at)) =
                (found["state"].as_str(), timestamp(&found["createdAt"]))
            else {
                fetched.notes.push(left_out(&pr, "The history", false));
                continue;
            };
            let reviews = logins
                .iter()
                .enumerate()
                .map(|(index, login)| {
                    let times: Vec<Timestamp> = found[format!("r{index}")]["nodes"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|review| timestamp(&review["submittedAt"]))
                        .collect();
                    (login.clone(), times)
                })
                .filter(|(_, times)| !times.is_empty())
                .collect();
            fetched.found.insert(
                pr,
                HistoryPr {
                    state: state.to_owned(),
                    created_at,
                    closed_at: timestamp(&found["closedAt"]),
                    merged_at: timestamp(&found["mergedAt"]),
                    author: found["author"]["login"].as_str().map(str::to_owned),
                    reviews,
                },
            );
        }
        for pr in answers.failed {
            fetched.notes.push(left_out(&pr, "The history", false));
        }
        Ok(fetched)
    }

    /// Looks up each repository and owner of the user's settings with the user token (Q15), with each visible
    /// repository's privacy; the invisible ones get the note "Not visible to your GitHub token: …".
    pub async fn reach(&self, repos: &[RepoRef], owners: &[String]) -> Result<Reach, WorkError> {
        let keys: Vec<ReachKey> = repos
            .iter()
            .cloned()
            .map(ReachKey::Repo)
            .chain(owners.iter().cloned().map(ReachKey::Owner))
            .collect();
        let answers = self
            .batched_observing(
                &keys,
                REACH_BATCH,
                "",
                |key| match key {
                    ReachKey::Repo(repo) => Field::repository(
                        repo,
                        "id isPrivate nameWithOwner fullDatabaseId visibility",
                    ),
                    ReachKey::Owner(login) => Field::owner(login, "id"),
                },
                |key, result| {
                    let (value, complete) = result.value_and_completeness();
                    (key.clone(), value, complete)
                },
            )
            .await?;
        let mut reach = Reach::default();
        for (key, value, complete) in answers.resolved {
            if !value.is_null() {
                if let ReachKey::Repo(repo) = key {
                    if complete && let Some(id) = verified_repository_id(&value, &repo) {
                        reach
                            .repository_ids
                            .insert(repo_name(&repo).to_ascii_lowercase(), id);
                    }
                    if value["isPrivate"].as_bool() == Some(true)
                        || value["visibility"] == "INTERNAL"
                    {
                        reach.private_repositories.push(repo);
                    }
                }
                continue;
            }
            let name = match key {
                ReachKey::Repo(repo) => {
                    let name = repo_name(&repo);
                    reach.invisible_repositories.push(repo);
                    name
                }
                ReachKey::Owner(login) => {
                    reach.invisible_owners.push(login.clone());
                    login
                }
            };
            reach.notes.push(note(
                format!(
                    "Not visible to your GitHub token: {name} — install the GitHub App there or grant it access"
                ),
                None,
            ));
        }
        for key in answers.failed {
            let name = match key {
                ReachKey::Repo(repo) => repo_name(&repo),
                ReachKey::Owner(login) => login,
            };
            reach.notes.push(note(
                format!("Whether {name} is visible to your GitHub token could not be checked"),
                None,
            ));
        }
        Ok(reach)
    }
}

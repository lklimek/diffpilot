//! Reader-scoped evidence from the named repository or PR field of a physical GitHub query.
use super::client::{QueryData, WorkError};
use super::{ItemRef, PullRepository, repo_name};
use contracts::api::dashboard::{ItemKey, ItemTarget};
use contracts::common::RepoRef;
use db::repo::Db;
use db::repo::dashboard::PrivateSource;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

/// Names are request metadata, never inferred from GitHub messages or from a missing list member.
pub(crate) struct Field {
    pub(super) document: String,
    target: Option<(RepoRef, Option<u32>)>,
    projection: Projection,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Projection {
    Other,
    Issue(u32),
    Catalogue,
    History,
    OwnerRepositories,
}

impl Field {
    pub fn repository(repo: &RepoRef, fields: impl AsRef<str>) -> Self {
        let document = format!(
            "repository(owner: {}, name: {}) {{ {} }}",
            super::batch::literal(&repo.owner),
            super::batch::literal(&repo.name),
            fields.as_ref()
        );
        Self {
            document,
            target: Some((repo.clone(), None)),
            projection: Projection::Other,
        }
    }
    pub fn pull(pr: &ItemRef, fields: impl AsRef<str>) -> Self {
        Self::pull_with_parent(&pr.repo, pr.number, "", fields.as_ref())
    }
    pub fn pull_with_parent(repo: &RepoRef, number: u32, parent: &str, fields: &str) -> Self {
        let mut field = Self::repository(
            repo,
            format!("{parent}pullRequest(number: {number}) {{ {fields} }}"),
        );
        field.target = Some((repo.clone(), Some(number)));
        field
    }
    pub fn catalogue(mut self) -> Self {
        self.projection = Projection::Catalogue;
        self
    }
    pub fn numbered_issue(mut self, number: u32) -> Self {
        self.projection = Projection::Issue(number);
        self
    }
    pub(super) fn item_field(&self) -> &'static str {
        if matches!(self.projection, Projection::Issue(_)) {
            "issue"
        } else {
            "pullRequest"
        }
    }
    pub fn history(mut self) -> Self {
        self.projection = Projection::History;
        self
    }
    pub fn owner(login: &str, fields: impl AsRef<str>) -> Self {
        Self {
            document: format!(
                "repositoryOwner(login: {}) {{ {} }}",
                super::batch::literal(login),
                fields.as_ref()
            ),
            target: None,
            projection: Projection::Other,
        }
    }
    pub fn owner_repositories(login: &str, after: &str, fields: &str) -> Self {
        let mut field = Self::owner(
            login,
            format!(
                "repositories(first: 100, isArchived: false{after}) {{ pageInfo {{ hasNextPage endCursor }} \
                 nodes {{ nameWithOwner fullDatabaseId isPrivate visibility {fields} }} }}"
            ),
        );
        field.projection = Projection::OwnerRepositories;
        field
    }
}

const REPOSITORY_IDENTITY_FIELDS: &[&str] =
    &["fullDatabaseId", "nameWithOwner", "visibility", "isPrivate"];

fn repository_identity(value: &Value) -> Option<(i64, String, &'static str)> {
    let repository = PullRepository::deserialize(value).ok()?;
    let id = repository.github_id().filter(|id| *id > 0)?;
    let repo = super::parse_repo(&repository.name_with_owner)?;
    Some((
        id,
        repo_name(&repo).to_ascii_lowercase(),
        repository.visibility_for(&repo)?,
    ))
}

/// Used to order source denials. A bound identity alone cannot authorize an assessment import.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct PullBinding {
    pub repository_id: i64,
    pub q2_generation: Option<i64>,
    pub visibility: Option<&'static str>,
}

struct NamedDenial {
    at: u64,
    needs_binding: bool,
}

/// Scan-local evidence for a retained PR, including details without a trusted repository ID.
#[derive(Default)]
struct PullRead {
    start: u64,
    terminal_at: Option<u64>,
}

#[derive(Default)]
struct Bindings {
    identities: BTreeMap<i64, (String, Option<&'static str>)>,
    names: BTreeMap<String, BTreeSet<i64>>,
    keys: BTreeMap<i64, BTreeMap<u32, BTreeSet<ItemKey>>>,
    pulls: BTreeMap<ItemKey, PullBinding>,
    signed: BTreeMap<(String, u32), i64>,
    /// Name-only evidence is local to this reader's scan. SQLite markers require a bound identity.
    denials: BTreeMap<(String, Option<u32>), NamedDenial>,
    reads: BTreeMap<(String, u32), PullRead>,
}

impl Bindings {
    fn bind(
        &mut self,
        item: &ItemRef,
        id: i64,
        visibility: Option<&'static str>,
        q2_generation: Option<i64>,
    ) {
        let name = repo_name(&item.repo).to_ascii_lowercase();
        let identity = self
            .identities
            .entry(id)
            .or_insert_with(|| (name.clone(), visibility));
        if visibility.is_some() {
            *identity = (name.clone(), visibility);
        }
        if let Some(key) = item.pr_key() {
            self.pulls.insert(
                key.clone(),
                PullBinding {
                    repository_id: id,
                    q2_generation,
                    visibility,
                },
            );
            self.names.entry(name).or_default().insert(id);
            self.keys
                .entry(id)
                .or_default()
                .entry(item.number)
                .or_default()
                .insert(key);
        }
    }

    fn deny(&self, id: i64, number: Option<u32>, out: &mut BTreeSet<String>) {
        let prs = self.keys.get(&id);
        if let Some(n) = number {
            out.insert(PrivateSource::Pull(id, n).marker());
            if let Some(keys) = prs.and_then(|prs| prs.get(&n)) {
                out.extend(keys.iter().map(|key| key.as_str().to_owned()));
            }
        } else {
            out.insert(PrivateSource::Repository(id).marker());
            if let Some(prs) = prs {
                out.extend(prs.values().flatten().map(|key| key.as_str().to_owned()));
            }
        }
    }
    fn terminal_pull(
        &mut self,
        repo: &RepoRef,
        number: Option<u32>,
        details: bool,
        value: &Value,
        response: (&QueryData, &str, u64),
        receipt: &mut Receipt,
    ) {
        let parent = if details {
            &value["pullRequest"]["baseRepository"]
        } else {
            value
        };
        let Ok(parent) = PullRepository::deserialize(parent) else {
            return;
        };
        let Some(id) = parent.github_id().filter(|id| *id > 0) else {
            return;
        };
        if parent.visibility_for(repo).is_none() {
            return;
        }
        let (data, alias, at) = response;
        let name = repo_name(repo).to_ascii_lowercase();
        let path: &[&str] = if number.is_some() {
            &["pullRequest"]
        } else {
            &["pullRequests", "nodes"]
        };
        let mut observe = |index: usize, pr: &Value| {
            let Some(n) = pr["number"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0)
            else {
                return;
            };
            let partial = data.field_failed(
                alias,
                path,
                number.is_none().then_some(index),
                &["number", "state", "createdAt"],
            );
            if !partial
                && number.is_none_or(|wanted| wanted == n)
                && matches!(pr["state"].as_str(), Some("CLOSED" | "MERGED"))
                && super::timestamp(&pr["createdAt"]).is_some()
            {
                let key = (name.clone(), n);
                if self
                    .signed
                    .get(&key)
                    .is_some_and(|expected| *expected != id)
                {
                    return;
                }
                if let Some(read) = self.reads.get_mut(&key) {
                    read.terminal_at = read.terminal_at.max(Some(at));
                }
                if number.is_some()
                    || self.reads.contains_key(&key)
                    || self.keys.get(&id).is_some_and(|prs| prs.contains_key(&n))
                    || receipt.scope.as_deref().is_some_and(|scope| {
                        scope
                            .checks
                            .values()
                            .any(|targets| targets.pulls.contains_key(&key))
                    })
                {
                    receipt.denied.insert(PrivateSource::Pull(id, n).marker());
                }
            }
        };
        match number {
            Some(_) => observe(0, &value["pullRequest"]),
            None => {
                if let Some(nodes) = value
                    .pointer("/pullRequests/nodes")
                    .and_then(Value::as_array)
                {
                    for (i, node) in nodes.iter().enumerate() {
                        observe(i, node);
                    }
                }
            }
        }
    }

    fn unique_name_binding(&self, name: &str) -> Option<i64> {
        self.names
            .get(name)
            .filter(|ids| ids.len() == 1)?
            .first()
            .copied()
    }

    fn record_identity(
        &mut self,
        (id, canonical, class): (i64, String, &'static str),
        receipt: &mut Receipt,
    ) {
        let bound = self.names.entry(canonical.clone()).or_default();
        for &old in bound.iter() {
            if old != id && self.keys.contains_key(&old) {
                receipt
                    .denied
                    .insert(PrivateSource::Repository(old).marker());
            }
        }
        bound.clear();
        bound.insert(id);
        receipt.observe(&canonical, None, Some((id, class)));
        if let Some(known) = self.identities.get_mut(&id) {
            if known.0 != canonical || known.1.is_some_and(|previous| previous != class) {
                receipt
                    .denied
                    .insert(PrivateSource::Repository(id).marker());
            }
            *known = (canonical, Some(class));
        }
    }

    fn owner_repositories(
        &mut self,
        data: &QueryData,
        alias: &str,
        value: &Value,
        receipt: &mut Receipt,
    ) {
        let Some(nodes) = value
            .pointer("/repositories/nodes")
            .and_then(Value::as_array)
        else {
            return;
        };
        for (index, node) in nodes.iter().enumerate() {
            if data.field_failed(
                alias,
                &["repositories", "nodes"],
                Some(index),
                REPOSITORY_IDENTITY_FIELDS,
            ) {
                continue;
            }
            if let Some(identity) = repository_identity(node) {
                self.record_identity(identity, receipt);
            }
        }
    }

    fn observe(
        &mut self,
        (start, floor, at): (u64, Option<i64>, u64),
        repo: &RepoRef,
        number: Option<u32>,
        value: &Value,
        evidence: Evidence,
        receipt: &mut Receipt,
    ) {
        let name = repo_name(repo).to_ascii_lowercase();
        let signed = number.and_then(|n| self.signed.get(&(name.clone(), n)).copied());
        let pull_key = number.and_then(|number| {
            ItemRef {
                repo: repo.clone(),
                number,
            }
            .pr_key()
        });
        let expected = signed
            .or_else(|| {
                pull_key
                    .as_ref()
                    .and_then(|key| self.pulls.get(key))
                    .map(|b| b.repository_id)
            })
            .or_else(|| self.unique_name_binding(&name));
        let pull = &value["pullRequest"];
        if floor.is_some()
            && !matches!(evidence, Evidence::Denied(_))
            && number.is_some_and(|n| pull["number"].as_u64() != Some(u64::from(n)))
        {
            return;
        }
        let base = if floor.is_some() {
            &pull["baseRepository"]
        } else {
            value
        };
        let observed = repository_identity(base);
        let seen = observed
            .as_ref()
            .and_then(|(id, canonical, class)| (canonical == &name).then_some((*id, *class)));
        if let Some((id, canonical, class)) = observed {
            if signed.is_some_and(|signed| signed != id)
                || (canonical != name && expected != Some(id))
            {
                return;
            }
            self.record_identity((id, canonical, class), receipt);
        } else if evidence == Evidence::Complete
            && floor.is_none()
            && value.get("id").is_some_and(|id| !id.is_null())
            && signed.is_none()
            && let Some((old, (_, Some(class)))) =
                expected.and_then(|id| self.identities.get(&id).map(|identity| (id, identity)))
            && match value.get("visibility") {
                Some(visibility) if !visibility.is_null() => PullRepository::deserialize(value)
                    .ok()
                    .and_then(|r| r.visibility_for(repo))
                    .is_some_and(|seen| seen != *class),
                _ => value
                    .get("isPrivate")
                    .and_then(Value::as_bool)
                    .is_some_and(|private| {
                        matches!((*class, private), ("PUBLIC", true) | ("PRIVATE", false))
                    }),
            }
        {
            receipt
                .denied
                .insert(PrivateSource::Repository(old).marker());
        }
        if let Evidence::Denied(which) = evidence {
            let denied_number = if which == Boundary::Repository {
                None
            } else {
                number
            };
            let bound = signed.filter(|id| *id > 0).or_else(|| {
                expected.filter(|id| {
                    self.keys
                        .get(id)
                        .is_some_and(|prs| denied_number.is_none_or(|n| prs.contains_key(&n)))
                })
            });
            if let Some(id) = bound {
                self.deny(id, denied_number, &mut receipt.denied);
            } else if signed.is_none() {
                receipt.observe(&name, denied_number, None);
            }
            if signed.is_none() {
                if which == Boundary::Repository {
                    // A targeted refresh can leave multiple repository IDs under the same name.
                    for (id, (canonical, _)) in &self.identities {
                        if Some(*id) != bound && canonical == &name {
                            self.deny(*id, None, &mut receipt.denied);
                        }
                    }
                }
                self.denials.insert(
                    (name, denied_number),
                    NamedDenial {
                        at,
                        needs_binding: bound.is_none(),
                    },
                );
            }
            return;
        }
        let (Some(generation), Some(n), Some((id, visibility))) = (floor, number, seen) else {
            return;
        };
        if signed.is_some_and(|expected| expected != id) {
            return;
        }
        let item = ItemRef {
            repo: repo.clone(),
            number: n,
        };
        self.bind(&item, id, Some(visibility), Some(generation));
        for which in [None, Some(n)] {
            if let Some(d) = self.denials.get_mut(&(name.clone(), which))
                && d.needs_binding
                && d.at >= start
            {
                d.needs_binding = false;
                self.deny(id, which, &mut receipt.denied);
            }
        }
    }
}

type Identity = (i64, &'static str);

#[derive(Default, Debug)]
struct CheckingTarget {
    identity: Option<Identity>,
    denied: bool,
}

type ReaderObservers = Arc<Mutex<Observers>>;
#[derive(Default, Debug)]
struct CheckingTargets {
    pulls: BTreeMap<(String, u32), (ItemKey, CheckingTarget)>,
    /// Retain the first canonical name even if the target has not received its Q2 identity yet.
    names: BTreeMap<i64, String>,
}

pub(crate) struct TargetCheck {
    scope: ReaderObservers,
    id: uuid::Uuid,
}

impl Drop for TargetCheck {
    fn drop(&mut self) {
        self.scope
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .checks
            .remove(&self.id);
    }
}

#[derive(Default)]
struct Receipt<'a> {
    scope: Option<&'a mut Observers>,
    denied: BTreeSet<String>,
}

impl Receipt<'_> {
    fn observe(&mut self, name: &str, number: Option<u32>, identity: Option<Identity>) {
        let Some(scope) = &mut self.scope else { return };
        if let Some((id, class)) = identity {
            scope.targets.retain(|key, (cached, _)| {
                let ItemTarget::PullRequest { repo, .. } = key.target() else {
                    return false;
                };
                let same_name = repo_name(&repo).eq_ignore_ascii_case(name);
                (!same_name && cached.0 != id) || (same_name && *cached == (id, class))
            });
        }
        for targets in scope.checks.values_mut() {
            let renamed = identity.is_some_and(|(id, _)| {
                targets.names.entry(id).or_insert_with(|| name.to_owned()) != name
            });
            for ((repo, n), (_, target)) in &mut targets.pulls {
                if let Some((id, _)) = identity
                    && ((repo == name && renamed)
                        || (repo != name && target.identity.is_some_and(|known| known.0 == id)))
                {
                    target.denied = true;
                    self.denied.insert(PrivateSource::Repository(id).marker());
                }
                if repo == name && number.is_none_or(|wanted| wanted == *n) {
                    if let Some(seen) = identity {
                        target.denied |=
                            target.identity.replace(seen).is_some_and(|old| old != seen);
                    } else {
                        target.denied = true;
                    }
                }
            }
        }
    }
}

#[derive(Debug, Default)]
struct Observers {
    readers: Vec<Weak<Mutex<Bindings>>>,
    checks: BTreeMap<uuid::Uuid, CheckingTargets>,
    targets: BTreeMap<ItemKey, (Identity, tokio::time::Instant)>,
}

/// In-flight observations and paid target identities scoped to the same reader.
#[derive(Debug, Default)]
pub(crate) struct SourceObservers(Mutex<BTreeMap<(String, String), ReaderObservers>>);

impl SourceObservers {
    fn scope(&self, tenant: &str, user: &str) -> ReaderObservers {
        let now = tokio::time::Instant::now();
        let mut scopes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        scopes.retain(|_, entry| {
            let mut scope = entry.lock().unwrap_or_else(PoisonError::into_inner);
            scope.readers.retain(|r| r.strong_count() > 0);
            scope.targets.retain(|_, (_, expiry)| *expiry > now);
            Arc::strong_count(entry) > 1 || !scope.targets.is_empty()
        });
        scopes
            .entry((tenant.to_owned(), user.to_owned()))
            .or_default()
            .clone()
    }

    pub fn track(&self, mut reader: ReaderAccess) -> ReaderAccess {
        let entry = self.scope(&reader.tenant, &reader.user);
        {
            let mut scope = entry.lock().unwrap_or_else(PoisonError::into_inner);
            let mut bindings = reader
                .bindings
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for (key, (identity, _)) in &scope.targets {
                let ItemTarget::PullRequest { repo, .. } = key.target() else {
                    continue;
                };
                let name = repo_name(&repo).to_ascii_lowercase();
                if bindings
                    .names
                    .get(&name)
                    .is_some_and(|ids| ids.iter().any(|id| *id != identity.0))
                    || bindings
                        .identities
                        .get(&identity.0)
                        .is_some_and(|(known, class)| {
                            *known != name || class.is_some_and(|c| c != identity.1)
                        })
                {
                    continue;
                }
                bindings.bind_target(key, *identity);
            }
            scope.readers.push(Arc::downgrade(&reader.bindings));
        }
        reader.scope = Some(entry);
        reader
    }

    /// Enroll before sampling the denial generation. Dropping the guard ends this read's overlap.
    pub fn checking<'a>(
        &self,
        tenant: &str,
        user: &str,
        keys: impl Iterator<Item = (&'a ItemKey, Option<Identity>)>,
    ) -> TargetCheck {
        let scope = self.scope(tenant, user);
        let id = uuid::Uuid::new_v4();
        let targets = keys
            .filter_map(|(key, identity)| {
                let ItemTarget::PullRequest { repo, number } = key.target() else {
                    return None;
                };
                Some((
                    (repo_name(&repo).to_ascii_lowercase(), number),
                    (
                        key.clone(),
                        CheckingTarget {
                            identity,
                            denied: false,
                        },
                    ),
                ))
            })
            .collect();
        scope
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .checks
            .insert(
                id,
                CheckingTargets {
                    pulls: targets,
                    ..Default::default()
                },
            );
        TargetCheck { scope, id }
    }
}

impl TargetCheck {
    pub fn learn<'a>(
        self,
        expiry: tokio::time::Instant,
        verified: impl Iterator<Item = (&'a ItemKey, Identity)>,
    ) -> BTreeSet<ItemKey> {
        let mut scope = self.scope.lock().unwrap_or_else(PoisonError::into_inner);
        let blocked: BTreeSet<_> = scope
            .checks
            .get(&self.id)
            .into_iter()
            .flat_map(|targets| targets.pulls.values())
            .filter(|(_, t)| t.denied)
            .map(|(key, _)| key.clone())
            .collect();
        for (key, identity) in verified.filter(|(key, _)| !blocked.contains(*key)) {
            scope.targets.insert(key.clone(), (identity, expiry));
            for reader in scope.readers.iter().filter_map(Weak::upgrade) {
                reader
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .bind_target(key, identity);
            }
        }
        blocked
    }
}

impl Bindings {
    fn bind_target(&mut self, key: &ItemKey, (id, class): Identity) {
        let ItemTarget::PullRequest { repo, number } = key.target() else {
            return;
        };
        let binding = self.pulls.get(key);
        if binding.is_none_or(|b| b.repository_id != id || b.visibility != Some(class)) {
            let floor = binding
                .filter(|b| b.repository_id == id)
                .and_then(|b| b.q2_generation);
            self.bind(&ItemRef { repo, number }, id, Some(class), floor);
        }
    }
}

/// One authenticated reader and its original/signed repository bindings. Each response records its
/// definitive observations before any aggregate, retry, pagination or rendering decision.
pub(crate) struct ReaderAccess {
    db: Db,
    tenant: String,
    user: String,
    scope: Option<ReaderObservers>,
    sequence: AtomicU64,
    bindings: Arc<Mutex<Bindings>>,
}
impl ReaderAccess {
    pub fn new(
        db: Db,
        tenant: &str,
        user: &str,
        tracked: impl Iterator<Item = (ItemRef, Option<i64>, Option<&'static str>)>,
        signed: impl Iterator<Item = (ItemRef, i64)>,
    ) -> Self {
        let mut bindings = Bindings::default();
        for (pr, id, class) in tracked {
            if let Some(id) = id.filter(|id| *id > 0) {
                bindings.bind(&pr, id, class, None);
            } else {
                bindings
                    .reads
                    .entry((repo_name(&pr.repo).to_ascii_lowercase(), pr.number))
                    .or_default();
            }
        }
        for (pr, id) in signed {
            bindings
                .signed
                .insert((repo_name(&pr.repo).to_ascii_lowercase(), pr.number), id);
        }
        Self {
            db,
            tenant: tenant.to_owned(),
            user: user.to_owned(),
            scope: None,
            sequence: AtomicU64::new(0),
            bindings: Arc::new(Mutex::new(bindings)),
        }
    }
    pub fn track_repositories(self, repositories: impl Iterator<Item = (RepoRef, i64)>) -> Self {
        {
            let mut bindings = self.bindings.lock().unwrap_or_else(PoisonError::into_inner);
            for (repo, id) in repositories {
                let name = repo_name(&repo).to_ascii_lowercase();
                bindings.names.entry(name.clone()).or_default().insert(id);
                bindings.identities.entry(id).or_insert((name, None));
                bindings.keys.entry(id).or_default();
            }
        }
        self
    }

    pub(super) async fn deny_sign_in(&self) -> Result<(), WorkError> {
        self.db
            .queue_sign_in_denial(&self.tenant, &self.user)
            .await
            .map_err(|_| WorkError::Interrupted)??;
        Ok(())
    }

    pub fn tick(&self) -> u64 {
        self.sequence.fetch_add(1, Ordering::Relaxed)
    }
    pub async fn generation(&self) -> Result<i64, WorkError> {
        Ok(self
            .db
            .dashboard()
            .reader_generation(&self.tenant, &self.user)
            .await?)
    }
    pub fn scan_evidence(&self, item: &ItemRef, key: &ItemKey) -> (Option<PullBinding>, bool) {
        let bindings = self.bindings.lock().unwrap_or_else(PoisonError::into_inner);
        let name = repo_name(&item.repo).to_ascii_lowercase();
        let read = bindings.reads.get(&(name.clone(), item.number));
        let start = read.map_or(0, |read| read.start);
        let denied = read
            .and_then(|read| read.terminal_at)
            .is_some_and(|at| at >= start)
            || [None, Some(item.number)].into_iter().any(|number| {
                bindings
                    .denials
                    .get(&(name.clone(), number))
                    .is_some_and(|d| d.at >= start)
            });
        let pull = bindings.pulls.get(key);
        let id = pull
            .map(|p| p.repository_id)
            .or_else(|| bindings.unique_name_binding(&name));
        let binding = id.map(|id| PullBinding {
            repository_id: id,
            q2_generation: pull.and_then(|p| p.q2_generation),
            visibility: bindings.identities.get(&id).and_then(|identity| identity.1),
        });
        (binding, denied)
    }

    pub(super) fn received(
        &self,
        start: u64,
        floor: Option<i64>,
        fields: &[Field],
        data: &QueryData,
    ) -> Option<tokio::task::JoinHandle<Result<(), db::error::DbError>>> {
        let aliases: Vec<_> = (0..fields.len()).map(|i| format!("a{i}")).collect();
        if !data.scoped_to(&aliases) {
            return None;
        }
        let mut scope = self
            .scope
            .as_ref()
            .map(|s| s.lock().unwrap_or_else(PoisonError::into_inner));
        let mut receipt = Receipt {
            scope: scope.as_deref_mut(),
            ..Default::default()
        };
        {
            let at = self.tick();
            let mut bindings = self.bindings.lock().unwrap_or_else(PoisonError::into_inner);
            for (field, alias) in fields.iter().zip(aliases) {
                let Some(value) = data.fields.get(&alias) else {
                    continue;
                };
                let Some((repo, number)) = &field.target else {
                    if field.projection == Projection::OwnerRepositories {
                        bindings.owner_repositories(data, &alias, value, &mut receipt);
                    }
                    continue;
                };
                if field.projection == Projection::Catalogue
                    && data.errors.iter().any(|e| {
                        e.field() == alias
                            && (e.denies_item(Some("releases"))
                                || e.denies_item(Some("milestones")))
                    })
                    && !data.field_failed(&alias, &[], None, REPOSITORY_IDENTITY_FIELDS)
                    && let Some((id, _, _)) = repository_identity(value)
                {
                    receipt.denied.insert(PrivateSource::Catalogue(id).marker());
                }
                if let Projection::Issue(n) = field.projection
                    && matches!(
                        data.item_evidence(&alias, Some(value), Some("issue"), true),
                        Evidence::Denied(_)
                    )
                    && let Some(key) = (ItemRef {
                        repo: repo.clone(),
                        number: n,
                    })
                    .issue_key()
                {
                    receipt.denied.insert(key.to_string());
                }
                let evidence = data.evidence(&alias, Some(value), number.is_some(), true);
                let details = floor.is_some();
                let parent: &[&str] = if details {
                    &["pullRequest", "baseRepository"]
                } else {
                    &[]
                };
                let parent_failed =
                    data.field_failed(&alias, parent, None, REPOSITORY_IDENTITY_FIELDS);
                if details
                    && let Some(n) = number
                    && value["pullRequest"]["number"].as_u64() == Some(u64::from(*n))
                    && !data.field_failed(&alias, &["pullRequest"], None, &["number"])
                {
                    bindings
                        .reads
                        .entry((repo_name(repo).to_ascii_lowercase(), *n))
                        .or_default()
                        .start = start;
                } else if details && !matches!(evidence, Evidence::Denied(_)) {
                    continue;
                }
                if parent_failed && !matches!(evidence, Evidence::Denied(_)) {
                    continue;
                }
                if !parent_failed && (number.is_some() || field.projection == Projection::History) {
                    bindings.terminal_pull(
                        repo,
                        *number,
                        details,
                        value,
                        (data, &alias, at),
                        &mut receipt,
                    );
                }
                bindings.observe(
                    (start, floor, at),
                    repo,
                    *number,
                    if parent_failed { &Value::Null } else { value },
                    evidence,
                    &mut receipt,
                );
            }
        }
        (!receipt.denied.is_empty()).then(|| {
            self.db
                .queue_source_denials(&self.tenant, &self.user, receipt.denied)
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Boundary {
    Repository,
    Item,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Evidence {
    Denied(Boundary),
    Complete,
    Partial,
}
impl QueryData {
    /// Match the response path up to a required scalar, including errors on any of its parents.
    fn field_failed(
        &self,
        alias: &str,
        parent: &[&str],
        node: Option<usize>,
        required: &[&str],
    ) -> bool {
        self.errors.iter().filter(|e| e.field() == alias).any(|e| {
            let mut path = e.path()[1..].iter();
            for &name in parent {
                let Some(step) = path.next() else { return true };
                if step != name {
                    return false;
                }
            }
            if let Some(node) = node {
                let Some(index) = path.next().and_then(Value::as_u64) else {
                    return true;
                };
                if index != node as u64 {
                    return false;
                }
            }
            path.next()
                .and_then(Value::as_str)
                .is_none_or(|f| required.contains(&f))
        })
    }

    pub(super) fn evidence(
        &self,
        alias: &str,
        value: Option<&Value>,
        pull: bool,
        scoped: bool,
    ) -> Evidence {
        self.item_evidence(alias, value, pull.then_some("pullRequest"), scoped)
    }

    pub(super) fn item_evidence(
        &self,
        alias: &str,
        value: Option<&Value>,
        item: Option<&str>,
        scoped: bool,
    ) -> Evidence {
        let Some(value) = value.filter(|_| scoped) else {
            return Evidence::Partial;
        };
        if item == Some("issue")
            && value["issue"]["state"] == "CLOSED"
            && !self.field_failed(alias, &["issue"], None, &["state"])
        {
            return Evidence::Denied(Boundary::Item);
        }
        let item_absent = item.is_some_and(|field| value.get(field) == Some(&Value::Null));
        let mut boundary = None;
        for error in self.errors.iter().filter(|e| e.field() == alias) {
            // A failed selected repository scalar cannot have nulled the sibling item.
            if item_absent
                && let [_, field] = error.path()
                && field.as_str().is_some_and(|f| {
                    REPOSITORY_IDENTITY_FIELDS.contains(&f) && value.get(f).is_some()
                })
            {
                continue;
            }
            if !error.denies_item(item) {
                return Evidence::Partial;
            }
            let current = if error.path().len() == 1 && value.is_null() {
                Boundary::Repository
            } else if item.is_some() && error.path().len() == 2 && (value.is_null() || item_absent)
            {
                Boundary::Item
            } else {
                return Evidence::Partial;
            };
            if boundary.is_some_and(|previous| previous != current) {
                return Evidence::Partial;
            }
            boundary = Some(current);
        }
        match boundary {
            Some(scope) => Evidence::Denied(scope),
            None if value.is_null() => Evidence::Denied(Boundary::Repository),
            None if item_absent => Evidence::Denied(Boundary::Item),
            None => Evidence::Complete,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn prompt_source_contract_numbered_terminal_receipt_revokes_the_pull() {
        let db = Db::in_memory().await.unwrap();
        let tenant = db::repo::DEFAULT_TENANT;
        db::repo::tenants::testing::allow_login(&db, tenant, "alice", 7)
            .await
            .unwrap();
        db.users()
            .upsert_member(
                tenant,
                "u1",
                &db::repo::users::GithubProfile {
                    github_id: 7,
                    login: "alice".into(),
                    name: None,
                    avatar_url: None,
                },
                contracts::time::Timestamp::now(),
            )
            .await
            .unwrap();
        let pr = ItemRef::new("acme", "wallet", 2).unwrap();
        let reader = ReaderAccess::new(
            db.clone(),
            tenant,
            "u1",
            [(pr.clone(), Some(42), Some("PUBLIC"))].into_iter(),
            std::iter::empty(),
        );
        for state in ["CLOSED", "MERGED"] {
            let field = Field::pull_with_parent(
                &pr.repo,
                pr.number,
                "nameWithOwner fullDatabaseId visibility isPrivate ",
                "number state createdAt",
            );
            let data = QueryData { fields: [("a0".into(), json!({
                "nameWithOwner":"acme/wallet","fullDatabaseId":42,"visibility":"PUBLIC","isPrivate":false,
                "pullRequest":{"number":2,"state":state,"createdAt":"2026-01-01T00:00:00Z"}
            }))].into_iter().collect(), errors: vec![] };
            let floor = reader.generation().await.unwrap();
            reader
                .received(reader.tick(), None, &[field], &data)
                .expect("terminal numbered projection")
                .await
                .unwrap()
                .unwrap();
            assert!(
                db.dashboard()
                    .denied_since(tenant, "u1", floor)
                    .await
                    .unwrap()
                    .contains("github:42#2")
            );
        }
    }

    #[tokio::test]
    async fn signed_denials_follow_the_credential_across_memberships() {
        let db = Db::in_memory().await.unwrap();
        let tenant = db::repo::DEFAULT_TENANT;
        db::repo::analyses::testing::seed_tenant(&db, "second")
            .await
            .unwrap();
        for (membership, user, id) in [
            (tenant, "alice", 7),
            ("second", "alice", 7),
            ("second", "bob", 8),
        ] {
            db::repo::tenants::testing::allow_login(&db, membership, user, id)
                .await
                .unwrap();
            db.users()
                .upsert_member(
                    membership,
                    user,
                    &db::repo::users::GithubProfile {
                        github_id: id,
                        login: user.into(),
                        name: None,
                        avatar_url: None,
                    },
                    contracts::time::Timestamp::now(),
                )
                .await
                .unwrap();
        }
        let target = ItemRef::new("acme", "wallet", 2).unwrap();
        let reader = ReaderAccess::new(
            db.clone(),
            tenant,
            "alice",
            [(
                ItemRef::new("acme", "unrelated", 1).unwrap(),
                Some(99),
                Some("PRIVATE"),
            )]
            .into_iter(),
            [(target.clone(), 42)].into_iter(),
        );
        let sibling = ItemRef::new("acme", "wallet", 3).unwrap();
        let other_reader = ReaderAccess::new(
            db.clone(),
            "second",
            "alice",
            [(sibling.clone(), Some(42), Some("PRIVATE"))].into_iter(),
            std::iter::empty(),
        );
        let sibling_key = sibling.pr_key().unwrap();
        let (binding, _) = other_reader.scan_evidence(&sibling, &sibling_key);
        let repository = binding.unwrap().repository_id;
        let observe = |value| {
            let field = Field::pull_with_parent(
                &target.repo,
                target.number,
                "nameWithOwner fullDatabaseId visibility isPrivate ",
                "number",
            );
            let data = QueryData {
                fields: [("a0".into(), value)].into_iter().collect(),
                errors: vec![],
            };
            reader.received(reader.tick(), None, &[field], &data)
        };
        assert!(observe(json!({})).is_none());
        assert!(observe(json!({"nameWithOwner":"acme/wallet","fullDatabaseId":88,"visibility":"PRIVATE","isPrivate":true,"pullRequest":null})).is_none());
        for (value, marker) in [
            (json!({"pullRequest":null}), PrivateSource::Pull(42, 2)),
            (Value::Null, PrivateSource::Repository(42)),
        ] {
            let floor = reader.generation().await.unwrap();
            observe(value)
                .expect("signed denial")
                .await
                .unwrap()
                .unwrap();
            let markers = db
                .dashboard()
                .denied_since("second", "alice", floor)
                .await
                .unwrap();
            assert_eq!(markers, [marker.marker()].into());
            let mut required = db::repo::dashboard::GithubProofFloors::default();
            required.require(
                floor,
                [
                    sibling_key.to_string(),
                    PrivateSource::Repository(repository).marker(),
                    PrivateSource::Pull(repository, sibling.number).marker(),
                ],
            );
            let revoked = db
                .dashboard()
                .github_denial_versions(&other_reader.user, &required)
                .await
                .unwrap();
            assert_eq!(!revoked.is_empty(), marker == PrivateSource::Repository(42));
            assert!(
                db.dashboard()
                    .denied_since("second", "bob", floor)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[test]
    fn complete_q2_repository_transition_fences_unqueried_old_siblings() {
        for (id, name, class, private, signed, changes) in [
            (88, "Acme/Wallet", "PRIVATE", true, None, true),
            (42, "Acme/Wallet", "INTERNAL", false, Some(42), true),
            (42, "Acme/Wallet", "INTERNAL", true, Some(42), true),
            (42, "Acme/Renamed", "PRIVATE", true, Some(42), true),
            (42, "Acme/Renamed", "PRIVATE", true, None, true),
            (42, "Acme/Renamed", "PUBLIC", false, None, true),
            (77, "Acme/Unrelated", "PRIVATE", true, None, false),
            (42, "Acme/Wallet", "PRIVATE", true, None, false),
            (88, "Acme/Wallet", "PRIVATE", true, Some(42), false),
            (88, "Acme/Wallet", "PRIVATE", true, Some(88), true),
            (88, "Acme/Unrelated", "PRIVATE", true, Some(88), false),
        ] {
            let a = ItemRef::parse("Acme/Wallet", 1).unwrap();
            let b = ItemRef::parse("Acme/Wallet", 2).unwrap();
            let other = ItemRef::parse("Acme/Distinct", 1).unwrap();
            let mut bindings = Bindings::default();
            bindings.bind(&a, 42, Some("PRIVATE"), None);
            bindings.bind(&b, 42, Some("PRIVATE"), None);
            bindings.bind(&other, 99, Some("PRIVATE"), None);
            let lookup = if name == "Acme/Unrelated" {
                b.clone()
            } else {
                ItemRef::parse(name, 2).unwrap()
            };
            if let Some(signed) = signed {
                bindings
                    .signed
                    .insert((repo_name(&lookup.repo).to_ascii_lowercase(), 2), signed);
            }
            let data = json!({"pullRequest":{"number":2,"baseRepository":{"nameWithOwner":name,
                "fullDatabaseId":id,"visibility":class,"isPrivate":private}}});
            let mut receipt = Receipt::default();
            bindings.observe(
                (1, Some(12), 2),
                &lookup.repo,
                Some(2),
                &data,
                Evidence::Complete,
                &mut receipt,
            );
            assert_eq!(
                receipt.denied.contains("github:42"),
                changes,
                "{id} {name} {class}"
            );

            assert!(!receipt.denied.contains("github:99"));
            if !changes {
                assert!(receipt.denied.is_empty());
            }
            if class == "PRIVATE" && changes {
                receipt.denied.clear();
                bindings.observe(
                    (4, Some(13), 5),
                    &lookup.repo,
                    Some(2),
                    &data,
                    Evidence::Complete,
                    &mut receipt,
                );
                assert!(receipt.denied.is_empty(), "fresh authenticated binding");
                assert_eq!(
                    bindings.pulls[&lookup.pr_key().unwrap()].q2_generation,
                    Some(13)
                );
            }
        }
    }

    #[test]
    fn partial_privacy_observation_preserves_an_internal_identity() {
        let item = ItemRef::new("Acme", "Wallet", 100).unwrap();
        for (class, visibility, private, changes) in [
            ("INTERNAL", None, false, false),
            ("INTERNAL", None, true, false),
            ("INTERNAL", Some("INTERNAL"), false, false),
            ("INTERNAL", Some("INTERNAL"), true, false),
            ("PUBLIC", None, true, true),
            ("PRIVATE", None, false, true),
        ] {
            let mut bindings = Bindings::default();
            bindings.bind(&item, 42, Some(class), None);
            let mut receipt = Receipt::default();
            bindings.observe(
                (1, None, 2),
                &item.repo,
                None,
                &json!({"id":"node", "nameWithOwner":"Acme/Wallet", "visibility":visibility, "isPrivate":private}),
                Evidence::Complete,
                &mut receipt,
            );
            assert_eq!(
                receipt
                    .denied
                    .contains(&PrivateSource::Repository(42).marker()),
                changes,
                "{class} {visibility:?} {private}"
            );
        }
    }

    #[test]
    fn unresolved_repo_observation_only_intersects_q2_already_in_flight() {
        let item = ItemRef::new("Acme", "Wallet", 100).unwrap();
        let data = json!({"pullRequest":{"number":100,"baseRepository":{
            "nameWithOwner":"Acme/Wallet","fullDatabaseId":42,"visibility":"PRIVATE","isPrivate":true}}});
        for (start, overlaps) in [(1, true), (3, false)] {
            let mut bindings = Bindings::default();
            let mut receipt = Receipt::default();
            bindings.observe(
                (0, None, 2),
                &item.repo,
                None,
                &Value::Null,
                Evidence::Denied(Boundary::Repository),
                &mut receipt,
            );
            assert!(receipt.denied.is_empty());
            bindings.observe(
                (start, Some(12), 4),
                &item.repo,
                Some(item.number),
                &data,
                Evidence::Complete,
                &mut receipt,
            );
            assert_eq!(
                receipt
                    .denied
                    .contains(&PrivateSource::Repository(42).marker()),
                overlaps
            );
            assert_eq!(
                bindings.pulls[&item.pr_key().unwrap()].q2_generation,
                Some(12)
            );
        }
    }
}

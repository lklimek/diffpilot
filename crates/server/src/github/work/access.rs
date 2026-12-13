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
    received: tokio::time::Instant,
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
    names: BTreeMap<String, i64>,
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
            self.names.insert(name, id);
            self.keys
                .entry(id)
                .or_default()
                .entry(item.number)
                .or_default()
                .insert(key);
        }
    }

    fn deny(&self, id: i64, number: Option<u32>, out: &mut BTreeSet<String>) {
        let Some(prs) = self.keys.get(&id) else {
            return;
        };
        if let Some(n) = number {
            if let Some(keys) = prs.get(&n) {
                out.insert(PrivateSource::Pull(id, n).marker());
                out.extend(keys.iter().map(|key| key.as_str().to_owned()));
            }
        } else {
            out.insert(PrivateSource::Repository(id).marker());
            out.extend(prs.values().flatten().map(|key| key.as_str().to_owned()));
        }
    }
    fn terminal_pull(
        &mut self,
        repo: &RepoRef,
        number: Option<u32>,
        details: bool,
        value: &Value,
        response: (&QueryData, &str, u64),
        denied: &mut BTreeSet<String>,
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
        let Some(visibility) = parent.visibility_for(repo) else {
            return;
        };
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
                if visibility != "PUBLIC"
                    && self.keys.get(&id).is_some_and(|prs| prs.contains_key(&n))
                {
                    denied.insert(PrivateSource::Pull(id, n).marker());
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

    fn record_identity(
        &mut self,
        previous: Option<i64>,
        (id, canonical, class): (i64, String, &'static str),
        denied: &mut BTreeSet<String>,
    ) {
        if let Some(old) = previous.filter(|old| *old != id && self.keys.contains_key(old)) {
            denied.insert(PrivateSource::Repository(old).marker());
        }
        self.names.insert(canonical.clone(), id);
        if let Some(known) = self.identities.get_mut(&id) {
            if known.0 != canonical || known.1.is_some_and(|previous| previous != class) {
                denied.insert(PrivateSource::Repository(id).marker());
            }
            *known = (canonical, Some(class));
        }
    }

    fn owner_repositories(
        &mut self,
        data: &QueryData,
        alias: &str,
        value: &Value,
        denied: &mut BTreeSet<String>,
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
                let previous = self.names.get(&identity.1).copied();
                self.record_identity(previous, identity, denied);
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
        denied: &mut BTreeSet<String>,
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
            .or_else(|| self.names.get(&name).copied());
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
            self.record_identity(expected, (id, canonical, class), denied);
        } else if evidence == Evidence::Complete
            && floor.is_none()
            && value.get("id").is_some_and(|id| !id.is_null())
            && signed.is_none()
            && let Some((old, (_, Some(class)))) =
                expected.and_then(|id| self.identities.get(&id).map(|identity| (id, identity)))
            && value
                .get("isPrivate")
                .and_then(Value::as_bool)
                .is_some_and(|private| private != matches!(*class, "PRIVATE" | "INTERNAL"))
        {
            denied.insert(PrivateSource::Repository(old).marker());
        }
        if let Evidence::Denied(which) = evidence {
            let denied_number = if which == Boundary::Repository {
                None
            } else {
                number
            };
            let bound = expected.filter(|id| {
                self.keys
                    .get(id)
                    .is_some_and(|prs| denied_number.is_none_or(|n| prs.contains_key(&n)))
            });
            if let Some(id) = bound {
                self.deny(id, denied_number, denied);
            }
            if signed.is_none() {
                self.denials.insert(
                    (name, denied_number),
                    NamedDenial {
                        at,
                        received: tokio::time::Instant::now(),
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
                self.deny(id, which, denied);
            }
        }
    }
}

#[derive(Debug, Default)]
struct Observers {
    readers: Vec<Weak<Mutex<Bindings>>>,
    // A scan can load its snapshot before a click, then attach its observer afterwards.
    targets: BTreeMap<ItemKey, (i64, tokio::time::Instant)>,
}

/// In-flight observations and paid target identities scoped to the same reader.
#[derive(Debug, Default)]
pub(crate) struct SourceObservers(Mutex<BTreeMap<(String, String), Observers>>);

impl SourceObservers {
    pub fn track(&self, reader: ReaderAccess) -> ReaderAccess {
        let now = tokio::time::Instant::now();
        let mut scopes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        scopes.retain(|_, scope| {
            scope.readers.retain(|r| r.strong_count() > 0);
            scope.targets.retain(|_, (_, expiry)| *expiry > now);
            !scope.readers.is_empty() || !scope.targets.is_empty()
        });
        let peers = scopes
            .entry((reader.tenant.clone(), reader.user.clone()))
            .or_default();
        let mut bindings = reader
            .bindings
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for (key, (id, _)) in &peers.targets {
            if !bindings.pulls.contains_key(key)
                && let ItemTarget::PullRequest { repo, number } = key.target()
            {
                bindings.bind(&ItemRef { repo, number }, *id, None, None);
            }
        }
        drop(bindings);
        peers.readers.push(Arc::downgrade(&reader.bindings));
        reader
    }

    /// Install denial-only bindings without advancing a scan's Q2 generation. A negative received
    /// after the proving read started must also fence that read if its binding arrived second.
    pub fn learn<'a>(
        &self,
        tenant: &str,
        user: &str,
        started: tokio::time::Instant,
        expiry: tokio::time::Instant,
        verified: impl Iterator<Item = (&'a ItemKey, i64)>,
    ) -> BTreeSet<String> {
        let mut scopes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let peers = scopes
            .entry((tenant.to_owned(), user.to_owned()))
            .or_default();
        let readers: Vec<_> = peers.readers.iter().filter_map(Weak::upgrade).collect();
        let mut denied = BTreeSet::new();
        for (key, id) in verified {
            let ItemTarget::PullRequest { repo, number } = key.target() else {
                continue;
            };
            let item = ItemRef { repo, number };
            let name = repo_name(&item.repo).to_ascii_lowercase();
            peers.targets.insert(key.clone(), (id, expiry));
            for reader in &readers {
                let mut bindings = reader.lock().unwrap_or_else(PoisonError::into_inner);
                if bindings
                    .pulls
                    .get(key)
                    .is_none_or(|b| b.repository_id != id)
                {
                    bindings.bind(&item, id, None, None);
                }
                for n in [None, Some(number)] {
                    if let Some(d) = bindings.denials.get_mut(&(name.clone(), n))
                        && d.needs_binding
                        && d.received >= started
                    {
                        d.needs_binding = false;
                        bindings.deny(id, n, &mut denied);
                    }
                }
            }
        }
        denied
    }
}

/// One authenticated reader and its original/signed repository bindings. Each response records its
/// definitive observations before any aggregate, retry, pagination or rendering decision.
pub(crate) struct ReaderAccess {
    db: Db,
    tenant: String,
    user: String,
    sequence: AtomicU64,
    bindings: Arc<Mutex<Bindings>>,
}
impl ReaderAccess {
    pub fn new(
        db: Db,
        tenant: &str,
        user: &str,
        tracked: impl Iterator<Item = (ItemRef, i64, Option<&'static str>)>,
        signed: impl Iterator<Item = (ItemRef, i64)>,
    ) -> Self {
        let mut bindings = Bindings::default();
        for (pr, id, class) in tracked.filter(|(_, id, _)| *id > 0) {
            bindings.bind(&pr, id, class, None);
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
            sequence: AtomicU64::new(0),
            bindings: Arc::new(Mutex::new(bindings)),
        }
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
            .or_else(|| bindings.names.get(&name).copied());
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
        let mut denied = BTreeSet::new();
        {
            let at = self.tick();
            let mut bindings = self.bindings.lock().unwrap_or_else(PoisonError::into_inner);
            for (field, alias) in fields.iter().zip(aliases) {
                let Some(value) = data.fields.get(&alias) else {
                    continue;
                };
                let Some((repo, number)) = &field.target else {
                    if field.projection == Projection::OwnerRepositories {
                        bindings.owner_repositories(data, &alias, value, &mut denied);
                    }
                    continue;
                };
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
                if !parent_failed && (field.projection == Projection::History || details) {
                    bindings.terminal_pull(
                        repo,
                        *number,
                        details,
                        value,
                        (data, &alias, at),
                        &mut denied,
                    );
                }
                bindings.observe(
                    (start, floor, at),
                    repo,
                    *number,
                    if parent_failed { &Value::Null } else { value },
                    evidence,
                    &mut denied,
                );
            }
        }
        (!denied.is_empty()).then(|| {
            self.db
                .queue_source_denials(&self.tenant, &self.user, denied)
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Boundary {
    Repository,
    Pull,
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
        let Some(value) = value.filter(|_| scoped) else {
            return Evidence::Partial;
        };
        let pull_absent = pull && value.get("pullRequest") == Some(&Value::Null);
        let mut boundary = None;
        for error in self.errors.iter().filter(|e| e.field() == alias) {
            // A failed selected repository scalar cannot have nulled its sibling pullRequest.
            if pull_absent
                && let [_, field] = error.path()
                && field.as_str().is_some_and(|f| {
                    REPOSITORY_IDENTITY_FIELDS.contains(&f) && value.get(f).is_some()
                })
            {
                continue;
            }
            if !error.denies_pull() {
                return Evidence::Partial;
            }
            let current = if error.path().len() == 1 && value.is_null() {
                Boundary::Repository
            } else if pull && error.path().len() == 2 && (value.is_null() || pull_absent) {
                Boundary::Pull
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
            None if pull_absent => Evidence::Denied(Boundary::Pull),
            None => Evidence::Complete,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn complete_q2_repository_transition_fences_unqueried_old_siblings() {
        for (id, name, class, signed, changes) in [
            (88, "Acme/Wallet", "PRIVATE", None, true),
            (42, "Acme/Wallet", "INTERNAL", Some(42), true),
            (42, "Acme/Renamed", "PRIVATE", Some(42), true),
            (42, "Acme/Renamed", "PRIVATE", None, true),
            (42, "Acme/Renamed", "PUBLIC", None, true),
            (77, "Acme/Unrelated", "PRIVATE", None, false),
            (42, "Acme/Wallet", "PRIVATE", None, false),
            (88, "Acme/Wallet", "PRIVATE", Some(42), false),
            (88, "Acme/Wallet", "PRIVATE", Some(88), false),
        ] {
            let a = ItemRef::parse("Acme/Wallet", 1).unwrap();
            let b = ItemRef::parse("Acme/Wallet", 2).unwrap();
            let other = ItemRef::parse("Acme/Distinct", 1).unwrap();
            let mut bindings = Bindings::default();
            bindings.bind(&a, 42, Some("PRIVATE"), None);
            bindings.bind(&b, 42, Some("PRIVATE"), None);
            bindings.bind(&other, 99, Some("PRIVATE"), None);
            let lookup = ItemRef::parse(name, 2).unwrap();
            if let Some(signed) = signed {
                bindings
                    .signed
                    .insert((name.to_ascii_lowercase(), 2), signed);
            }
            let data = json!({"pullRequest":{"number":2,"baseRepository":{"nameWithOwner":name,
                "fullDatabaseId":id,"visibility":class,"isPrivate":class=="PRIVATE"}}});
            let mut denied = BTreeSet::new();
            bindings.observe(
                (1, Some(12), 2),
                &lookup.repo,
                Some(2),
                &data,
                Evidence::Complete,
                &mut denied,
            );
            assert_eq!(denied.contains("github:42"), changes, "{id} {name} {class}");

            assert!(!denied.contains("github:99"));
            if !changes {
                assert!(denied.is_empty());
            }
            if class == "PRIVATE" && changes {
                denied.clear();
                bindings.observe(
                    (4, Some(13), 5),
                    &lookup.repo,
                    Some(2),
                    &data,
                    Evidence::Complete,
                    &mut denied,
                );
                assert!(denied.is_empty(), "fresh authenticated binding");
                assert_eq!(
                    bindings.pulls[&lookup.pr_key().unwrap()].q2_generation,
                    Some(13)
                );
            }
        }
    }

    #[test]
    fn unresolved_repo_observation_only_intersects_q2_already_in_flight() {
        let item = ItemRef::new("Acme", "Wallet", 100).unwrap();
        let data = json!({"pullRequest":{"number":100,"baseRepository":{
            "nameWithOwner":"Acme/Wallet","fullDatabaseId":42,"visibility":"PRIVATE","isPrivate":true}}});
        for (start, overlaps) in [(1, true), (3, false)] {
            let mut bindings = Bindings::default();
            let mut denied = BTreeSet::new();
            bindings.observe(
                (0, None, 2),
                &item.repo,
                None,
                &Value::Null,
                Evidence::Denied(Boundary::Repository),
                &mut denied,
            );
            assert!(denied.is_empty());
            bindings.observe(
                (start, Some(12), 4),
                &item.repo,
                Some(item.number),
                &data,
                Evidence::Complete,
                &mut denied,
            );
            assert_eq!(
                denied.contains(&PrivateSource::Repository(42).marker()),
                overlaps
            );
            assert_eq!(
                bindings.pulls[&item.pr_key().unwrap()].q2_generation,
                Some(12)
            );
        }
    }
}

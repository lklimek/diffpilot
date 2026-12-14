//! Neutral assessments for PRs already visible in a user's GitHub-backed snapshot.
use super::{
    input::{self, Candidate, Source},
    prompt,
    store::Body,
};
use crate::{
    dashboard::{
        refresh::{self, Scope},
        snapshot::{Snapshot, StoredPr},
    },
    state::AppState,
};
use contracts::{
    agent::judge_work::JudgeItem, api::dashboard::ItemKey, common::LlmLanguage,
    job::spec::ModelChoice, time::Timestamp,
};
use db::{
    error::DbError,
    repo::dashboard::{
        GithubProofFloors, PrivateProof, PublicObservations, PublicProof, PublicSource,
        Publication, SharedPrAssessment, StoredJudgement, TargetProof, TodoSource,
    },
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

#[derive(Clone, Debug)]
pub(super) struct Neutral {
    pub item: JudgeItem,
    pub family: String,
    pub variant: String,
    pub model: ModelChoice,
    node_id: Option<String>,
    pub repository_id: Option<i64>,
    pub confirmed_public: bool,
    private_repository: Option<i64>,
    pub(super) public_source: Option<PublicSource>,
}

#[cfg(test)]
thread_local! {
    pub(super) static DIGEST_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn digest(item: &JudgeItem, node: Option<&str>) -> Result<[u8; 32], serde_json::Error> {
    #[cfg(test)]
    DIGEST_CALLS.set(DIGEST_CALLS.get() + 1);
    Ok(Sha256::digest(serde_json::to_vec(&(node, item))?).into())
}

impl Neutral {
    fn new(
        pr: &StoredPr,
        item: JudgeItem,
        model: &ModelChoice,
        language: LlmLanguage,
        profile: &str,
    ) -> Result<Self, DbError> {
        let node_id = pr.node_id.as_deref().filter(|id| !id.is_empty());
        let repository_id = pr
            .repository_id
            .or(pr.internal_repository_id)
            .or(pr.partial_repository_id)
            .filter(|id| *id > 0);
        let public_repository = pr
            .repository_id
            .filter(|id| *id > 0 && node_id.is_some() && pr.confirmed_public && !pr.private);
        let confirmed_public = public_repository.is_some()
            && (item.facts.release_context.is_none()
                || pr.facts.milestone_context.public_repository_id == public_repository);
        let private_repository = pr.repository_id.filter(|id| {
            *id > 0
                && node_id.is_some()
                && pr.private
                && !pr.confirmed_public
                && item.facts.release_context.is_none()
        });
        let digest = digest(&item, node_id)?;
        let facts = hex::encode(digest);
        // Do not accept assessments from before public-only publication or across a visibility change.
        let visibility = if confirmed_public {
            "public-v4".to_owned()
        } else if let Some(id) = private_repository {
            format!("private-v1-{id}")
        } else {
            "local".to_owned()
        };
        let family = format!(
            "{visibility}-{profile}-{}.{facts}",
            repository_id.unwrap_or(0)
        );
        let variant = hex::encode(Sha256::digest(serde_json::to_vec(&(&family, language))?));
        Ok(Self {
            item,
            family,
            variant,
            model: model.clone(),
            node_id: node_id.map(str::to_owned),
            repository_id,
            confirmed_public,
            private_repository,
            public_source: public_repository.map(|repository| PublicSource {
                repository,
                facts: digest,
            }),
        })
    }

    pub fn identity(&self, verified_repository: Option<i64>) -> Option<super::store::PullIdentity> {
        Some(super::store::PullIdentity {
            node_id: self.node_id.clone()?,
            repository_id: self.repository_id.or(verified_repository)?,
        })
    }

    pub fn matches_identity(&self, row: &StoredJudgement, verified: Option<i64>) -> bool {
        let target = &row.body["pull_identity"];
        self.node_id
            .as_deref()
            .is_some_and(|node| target["node_id"].as_str() == Some(node))
            && self
                .repository_id
                .or(verified)
                .is_some_and(|id| target["repository_id"].as_i64() == Some(id))
    }

    pub fn can_renew(&self, row: &StoredJudgement, proof: &TargetProof) -> bool {
        row.job_id.is_some()
            && self.matches_identity(row, Some(proof.repository_id))
            && stored_fact_digest(row) == Some(proof.facts.as_str())
    }

    /// Legacy neutral keys did not store facts independently of the model/profile.
    pub fn facts_changed(&self, record: &StoredJudgement) -> bool {
        stored_fact_digest(record).is_some_and(|old| old != fact_digest(&self.family))
    }

    pub fn lookup_key(&self) -> (&ItemKey, &str) {
        (&self.item.key, &self.family)
    }

    pub fn is_private(&self) -> bool {
        self.private_repository.is_some()
    }

    pub fn reader_catalogue(&self) -> bool {
        !self.confirmed_public
            && self.public_source.is_some()
            && self.item.facts.release_context.is_some()
    }

    pub fn compatible(&self, record: &StoredJudgement) -> bool {
        record
            .input_fingerprint
            .split_once(':')
            .is_some_and(|(family, _)| family == self.family)
    }

    pub fn fingerprint(&self) -> String {
        format!("{}:{}", self.family, self.variant)
    }
}

pub(super) fn prepare(
    candidates: &mut [Candidate<'_>],
    model: &ModelChoice,
    language: LlmLanguage,
) -> Result<(), DbError> {
    let mut profile = Sha256::new();
    profile.update(b"neutral-pr-public-provenance-v3\0");
    profile.update(super::JUDGE_INPUT_VERSION.to_le_bytes());
    profile.update(super::JUDGE_PROMPT_VERSION.to_le_bytes());
    profile.update(prompt::NEUTRAL_INSTRUCTIONS.as_bytes());
    profile.update(prompt::PUBLIC_CONTEXT.as_bytes());
    for output_language in [LlmLanguage::En, LlmLanguage::Pl, LlmLanguage::Ru] {
        let rendered = prompt::instructions(output_language).map_err(|_| DbError::Corrupt {
            column: "judge_prompt",
        })?;
        profile.update(serde_json::to_vec(&rendered)?);
    }
    // The drift guard compares this artifact with the strict schema sent to the model.
    profile.update(include_bytes!(
        "../../../../../schemas/agent/judge_work.schema.json"
    ));
    profile.update(serde_json::to_vec(model)?);
    let profile = hex::encode(profile.finalize());
    for c in candidates {
        if let Source::Pr(pr) = c.source {
            c.neutral = Some(Neutral::new(
                pr,
                input::neutral_pr(pr, &c.item.key, c.item.facts.release_context.clone()),
                model,
                language,
                &profile,
            )?);
        }
    }
    Ok(())
}

/// Per-reader imports have no job. Keep only the same proven visibility/identity boundary,
/// rejecting pre-provenance public sibling results. A payer's job follows the same immutable target.
pub(super) fn usable_record_at(
    candidate: &Candidate<'_>,
    record: &StoredJudgement,
    verified_repository: Option<i64>,
) -> bool {
    if matches!(candidate.source, Source::Issue(_)) {
        // Pre-upgrade personal results have no independently verifiable target identity.
        return candidate
            .fingerprint
            .split_once('.')
            .is_some_and(|(identity, _)| {
                record
                    .input_fingerprint
                    .split_once('.')
                    .is_some_and(|(old, _)| old == identity)
            });
    }
    if candidate
        .neutral
        .as_ref()
        .is_some_and(|n| !n.matches_identity(record, verified_repository))
    {
        return false;
    }
    record.job_id.is_some()
        || !record.input_fingerprint.contains(':')
        || record.input_fingerprint.starts_with("local-")
        || (record.input_fingerprint.starts_with("private-v1-")
            && candidate
                .neutral
                .as_ref()
                .and_then(|n| n.private_repository)
                .is_some_and(|id| {
                    record
                        .input_fingerprint
                        .starts_with(&format!("private-v1-{id}-"))
                }))
        || (record.input_fingerprint.starts_with("public-v4-")
            && candidate
                .neutral
                .as_ref()
                .is_some_and(|n| n.confirmed_public))
}

#[derive(Default)]
pub(super) struct InvalidImports {
    pub affected: HashSet<ItemKey>,
    pub import_deadlines: HashMap<ItemKey, Timestamp>,
    pub denied_targets: HashSet<ItemKey>,
    pub grants: HashMap<ItemKey, TargetProof>,
}

impl InvalidImports {
    pub fn verified_repository(&self, key: &ItemKey, now: Timestamp) -> Option<i64> {
        self.grants
            .get(key)
            .filter(|p| p.expires_at > now)
            .map(|p| p.repository_id)
    }
}

pub(super) fn public_observations(
    snapshot: &Snapshot,
    candidates: &[Candidate<'_>],
) -> PublicObservations {
    // Reuse only the exact snapshot row. A matching PR key alone cannot attest its contents.
    let prepared: HashMap<_, _> = candidates
        .iter()
        .filter_map(|candidate| {
            let Source::Pr(pr) = candidate.source else {
                return None;
            };
            let neutral = candidate.neutral.as_ref()?;
            Some((
                std::ptr::from_ref(pr),
                (
                    neutral.public_source?,
                    neutral.item.facts.release_context.is_some(),
                ),
            ))
        })
        .collect();
    let rules = super::ScoreRules::new(&snapshot.own_login, &snapshot.settings);
    snapshot
        .pull_requests
        .iter()
        .filter_map(|pr| {
            let key = pr.item_ref().pr_key()?;
            let proof = pr
                .repository_id
                .filter(|id| {
                    *id > 0 && pr.confirmed_public && !pr.private && !pr.auto_judge_blocked
                })
                .and_then(|repository| {
                    let (source, uses_catalogue) = match prepared.get(&std::ptr::from_ref(pr)) {
                        Some(&prepared) => prepared,
                        None => {
                            // Waiting PRs and snapshot-only callers have no prepared item.
                            let node = pr.node_id.as_deref().filter(|id| !id.is_empty())?;
                            let scored = crate::dashboard::score::score_pr(
                                &rules,
                                &pr.facts,
                                None,
                                snapshot.scanned_at,
                            )
                            .ok()?;
                            let release =
                                input::release_context(&scored, &pr.facts.milestone_context);
                            let uses_catalogue = release.is_some();
                            let facts =
                                digest(&input::neutral_pr(pr, &key, release), Some(node)).ok()?;
                            (PublicSource { repository, facts }, uses_catalogue)
                        }
                    };
                    let catalogue_generation = if uses_catalogue {
                        let (id, floor) = pr.facts.milestone_context.public_proof()?;
                        if id != repository {
                            return None;
                        }
                        Some(floor)
                    } else {
                        None
                    };
                    Some(PublicProof {
                        catalogue_generation,
                        source,
                        generation: snapshot.private_generation.unwrap_or(0),
                    })
                });
            Some((key, proof))
        })
        .collect()
}

pub(super) fn matches_public_sources(
    observed: &PublicObservations,
    sources: &BTreeMap<ItemKey, PublicProof>,
) -> bool {
    sources.iter().all(|(key, proof)| {
        observed.get(key).copied().flatten().is_some_and(|p| {
            p.source == proof.source
                && p.catalogue_generation.is_some() == proof.catalogue_generation.is_some()
        })
    })
}

/// Recheck persisted payer bindings and the original sources of shared reader copies.
pub(super) async fn invalid_imports(
    state: &AppState,
    scope: &Scope,
    candidates: &[Candidate<'_>],
    rows: &[StoredJudgement],
    observed: &PublicObservations,
    scan: Option<&PrivateAccess>,
) -> Result<InvalidImports, DbError> {
    let mut invalid = InvalidImports::default();
    let mut admissions = Vec::new();
    for row in rows
        .iter()
        .filter(|r| r.job_id.is_none() && r.input_fingerprint.starts_with("private-v1-"))
    {
        let admission = row
            .body
            .get("private_import")
            .and_then(|v| db::repo::dashboard::PrivateImport::deserialize(v).ok());
        if let Some(admission) = admission.filter(|a| {
            a.expires_at > state.dashboard.now()
                && a.publication > 0
                && a.generation >= 0
                && a.sources.len() <= super::MAX_ITEMS
                && a.sources.contains_key(&row.item_key)
        }) {
            invalid
                .import_deadlines
                .insert(row.item_key.clone(), admission.expires_at);
            admissions.push((&row.item_key, admission));
        } else {
            // An older private copy without its original siblings must be admitted again.
            invalid.affected.insert(row.item_key.clone());
        }
    }
    let mut public = Vec::new();
    for row in rows
        .iter()
        .filter(|r| r.job_id.is_none() && r.input_fingerprint.starts_with("public-v4-"))
    {
        let proof = row
            .body
            .get("public_import")
            .and_then(|v| BTreeMap::<ItemKey, PublicProof>::deserialize(v).ok());
        if let Some(proof) = proof.filter(|sources| {
            sources.len() <= super::MAX_ITEMS
                && sources.values().all(|proof| proof.valid_generations())
                && sources.contains_key(&row.item_key)
                && matches_public_sources(observed, sources)
        }) {
            public.push((&row.item_key, proof));
        } else {
            invalid.affected.insert(row.item_key.clone());
        }
    }
    let mut required = GithubProofFloors::default();
    for (_, admission) in &admissions {
        for (key, family) in &admission.sources {
            if let Some((_, markers)) = private_import_source(key, family) {
                required.require(admission.generation, markers);
            }
        }
    }
    for (_, sources) in &public {
        for (key, proof) in sources {
            for (floor, markers) in proof.marker_groups(key) {
                required.require(floor, markers);
            }
        }
    }
    let mut payer_access = None;
    for row in rows.iter().filter(|row| row.job_id.is_some()) {
        let Some(proof) = row
            .body
            .get("pull_proof")
            .and_then(|value| TargetProof::deserialize(value).ok())
            .filter(|proof| proof.expires_at > state.dashboard.now())
        else {
            continue;
        };
        let access = payer_access
            .get_or_insert_with(|| PrivateAccess::from_scan(candidates, None, 0, BTreeMap::new()));
        if !access.denied_targets.contains(&row.item_key)
            && access.current(&row.item_key, &proof, state.dashboard.now())
        {
            required.require(
                proof.generation,
                access.paid_markers(&row.item_key, Some(&proof)),
            );
            invalid.grants.insert(row.item_key.clone(), proof);
        }
    }
    if admissions.is_empty() && public.is_empty() && invalid.grants.is_empty() {
        return Ok(invalid);
    }
    let versions = state
        .db
        .dashboard()
        .github_denial_versions(&scope.user_id, &required)
        .await?;
    if let Some(access) = payer_access {
        invalid.grants.retain(|key, proof| {
            proof.expires_at > state.dashboard.now() && access.admitted(key, proof, &versions)
        });
    }
    for (key, sources) in public {
        for (source, proof) in sources {
            if proof.marker_groups(&source).any(|(floor, markers)| {
                markers
                    .iter()
                    .any(|m| versions.get(m).is_some_and(|g| *g > floor))
            }) {
                invalid.affected.insert(key.clone());
                if &source == key {
                    invalid.denied_targets.insert(key.clone());
                }
            }
        }
    }
    let current: HashMap<_, _> = candidates
        .iter()
        .filter_map(|c| {
            let n = c.neutral.as_ref()?;
            Some((&c.item.key, (n.private_repository?, n.family.as_str())))
        })
        .collect();
    for (target, admission) in admissions {
        for (key, family) in &admission.sources {
            let Some((id, markers)) = private_import_source(key, family) else {
                invalid.affected.insert(target.clone());
                continue;
            };
            let denied = markers
                .iter()
                .any(|k| versions.get(k).is_some_and(|g| *g > admission.generation));
            if denied && key == target {
                invalid.denied_targets.insert(target.clone());
            }
            let Some(&(current_id, actual)) = current.get(key) else {
                invalid.affected.insert(target.clone());
                continue;
            };
            let matches = id == current_id
                && family
                    .rsplit_once('.')
                    .zip(actual.rsplit_once('.'))
                    .is_some_and(|((_, old), (_, current))| old == current);
            if denied
                || !matches
                || scan.is_some_and(|a| a.observed(key, actual, state.dashboard.now()).is_none())
            {
                invalid.affected.insert(target.clone());
            }
        }
    }
    Ok(invalid)
}

/// The latest possible age of the reader's authenticated Q2 query when a private result is imported.
/// The committed watermark describes what was available before Q2, independently of validation time.
const PRIVATE_ACCESS_SECS: i64 = 10 * 60;

#[derive(Default)]
pub(super) struct PrivateAccess {
    pub public: PublicObservations,
    pub generation: i64,
    pub denied_targets: HashSet<ItemKey>,
    targets: HashMap<ItemKey, PaidTarget>,
    todos: HashMap<uuid::Uuid, (TodoSource, String)>,
    previous: HashMap<ItemKey, TargetProof>,
    versions: BTreeMap<String, i64>,
    sources: HashMap<ItemKey, (String, Timestamp, i64)>,
}

struct PaidTarget {
    catalogue: Option<super::CatalogueProof>,
    issue_generation: Option<i64>,
    family: String,
    binding: Option<i64>,
    visibility: Option<&'static str>,
    evidence: Evidence,
    expires_at: Option<Timestamp>,
}

#[derive(PartialEq)]
enum Evidence {
    Public,
    Catalogue,
    Reader,
    Unverified,
}

type Sources = BTreeMap<ItemKey, String>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivateAnswer {
    sources: Sources,
    answer: serde_json::Value,
}

fn source_markers(key: &ItemKey, id: i64, number: u32) -> [String; 3] {
    use db::repo::dashboard::PrivateSource;
    [
        key.as_str().to_owned(),
        PrivateSource::Repository(id).marker(),
        PrivateSource::Pull(id, number).marker(),
    ]
}

fn private_import_source(key: &ItemKey, family: &str) -> Option<(i64, [String; 4])> {
    let id = db::repo::dashboard::PrivateImport::repository_id(family)?;
    let contracts::api::dashboard::ItemTarget::PullRequest { number, .. } = key.target() else {
        return None;
    };
    let [item, repository, pull] = source_markers(key, id, number);
    Some((
        id,
        [
            item,
            repository,
            pull,
            db::repo::dashboard::PrivateSource::SignIn.marker(),
        ],
    ))
}

pub(in crate::dashboard) fn expires_at(at: Timestamp) -> Timestamp {
    Timestamp::from_second(at.as_second() + PRIVATE_ACCESS_SECS).unwrap_or(Timestamp::UNIX_EPOCH)
}

fn target_proof(
    repository_id: i64,
    visibility: &str,
    facts: String,
    generation: i64,
    at: Timestamp,
) -> TargetProof {
    TargetProof {
        visibility: Some(visibility.to_owned()),
        repository_id,
        facts,
        generation,
        expires_at: expires_at(at),
        local: true,
    }
}

fn stored_fact_digest(row: &StoredJudgement) -> Option<&str> {
    let (family, _) = row.input_fingerprint.split_once(':')?;
    family.rsplit_once('.').map(|(_, facts)| facts)
}

fn fact_digest(family: &str) -> &str {
    family.rsplit('.').next().unwrap_or_default()
}

impl PrivateAccess {
    pub fn from_scan(
        candidates: &[Candidate<'_>],
        window: Option<(Timestamp, Timestamp)>,
        generation: i64,
        versions: BTreeMap<String, i64>,
    ) -> Self {
        let mut access = Self {
            generation,
            ..Default::default()
        };
        let started = window.map(|(start, end)| start.min(end));
        for c in candidates {
            let key = &c.item.key;
            if let Source::Todo(todo) = c.source {
                access.todos.insert(
                    todo.facts.id,
                    (
                        TodoSource {
                            id: todo.facts.id,
                            project: todo.project.clone(),
                            change_key: todo.change_key.clone(),
                            generation: [
                                db::repo::dashboard::TODO_OPT_OUT,
                                &db::repo::dashboard::todo_project_marker(&todo.project),
                            ]
                            .into_iter()
                            .filter_map(|m| versions.get(m))
                            .copied()
                            .fold(generation, i64::max),
                        },
                        c.fingerprint.clone(),
                    ),
                );
                continue;
            }
            if let Source::Issue(issue) = c.source {
                let proof = issue.access.filter(|p| p.repository_id > 0);
                access.targets.insert(
                    key.clone(),
                    PaidTarget {
                        catalogue: super::CatalogueProof::for_item(c.source, &c.item),
                        issue_generation: proof.map(|p| p.generation),
                        family: c.fingerprint.clone(),
                        binding: proof.map(|p| p.repository_id),
                        visibility: None,
                        evidence: if proof.is_none() {
                            Evidence::Unverified
                        } else {
                            Evidence::Reader
                        },
                        expires_at: proof.map(|p| expires_at(p.observed_at)),
                    },
                );
                continue;
            }
            let Source::Pr(pr) = c.source else { continue };
            let Some(n) = &c.neutral else { continue };
            let facts = fact_digest(&n.family).to_owned();
            let id = pr.binding();
            // A PR-only reread can retain the catalogue without fetching its release data again.
            let at = if n.reader_catalogue() {
                pr.facts
                    .milestone_context
                    .reader_access
                    .map(|p| p.observed_at)
            } else {
                pr.private_observed_at.or(started)
            };
            let visibility = pr
                .confirmed_public
                .then_some("PUBLIC")
                .or_else(|| pr.binding_class());
            let bound_public = pr.bound_public();
            let evidence = if bound_public && n.confirmed_public {
                Evidence::Public
            } else if bound_public && n.reader_catalogue() {
                Evidence::Catalogue
            } else if (pr.confirmed_public && !bound_public)
                || at.is_none()
                || n.repository_id.is_none()
                || pr.binding_class().is_none()
                || (!pr.private && !pr.confirmed_public && pr.internal_repository_id.is_none())
            {
                Evidence::Unverified
            } else {
                Evidence::Reader
            };
            access.targets.insert(
                key.clone(),
                PaidTarget {
                    catalogue: super::CatalogueProof::for_item(c.source, &n.item),
                    issue_generation: None,
                    family: n.family.clone(),
                    binding: id,
                    visibility,
                    expires_at: at
                        .filter(|_| matches!(evidence, Evidence::Reader | Evidence::Catalogue))
                        .map(expires_at),
                    evidence,
                },
            );
            let blocked = pr.auto_judge_blocked
                || access
                    .paid_markers(key, None)
                    .iter()
                    .any(|k| versions.get(k).is_some_and(|v| *v > generation));
            if !blocked
                && access.requires_reader(key)
                && let Some(repository_id) = pr.repository_id.or(pr.internal_repository_id)
                && let Some(class) = pr.binding_class()
                && let Some(at) = pr.private_observed_at
            {
                access.previous.insert(
                    key.clone(),
                    target_proof(repository_id, class, facts, generation, at),
                );
            }
            if blocked {
                access.denied_targets.insert(key.clone());
            } else if let Some((started, scanned)) = window
                && n.is_private()
                && let Some(at) = pr
                    .private_observed_at
                    .filter(|at| started <= *at && *at <= scanned)
            {
                access.sources.insert(
                    key.clone(),
                    (n.family.clone(), at, pr.private_watermark.unwrap_or(0)),
                );
            }
        }
        access.renew_versions(versions);
        access
    }

    pub fn floor(&self, key: &ItemKey) -> i64 {
        self.targets
            .get(key)
            .and_then(|t| t.issue_generation)
            .unwrap_or(self.generation)
    }

    pub fn scan_expiry(&self, key: &ItemKey) -> Option<Timestamp> {
        self.targets.get(key)?.expires_at
    }

    pub fn catalogue_withheld(&self, key: &ItemKey, now: Timestamp) -> bool {
        self.targets.get(key).is_some_and(|target| {
            target.evidence == Evidence::Catalogue
                && (target.expires_at.is_none_or(|at| at <= now)
                    || self.denied_targets.contains(key))
        })
    }

    pub fn requires_reader(&self, key: &ItemKey) -> bool {
        self.targets
            .get(key)
            .is_some_and(|t| t.evidence != Evidence::Public)
    }

    pub fn unverified(&self, key: &ItemKey) -> bool {
        self.targets
            .get(key)
            .is_some_and(|t| t.evidence == Evidence::Unverified)
    }

    pub fn request_proof(&self, row: &StoredJudgement) -> Option<TargetProof> {
        row.rejudge_requested_at?;
        row.private_request()
            .filter(|p| p.visibility.is_some())
            .or_else(|| self.previous.get(&row.item_key).cloned())
    }

    pub fn current(&self, key: &ItemKey, proof: &TargetProof, now: Timestamp) -> bool {
        proof.expires_at > now && self.admitted(key, proof, &self.versions)
    }

    fn admitted(
        &self,
        key: &ItemKey,
        proof: &TargetProof,
        versions: &BTreeMap<String, i64>,
    ) -> bool {
        self.targets.get(key).is_some_and(|t| {
            proof.repository_id > 0
                && matches!(
                    proof.visibility.as_deref(),
                    Some("PUBLIC" | "PRIVATE" | "INTERNAL")
                )
                && t.visibility
                    .is_none_or(|v| Some(v) == proof.visibility.as_deref())
                && fact_digest(&t.family) == proof.facts
                && t.binding.is_none_or(|id| id == proof.repository_id)
        }) && self
            .paid_markers(key, Some(proof))
            .iter()
            .all(|m| versions.get(m).is_none_or(|v| *v <= proof.generation))
    }

    pub fn todo(&self, key: &ItemKey) -> Option<&TodoSource> {
        let contracts::api::dashboard::ItemTarget::Todo(id) = key.target() else {
            return None;
        };
        self.todos.get(&id).map(|(task, _)| task)
    }

    /// Before selection a new observation can arrive during lookup. Keep the original
    /// inputs and markers for matches() to verify, including any paid catalogue proof.
    pub fn renew_observation(&self, queued: &mut super::Queued, unpaid: bool) {
        use super::CatalogueProof::Public;
        let key = &queued.item.key;
        let Some(target) = self.targets.get(key) else {
            return;
        };
        if let Some(generation) = target.issue_generation
            && generation > queued.source.0
        {
            queued.source.0 = generation;
            queued.scan_expires_at = target.expires_at;
        }
        if unpaid
            && let (
                Some(Public { repository, floor }),
                Some(Public {
                    repository: current,
                    floor: renewed,
                }),
            ) = (queued.catalogue, target.catalogue)
            && repository == current
            && floor < renewed
        {
            queued.catalogue = target.catalogue;
        }
    }

    pub fn matches(&self, queued: &super::Queued) -> bool {
        let key = &queued.item.key;
        if !queued.todos.iter().all(|task| {
            self.todos
                .get(&task.id)
                .is_some_and(|(current, _)| current == task)
        }) {
            return false;
        }
        let Some(target) = self.targets.get(key) else {
            return matches!(key.target(), contracts::api::dashboard::ItemTarget::Todo(id)
                if self.todos.get(&id).is_some_and(|(_, fingerprint)| fingerprint == &queued.fingerprint));
        };
        let markers = self.paid_markers(key, None);
        // A webhook can advance the denial floor without changing the judged excerpt.
        queued.source.0 == self.floor(key)
            && queued.catalogue == target.catalogue
            && !queued.source.1.is_empty()
            && queued
                .neutral
                .as_ref()
                .map_or(queued.fingerprint.as_str(), |n| n.family.as_str())
                == target.family
            && queued.source.1.iter().all(|m| markers.contains(m))
    }

    pub fn still_public(&self, queued: &super::Queued) -> bool {
        let key = &queued.item.key;
        self.targets.get(key).is_some_and(|t| {
            t.evidence == Evidence::Public
                && queued
                    .neutral
                    .as_ref()
                    .is_some_and(|n| n.family == t.family)
        }) && queued.source.1 == self.paid_markers(key, None)
            && !self.denied_targets.contains(key)
    }

    pub fn paid_markers(&self, key: &ItemKey, proof: Option<&TargetProof>) -> Vec<String> {
        let Some(target) = self.targets.get(key) else {
            return Vec::new();
        };
        let mut keys = match (
            proof.map(|p| p.repository_id).or(target.binding),
            key.target(),
        ) {
            (Some(id), contracts::api::dashboard::ItemTarget::PullRequest { number, .. }) => {
                source_markers(key, id, number).into()
            }
            (Some(id), contracts::api::dashboard::ItemTarget::Issue { .. }) => {
                vec![
                    key.as_str().to_owned(),
                    db::repo::dashboard::PrivateSource::Repository(id).marker(),
                ]
            }
            _ => vec![key.as_str().to_owned()],
        };
        if target.evidence != Evidence::Public {
            keys.push(db::repo::dashboard::PrivateSource::SignIn.marker());
        }
        keys
    }

    pub fn renew_versions(&mut self, versions: BTreeMap<String, i64>) {
        self.denied_targets.extend(self.revoked(&versions));
        self.versions.extend(versions);
    }

    fn revoked(&self, denied: &BTreeMap<String, i64>) -> HashSet<ItemKey> {
        self.targets
            .keys()
            .filter(|key| {
                self.paid_markers(key, None)
                    .iter()
                    .any(|m| denied.get(m).is_some_and(|g| *g > self.floor(key)))
            })
            .cloned()
            .collect()
    }

    /// Local click candidates alone grant no access: watermark zero requires a new authenticated Q2.
    pub fn for_recheck(
        candidates: &[Candidate<'_>],
        now: Timestamp,
        generation: i64,
        versions: BTreeMap<String, i64>,
        pending: Option<(&ItemKey, &TargetProof)>,
    ) -> Self {
        let current = versions.values().copied().fold(generation, i64::max);
        let mut access = Self::from_scan(candidates, None, generation, versions);
        if let Some((key, proof)) = pending
            && access.current(key, proof, now)
            && access.previous.get(key).is_none_or(|old| {
                (proof.expires_at, proof.generation) > (old.expires_at, old.generation)
            })
        {
            access.previous.insert(key.clone(), proof.clone());
        }
        // Old target evidence keeps its snapshot floor; a required live manifest check starts at the current floor.
        access.generation = current;
        access.sources = candidates
            .iter()
            .filter_map(|c| {
                let n = c.neutral.as_ref().filter(|n| n.is_private())?;
                Some((c.item.key.clone(), (n.family.clone(), now, 0)))
            })
            .collect();
        access
    }

    fn observed(&self, key: &ItemKey, family: &str, now: Timestamp) -> Option<i64> {
        let (seen_family, at, watermark) = self.sources.get(key)?;
        (seen_family == family
            && *at <= now
            && now.as_second() - at.as_second() < PRIVATE_ACCESS_SECS)
            .then_some(*watermark)
    }

    pub fn can_lookup(&self, n: &Neutral, now: Timestamp) -> bool {
        n.confirmed_public || self.observed(&n.item.key, &n.family, now).is_some()
    }

    pub fn batch_sources(&self, pending: &[&super::Queued], now: Timestamp) -> Option<Sources> {
        let repo = pending.first()?.neutral.as_ref()?.private_repository?;
        let sources: Sources = pending
            .iter()
            .map(|q| {
                let n = q.neutral.as_ref()?;
                if n.private_repository != Some(repo) || q.item != n.item {
                    return None;
                }
                self.observed(&q.item.key, &n.family, now)?;
                Some((q.item.key.clone(), n.family.clone()))
            })
            .collect::<Option<_>>()?;
        (sources.len() == pending.len() && sources.len() <= super::MAX_ITEMS).then_some(sources)
    }

    pub fn covers(&self, sources: &Sources, now: Timestamp) -> bool {
        sources
            .iter()
            .all(|(key, family)| self.observed(key, family, now).is_some())
    }

    pub fn proof(&self, sources: &Sources, now: Timestamp) -> Option<PrivateProof> {
        if !self.covers(sources, now) {
            return None;
        }
        let first_view = sources.keys().map(|k| self.sources[k].1).min()?;
        Some(PrivateProof {
            generation: self.generation,
            expires_at: Timestamp::from_second(
                first_view.as_second().checked_add(PRIVATE_ACCESS_SECS)?,
            )?,
        })
    }

    /// The publication identity is immutable, but later evidence for a source applies to every
    /// eligible manifest, including versions already committed before the full scan.
    pub async fn open(
        &self,
        hits: &mut Answers,
        state: &AppState,
        scope: &Scope,
        snapshot: &Snapshot,
        language: LlmLanguage,
        languages_requested: &HashMap<ItemKey, String>,
    ) -> Result<InvalidImports, DbError> {
        let now = state.dashboard.now();
        let mut manifests = HashMap::new();
        let mut invalid = InvalidImports::default();
        let mut needed: BTreeSet<_> = languages_requested.keys().cloned().collect();
        for answers in hits.values_mut() {
            answers.retain_mut(|a| {
                if !is_private(a) {
                    return true;
                }
                let exact = languages_requested.get(&a.item_key);
                if exact.is_some_and(|variant| variant != &a.variant) {
                    return false;
                }
                let Ok(envelope) = serde_json::from_value::<PrivateAnswer>(a.body.take()) else {
                    return false;
                };
                if envelope.sources.get(&a.item_key) != Some(&a.family)
                    || envelope.sources.len() > super::MAX_ITEMS
                {
                    return false;
                }
                if !self.covers(&envelope.sources, now) {
                    if envelope
                        .sources
                        .keys()
                        .any(|key| self.denied_targets.contains(key))
                    {
                        invalid.affected.insert(a.item_key.clone());
                    }
                    return false;
                }
                let recheck = exact.is_some()
                    || envelope.sources.iter().any(|(key, family)| {
                        self.observed(key, family, now)
                            .is_none_or(|watermark| watermark < a.version.id)
                    });
                if recheck {
                    needed.extend(envelope.sources.keys().cloned());
                }
                a.version.proof = self.proof(&envelope.sources, now);
                manifests.insert(a.version.id, (envelope.sources, recheck));
                a.body = envelope.answer;
                true
            });
        }
        let started = now;
        if needed.is_empty() && invalid.affected.is_empty() {
            return Ok(invalid);
        }
        let dashboard = state.db.dashboard();
        let (tenant, user) = (&scope.tenant_id, &scope.user_id);
        let sources = &state.dashboard.readers().sources;
        let check = sources.checking(
            tenant,
            user,
            needed.iter().map(|key| {
                let identity = self
                    .targets
                    .get(key)
                    .and_then(|t| t.binding.zip(t.visibility));
                (key, identity)
            }),
        );
        let floor = dashboard.reader_generation(tenant, user).await?;
        let mut verified = HashMap::new();
        let read_started = tokio::time::Instant::now();
        let current =
            match refresh::reread::assessment_sources(state, scope, snapshot, &needed).await {
                Ok(current) => Some(current),
                Err(crate::github::work::WorkError::Observation(error)) => return Err(error),
                Err(error) if error.sign_in_required() => {
                    for answers in hits.values_mut() {
                        answers.retain(|a| {
                            if is_private(a) {
                                invalid.affected.insert(a.item_key.clone());
                                false
                            } else {
                                true
                            }
                        });
                    }
                    invalid.denied_targets.extend(needed);
                    return Ok(invalid);
                }
                Err(_) => None,
            };
        if let Some(current) = current {
            for c in super::runtime_candidates(state, &scope.user_id, &current, language).await? {
                if let Some(n) = c.neutral
                    && let Source::Pr(pr) = c.source
                    && let Some(id) = pr
                        .repository_id
                        .or(pr.internal_repository_id)
                        .filter(|id| *id > 0)
                    && let Some(visibility) = pr.binding_class()
                {
                    verified.insert(c.item.key, ((id, visibility), n.family));
                }
            }
        }
        let blocked = check.learn(
            read_started + std::time::Duration::from_secs(PRIVATE_ACCESS_SECS as u64),
            verified
                .iter()
                .filter(|(key, _)| self.targets.contains_key(*key))
                .map(|(key, (identity, _))| (key, *identity)),
        );
        verified.retain(|key, _| !blocked.contains(key));
        let now = state.dashboard.now();
        let denied = dashboard
            .denial_versions(tenant, user, self.generation.min(floor))
            .await?;
        let revoked = self.revoked(&denied);

        for answers in hits.values_mut() {
            answers.retain(|a| {
                let Some((sources, recheck)) = manifests.get(&a.version.id) else {
                    return true;
                };
                let allowed = self.covers(sources, now)
                    && sources.iter().all(|(key, family)| {
                        !blocked.contains(key)
                            && !revoked.contains(key)
                            && (!*recheck
                                || verified.get(key).is_some_and(|(_, seen)| seen == family))
                    });
                if !allowed {
                    invalid.affected.insert(a.item_key.clone());
                }
                allowed
            });
        }
        for key in invalid.affected.iter().chain(languages_requested.keys()) {
            if blocked.contains(key) {
                invalid.denied_targets.insert(key.clone());
                continue;
            }
            let live = verified.get(key).map(|((id, class), family)| {
                target_proof(*id, class, fact_digest(family).into(), floor, started)
            });
            let previous = self.previous.get(key).filter(|p| {
                live.as_ref().is_none_or(|q| {
                    p.repository_id == q.repository_id
                        && p.visibility == q.visibility
                        && p.facts == q.facts
                })
            });
            if let Some(p) = live
                .iter()
                .chain(previous)
                .filter(|p| self.admitted(key, p, &denied))
                .max_by_key(|p| (p.expires_at, p.generation))
            {
                invalid.grants.insert(key.clone(), p.clone());
            } else {
                invalid.denied_targets.insert(key.clone());
            }
        }
        invalid.denied_targets.extend(revoked);
        Ok(invalid)
    }
}

pub(super) fn is_private(answer: &SharedPrAssessment) -> bool {
    answer.family.starts_with("private-v1-")
}

pub(super) fn private_body(
    sources: &Sources,
    answer: &serde_json::Value,
) -> Result<serde_json::Value, serde_json::Error> {
    serde_json::to_value(PrivateAnswer {
        sources: sources.clone(),
        answer: answer.clone(),
    })
}

pub(super) type Answers = HashMap<ItemKey, Vec<SharedPrAssessment>>;

pub(super) async fn lookup(
    db: &db::repo::Db,
    scope: &Scope,
    keys: &[(&ItemKey, &str)],
    observed: &PublicObservations,
) -> Result<Answers, DbError> {
    let mut result = Answers::new();
    for answer in db
        .dashboard()
        .shared_pr_assessments(&scope.tenant_id, &scope.user_id, keys, observed)
        .await?
    {
        result
            .entry(answer.item_key.clone())
            .or_default()
            .push(answer);
    }
    Ok(result)
}

pub(super) fn projection(
    neutral: &Neutral,
    answers: &[SharedPrAssessment],
    exact_only: bool,
    at: Timestamp,
) -> Result<Option<StoredJudgement>, DbError> {
    Ok(versioned_projection(neutral, answers, exact_only, at)?.map(|(_, record)| record))
}

pub(super) fn versioned_projection(
    neutral: &Neutral,
    answers: &[SharedPrAssessment],
    exact_only: bool,
    at: Timestamp,
) -> Result<Option<(Publication, StoredJudgement)>, DbError> {
    let exact = answers.iter().find(|a| a.variant == neutral.variant);
    let Some(answer) = exact.or_else(|| (!exact_only).then(|| answers.first()).flatten()) else {
        return Ok(None);
    };
    let mut body: Body = serde_json::from_value(answer.body.clone())?;
    if !neutral
        .identity(None)
        .is_some_and(|id| body.pull_identity.as_ref() == Some(&id))
    {
        return Ok(None);
    }
    if exact.is_none() {
        for part in &mut body.parts {
            part.basis.clear();
        }
        body.eligibility = None;
        body.also_keys.clear();
        body.alarm = None;
        body.why.clear();
        body.next.clear();
    }
    Ok(Some((
        answer.version.clone(),
        StoredJudgement {
            item_key: answer.item_key.clone(),
            input_fingerprint: if exact.is_some() {
                neutral.fingerprint()
            } else {
                format!("{}:provisional", neutral.family)
            },
            input_version: super::JUDGE_INPUT_VERSION,
            prompt_version: super::JUDGE_PROMPT_VERSION,
            body: serde_json::to_value(body)?,
            refresh_id: None,
            job_id: None,
            model: answer.model.clone(),
            judged_at: answer.judged_at,
            last_seen_at: at,
            rejudge_requested_at: None,
        },
    )))
}

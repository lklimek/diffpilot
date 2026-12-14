//! Neutral assessments for PRs already visible in a user's GitHub-backed snapshot.
use super::{
    input::{self, Candidate, Source},
    prompt,
    store::Body,
};
use crate::{
    dashboard::{
        refresh::{self, Scope},
        snapshot::Snapshot,
    },
    state::AppState,
};
use contracts::{
    agent::judge_work::JudgeItem, api::dashboard::ItemKey, common::LlmLanguage,
    job::spec::ModelChoice, time::Timestamp,
};
use db::{
    error::DbError,
    repo::dashboard::{PrivateProof, Publication, SharedPrAssessment, StoredJudgement},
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
    pub confirmed_public: bool,
    private_repository: Option<i64>,
}

impl Neutral {
    fn new(
        item: JudgeItem,
        model: &ModelChoice,
        language: LlmLanguage,
        profile: &str,
        confirmed_public: bool,
        private_repository: Option<i64>,
    ) -> Result<Self, DbError> {
        let facts = hex::encode(Sha256::digest(serde_json::to_vec(&item)?));
        // Do not accept assessments from before public-only publication or across a visibility change.
        let visibility = if confirmed_public {
            "public-v3".to_owned()
        } else if let Some(id) = private_repository {
            format!("private-v1-{id}")
        } else {
            "local".to_owned()
        };
        let family = format!("{visibility}-{profile}.{facts}");
        let variant = hex::encode(Sha256::digest(serde_json::to_vec(&(&family, language))?));
        Ok(Self {
            item,
            family,
            variant,
            model: model.clone(),
            confirmed_public,
            private_repository,
        })
    }

    /// Legacy neutral keys did not store facts independently of the model/profile.
    pub fn facts_changed(&self, record: &StoredJudgement) -> bool {
        let previous = record
            .input_fingerprint
            .split_once(':')
            .and_then(|(family, _)| family.rsplit_once('.'));
        previous
            .zip(self.family.rsplit_once('.'))
            .is_some_and(|((_, old), (_, current))| old != current)
    }

    pub fn is_private(&self) -> bool {
        self.private_repository.is_some()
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
                input::neutral_pr(pr, &c.item.key, c.item.facts.release_context.clone()),
                model,
                language,
                &profile,
                pr.confirmed_public
                    && !pr.private
                    && (c.item.facts.release_context.is_none()
                        || (pr.repository_id.is_some()
                            && pr.facts.milestone_context.public_repository_id
                                == pr.repository_id)),
                pr.repository_id.filter(|_| {
                    pr.private && !pr.confirmed_public && c.item.facts.release_context.is_none()
                }),
            )?);
        }
    }
    Ok(())
}

/// Per-reader imports have no job. Keep only the same proven visibility/identity boundary,
/// rejecting pre-provenance public sibling results. A reader's own job remains available.
pub(super) fn usable_record(candidate: &Candidate<'_>, record: &StoredJudgement) -> bool {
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
        || (record.input_fingerprint.starts_with("public-v3-")
            && candidate
                .neutral
                .as_ref()
                .is_some_and(|n| n.confirmed_public))
}

/// The latest possible age of the reader's authenticated Q2 query when a private result is imported.
/// The committed watermark describes what was available before Q2, independently of validation time.
const PRIVATE_ACCESS_SECS: i64 = 10 * 60;

#[derive(Default)]
pub(super) struct PrivateAccess {
    generation: i64,
    sources: HashMap<ItemKey, (String, Timestamp, i64)>,
}

type Sources = BTreeMap<ItemKey, String>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivateAnswer {
    sources: Sources,
    answer: serde_json::Value,
}

#[derive(Default)]
pub(super) struct Denials {
    /// Every source that failed this attempt's checks.
    sources: BTreeSet<ItemKey>,
    /// Authenticated evidence that can also invalidate earlier observations.
    observed: BTreeSet<ItemKey>,
    pub targets: HashSet<ItemKey>,
}

impl Denials {
    pub async fn invalidate(
        &mut self,
        state: &AppState,
        scope: &Scope,
        click: Option<&ItemKey>,
    ) -> Result<(), DbError> {
        if self.observed.is_empty() {
            return Ok(());
        }
        self.observed.extend(click.cloned());
        state
            .db
            .dashboard()
            .deny_sources(&scope.tenant_id, &scope.user_id, &self.observed)
            .await
    }
}

impl PrivateAccess {
    pub fn from_scan(
        candidates: &[Candidate<'_>],
        started: Timestamp,
        scanned: Timestamp,
        generation: i64,
        denied: &HashSet<String>,
    ) -> Self {
        let sources = candidates
            .iter()
            .filter_map(|c| {
                let Source::Pr(pr) = c.source else {
                    return None;
                };
                let n = c.neutral.as_ref()?;
                n.private_repository?;
                let observed = pr.private_observed_at?;
                if denied.contains(c.item.key.as_str()) {
                    return None;
                }
                (started <= observed && observed <= scanned).then(|| {
                    (
                        c.item.key.clone(),
                        (
                            n.family.clone(),
                            observed,
                            pr.private_watermark.unwrap_or(0),
                        ),
                    )
                })
            })
            .collect();
        Self {
            sources,
            generation,
        }
    }

    /// Local click candidates alone grant no access: watermark zero requires a new authenticated Q2.
    pub fn for_recheck(candidates: &[Candidate<'_>], now: Timestamp, generation: i64) -> Self {
        Self {
            generation,
            sources: candidates
                .iter()
                .filter_map(|c| {
                    let n = c.neutral.as_ref().filter(|n| n.is_private())?;
                    Some((c.item.key.clone(), (n.family.clone(), now, 0)))
                })
                .collect(),
        }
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

    pub fn discard(&mut self, denied: &Denials) {
        self.sources.retain(|key, _| !denied.sources.contains(key));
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
    ) -> Result<Denials, DbError> {
        let now = state.dashboard.now();
        let mut manifests = HashMap::new();
        let mut needed = BTreeSet::new();
        for answers in hits.values_mut() {
            answers.retain_mut(|a| {
                if !is_private(a) {
                    return true;
                }
                let Ok(envelope) = serde_json::from_value::<PrivateAnswer>(a.body.take()) else {
                    return false;
                };
                if envelope.sources.get(&a.item_key) != Some(&a.family)
                    || envelope.sources.len() > super::MAX_ITEMS
                    || !self.covers(&envelope.sources, now)
                {
                    return false;
                }
                if envelope.sources.iter().any(|(key, family)| {
                    self.observed(key, family, now)
                        .is_none_or(|watermark| watermark < a.version.id)
                }) {
                    needed.extend(envelope.sources.keys().cloned());
                }
                a.version.proof = self.proof(&envelope.sources, now);
                manifests.insert(a.version.id, envelope.sources);
                a.body = envelope.answer;
                true
            });
        }
        if needed.is_empty() {
            return Ok(Denials::default());
        }
        let mut verified = Sources::new();
        let mut denied = Denials::default();
        if let Ok(read) = refresh::reread::assessment_sources(state, scope, snapshot, &needed).await
        {
            denied.observed = read.denied;
            for c in
                super::runtime_candidates(state, &scope.user_id, &read.current, language).await?
            {
                if let Some(n) = c.neutral
                    && n.is_private()
                {
                    verified.insert(c.item.key, n.family);
                }
            }
        }
        let now = state.dashboard.now();
        for sources in manifests.values() {
            for (key, family) in sources {
                if denied.observed.contains(key)
                    || self.observed(key, family, now).is_none()
                    || (needed.contains(key) && verified.get(key) != Some(family))
                {
                    denied.sources.insert(key.clone());
                }
            }
        }
        for answers in hits.values_mut() {
            answers.retain(|a| {
                let rejected = manifests
                    .get(&a.version.id)
                    .is_some_and(|sources| sources.keys().any(|key| denied.sources.contains(key)));
                if rejected {
                    denied.targets.insert(a.item_key.clone());
                }
                !rejected
            });
        }
        Ok(denied)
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
    tenant: &str,
    keys: &[(&ItemKey, &str)],
) -> Result<Answers, DbError> {
    let mut result = Answers::new();
    for answer in db.dashboard().shared_pr_assessments(tenant, keys).await? {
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
        answer.version,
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

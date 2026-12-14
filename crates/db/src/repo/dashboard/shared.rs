//! Validated, repository-only PR answers. Callers supply keys derived from the reader's own snapshot.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

#[derive(Clone, Debug)]
struct PendingSource {
    serial: u64,
    edit: Option<Arc<IssueEdit>>,
}

#[derive(Debug)]
struct IssueEdit {
    repository: String,
    floor: i64,
    renewed: OnceLock<i64>,
}

type SourceVersions = BTreeMap<String, PendingSource>;
#[derive(Default, Debug)]
pub(in crate::repo) struct PendingDenials {
    serial: AtomicU64,
    sources: Mutex<BTreeMap<String, SourceVersions>>,
    flush: tokio::sync::Mutex<()>,
}
impl PendingDenials {
    fn register(&self, user: &str, sources: BTreeSet<String>, edit: Option<&Arc<IssueEdit>>) {
        let serial = self.serial.fetch_add(1, Ordering::Relaxed);
        let mut pending = self.sources.lock().unwrap_or_else(PoisonError::into_inner);
        let local = pending.entry(user.into()).or_default();
        for key in sources {
            // A coalesced earlier denial is independent of this edit.
            let edit = edit.filter(|_| !local.contains_key(&key)).cloned();
            local.insert(key, PendingSource { serial, edit });
        }
    }
    fn sources(&self, user: &str) -> SourceVersions {
        self.sources
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(user)
            .cloned()
            .unwrap_or_default()
    }

    fn committed(&self, user: &str, written: &SourceVersions) {
        let mut sources = self.sources.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(keys) = sources.get_mut(user) {
            keys.retain(|key, source| {
                written
                    .get(key)
                    .is_none_or(|old| old.serial != source.serial)
            });
            if keys.is_empty() {
                sources.remove(user);
            }
        }
    }
}

impl Db {
    /// One GitHub credential is shared by all of the user's tenant memberships.
    pub fn queue_sign_in_denial(
        &self,
        tenant: &str,
        user: &str,
    ) -> tokio::task::JoinHandle<Result<(), DbError>> {
        self.queue_source_denials(tenant, user, [PrivateSource::SignIn.marker()].into())
    }

    /// Register synchronously so cancellation of a GitHub aggregate cannot let a concurrent
    /// SQLite admission pass the observation. The detached writer survives its original reader.
    pub fn queue_source_denials(
        &self,
        _tenant: &str,
        user: &str,
        sources: BTreeSet<String>,
    ) -> tokio::task::JoinHandle<Result<(), DbError>> {
        self.pending_denials.register(user, sources, None);
        let (db, user) = (self.clone(), user.to_owned());
        tokio::spawn(async move { db.dashboard().flush_denials(&user).await })
    }

    /// Fence the previous issue payload immediately. Only this edit can advance the
    /// new payload's evidence, and only if its read did not overlap another denial.
    pub fn queue_issue_change(
        &self,
        _tenant: &str,
        user: &str,
        key: &ItemKey,
        observation: Option<(i64, i64)>,
    ) -> tokio::task::JoinHandle<Result<Option<i64>, DbError>> {
        let edit = observation.map(|(repository, floor)| {
            Arc::new(IssueEdit {
                repository: PrivateSource::Repository(repository).marker(),
                floor,
                renewed: OnceLock::new(),
            })
        });
        self.pending_denials
            .register(user, [key.to_string()].into(), edit.as_ref());
        let (db, user) = (self.clone(), user.to_owned());
        tokio::spawn(async move {
            db.dashboard().flush_denials(&user).await?;
            Ok(edit.and_then(|e| e.renewed.get().copied()))
        })
    }
}

/// A private GitHub source independent of the repository's spelling.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum PrivateSource {
    /// A terminal rejection of this reader's GitHub sign-in.
    SignIn,
    /// An immutable repository ID across all PRs and spellings.
    Repository(i64),
    /// Release and milestone access independently of an item read.
    Catalogue(i64),
    /// A PR number in an immutable repository.
    Pull(i64, u32),
}
impl PrivateSource {
    /// All permissions needed to use a reader's release and milestone catalogue.
    pub fn catalogue_markers(repository: i64) -> [String; 3] {
        let [repo, catalogue] = Self::public_catalogue_markers(repository);
        [Self::SignIn.marker(), repo, catalogue]
    }

    /// Sources that can revoke a public catalogue independently of the reader's sign-in.
    pub fn public_catalogue_markers(repository: i64) -> [String; 2] {
        [
            Self::Repository(repository).marker(),
            Self::Catalogue(repository).marker(),
        ]
    }

    /// Disjoint from canonical dashboard item keys in the existing denial store.
    pub fn marker(self) -> String {
        match self {
            Self::SignIn => "github:sign-in".to_owned(),
            Self::Repository(id) => format!("github:{id}"),
            Self::Catalogue(id) => format!("github:{id}:catalogue"),
            Self::Pull(id, n) => format!("github:{id}#{n}"),
        }
    }
}

/// Oldest eligible GitHub proof for each source consulted by a dashboard view.
#[derive(Default)]
pub struct GithubProofFloors(BTreeMap<String, i64>);

impl GithubProofFloors {
    /// Include each required source at the earliest generation where its denial matters.
    pub fn require(&mut self, generation: i64, markers: impl IntoIterator<Item = String>) {
        for marker in markers {
            let floor = self.0.entry(marker).or_insert(generation);
            *floor = (*floor).min(generation);
        }
    }
}

/// Transient read evidence for every source in one private batch.
#[derive(Clone, Copy, Debug)]
pub struct PrivateProof {
    /// Denial generation read before the authenticated GitHub call.
    pub generation: i64,
    /// Earliest expiry across the source manifest.
    pub expires_at: Timestamp,
}

/// The immutable publication and this reader's evidence, checked after SQLite grants the writer.
#[derive(Clone, Debug, Default)]
pub struct Publication {
    /// Monotonic database publication identity.
    pub id: i64,
    /// Required for private imports and submissions.
    pub proof: Option<PrivateProof>,
    /// Reader snapshot admitting a public cache hit.
    pub public: BTreeMap<ItemKey, PublicProof>,
}

/// The reader's snapshot floor and repository binding for a public PR.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct PublicProof {
    /// Denial generation captured before the GitHub read.
    pub generation: i64,
    /// Original catalogue floor, present only for a prompt containing public catalogue facts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalogue_generation: Option<i64>,
    /// Source as observed by the reader.
    pub source: PublicSource,
}

/// Immutable origin and digest of the actual neutral prompt item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicSource {
    /// GitHub repository ID.
    pub repository: i64,
    /// SHA-256 of the serialized neutral item.
    pub facts: [u8; 32],
}

impl PublicProof {
    /// All denial floors must originate from a nonnegative reader generation.
    pub fn valid_generations(self) -> bool {
        self.generation >= 0 && self.catalogue_generation.is_none_or(|floor| floor >= 0)
    }

    /// Source markers grouped by the read that supplied their evidence.
    pub fn marker_groups(self, key: &ItemKey) -> impl Iterator<Item = (i64, Vec<String>)> {
        let mut keys = vec![key.as_str().to_owned()];
        if let contracts::api::dashboard::ItemTarget::PullRequest { number, .. } = key.target() {
            let id = self.source.repository;
            keys.push(PrivateSource::Repository(id).marker());
            keys.push(PrivateSource::Pull(id, number).marker());
        }
        std::iter::once((self.generation, keys)).chain(self.catalogue_generation.map(|floor| {
            (
                floor,
                PrivateSource::public_catalogue_markers(self.source.repository).into(),
            )
        }))
    }
}

/// Every known PR has an entry, including PRs without verified public identity.
pub type PublicObservations = BTreeMap<ItemKey, Option<PublicProof>>;

type SourceGroups = BTreeMap<i64, Vec<String>>;

/// Older manifests lack sibling digests and cannot authorize an import.
#[derive(Deserialize)]
struct PublicAnswer {
    public_sources: BTreeMap<ItemKey, PublicSource>,
    answer: Value,
}

impl PublicAnswer {
    /// Every original public source needs a matching observation from this reader.
    fn admission(
        &self,
        target: &ItemKey,
        observed: impl Fn(&ItemKey) -> Option<PublicProof>,
    ) -> Option<(BTreeMap<ItemKey, PublicProof>, SourceGroups)> {
        let target_proof = observed(target)?;
        if self.public_sources.is_empty()
            || self.public_sources.len() > contracts::agent::judge_work::MAX_ITEMS
            || self.public_sources.get(target) != Some(&target_proof.source)
        {
            return None;
        }
        let mut proofs = BTreeMap::new();
        let mut groups = SourceGroups::new();
        for (key, &source) in &self.public_sources {
            if source.repository <= 0
                || !matches!(
                    key.target(),
                    contracts::api::dashboard::ItemTarget::PullRequest { .. }
                )
            {
                return None;
            }
            let proof = observed(key).filter(|p| p.source == source && p.valid_generations())?;
            for (floor, markers) in proof.marker_groups(key) {
                groups.entry(floor).or_default().extend(markers);
            }
            proofs.insert(key.clone(), proof);
        }
        Some((proofs, groups))
    }
}

type PrivateSources = BTreeMap<ItemKey, String>;

/// The evidence admitted for an existing reader copy of a private assessment.
#[derive(Serialize, Deserialize)]
pub struct PrivateImport {
    /// Original immutable publication.
    pub publication: i64,
    /// This reader's denial generation at proof time.
    pub generation: i64,
    /// Earliest expiry across the reader's authenticated source observations.
    pub expires_at: Timestamp,
    /// Original private batch and neutral family of each source.
    pub sources: PrivateSources,
}

impl PrivateImport {
    /// Immutable GitHub repository encoded in a private source family.
    pub fn repository_id(family: &str) -> Option<i64> {
        family
            .strip_prefix("private-v1-")
            .and_then(|s| s.split_once('-'))
            .and_then(|(id, _)| id.parse::<i64>().ok())
            .filter(|id| *id > 0)
    }
}

/// A reusable answer keyed by the canonical item/configuration and its language variant.
#[derive(Clone, Debug)]
pub struct SharedPrAssessment {
    /// Monotonic ID of the committed version. Assigned by SQLite on each publication.
    pub version: Publication,
    /// Canonical key of the PR.
    pub item_key: ItemKey,
    /// Digest of the neutral facts, instructions, schema and model configuration.
    pub family: String,
    /// Digest of the family and output language.
    pub variant: String,
    /// Validated repository-only answer. A private entry also carries its bounded batch source manifest.
    pub body: Value,
    /// Effective model identifier of the completed job.
    pub model: String,
    /// Time when the answer was validated.
    pub judged_at: Timestamp,
}

impl Dashboard<'_> {
    /// Last publication committed before an authenticated scan begins its PR reads.
    pub async fn assessment_watermark(&self) -> Result<i64, DbError> {
        Ok(sqlx::query_scalar(
            "SELECT COALESCE(MAX(publication_id),0) FROM dashboard_shared_pr_assessments",
        )
        .fetch_one(self.pool)
        .await?)
    }

    async fn flush_denials(&self, user: &str) -> Result<(), DbError> {
        if !self
            .pending
            .sources
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(user)
        {
            return Ok(());
        }
        let _writer = self.pending.flush.lock().await;
        let sources = self.pending.sources(user);
        if !sources.is_empty() {
            self.record_source_denials(user, &sources).await?;
            self.pending.committed(user, &sources);
        }
        Ok(())
    }

    /// A physical reader starts after its already observed denials are durable.
    pub async fn reader_generation(&self, _tenant: &str, user: &str) -> Result<i64, DbError> {
        self.flush_denials(user).await?;
        self.denial_generation().await
    }

    /// Internal generation watermark to capture before GitHub reads.
    pub async fn denial_generation(&self) -> Result<i64, DbError> {
        Ok(sqlx::query_scalar(
            "SELECT COALESCE(MAX(generation),0) FROM dashboard_private_pr_denials",
        )
        .fetch_one(self.pool)
        .await?)
    }

    /// The caller resolved these item keys or immutable source markers under the reader's credential.
    async fn record_source_denials(
        &self,
        user: &str,
        sources: &SourceVersions,
    ) -> Result<(), DbError> {
        let mut tx = write_tx(self.pool).await?;
        let sign_in = PrivateSource::SignIn.marker();
        let mut renewals = BTreeMap::new();
        for (key, source) in sources {
            if let Some(edit) = &source.edit
                && !sources.contains_key(&edit.repository)
                && !sources.contains_key(&sign_in)
                && latest_denial(&mut tx, user, &[key, &edit.repository, &sign_in]).await?
                    <= edit.floor
            {
                renewals.insert(key.as_str(), edit);
            }
        }
        let written = sqlx::query_as::<_, (String, i64)>("INSERT OR REPLACE INTO dashboard_private_pr_denials (user_id,item_key) SELECT ?,value FROM json_each(?) RETURNING item_key,generation")
            .bind(user).bind(serde_json::to_string(&sources.keys().collect::<Vec<_>>())?).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        for (key, generation) in written {
            if let Some(edit) = renewals.get(key.as_str()) {
                edit.renewed.set(generation).ok();
            }
        }
        Ok(())
    }

    /// Sources with newer denials than the scan being admitted.
    pub async fn denied_since(
        &self,
        tenant: &str,
        user: &str,
        generation: i64,
    ) -> Result<std::collections::HashSet<String>, DbError> {
        self.flush_denials(user).await?;
        Ok(sqlx::query_scalar("SELECT item_key FROM dashboard_private_pr_denials WHERE (tenant_id IS NULL OR tenant_id=?) AND user_id=? AND generation>?")
            .bind(tenant).bind(user).bind(generation).fetch_all(self.pool).await?.into_iter().collect())
    }

    /// One consistent view of this reader's latest source generations since the scan started.
    pub async fn denial_versions(
        &self,
        tenant: &str,
        user: &str,
        generation: i64,
    ) -> Result<std::collections::BTreeMap<String, i64>, DbError> {
        self.flush_denials(user).await?;
        Ok(sqlx::query_as::<_,(String,i64)>("SELECT item_key,generation FROM dashboard_private_pr_denials WHERE (tenant_id IS NULL OR tenant_id=?) AND user_id=? AND generation>?")
            .bind(tenant).bind(user).bind(generation).fetch_all(self.pool).await?.into_iter().collect())
    }

    /// Newer credential denials for the exact GitHub sources needed by this view.
    pub async fn github_denial_versions(
        &self,
        user: &str,
        proofs: &GithubProofFloors,
    ) -> Result<BTreeMap<String, i64>, DbError> {
        if proofs.0.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut versions = BTreeMap::new();
        let pending = |versions: &mut BTreeMap<String, i64>| {
            let all = self
                .pending
                .sources
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(waiting) = all.get(user) {
                for key in proofs.0.keys().filter(|key| waiting.contains_key(*key)) {
                    versions.insert(key.clone(), i64::MAX);
                }
            }
        };
        // A writer can commit and clear its pending marker while the SQL read is in flight.
        pending(&mut versions);
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT d.item_key,d.generation FROM json_each(?1) proof
             CROSS JOIN dashboard_private_pr_denials d
             WHERE d.tenant_id IS NULL AND d.user_id=?2 AND d.item_key=proof.key
               AND d.generation>proof.value",
        )
        .bind(serde_json::to_string(&proofs.0)?)
        .bind(user)
        .fetch_all(self.pool)
        .await?;
        for (marker, generation) in rows {
            versions.entry(marker).or_insert(generation);
        }
        pending(&mut versions);
        Ok(versions)
    }

    /// Imports exactly the versions whose sources the caller verified, fencing concurrent replacement,
    /// expiry and a superseded ranking. Returns the keys actually written.
    pub async fn import_assessments(
        &self,
        tenant: &str,
        user: &str,
        ranking: Option<(RefreshId, u32)>,
        entries: &[(Publication, StoredJudgement)],
        now: impl Fn() -> Timestamp,
    ) -> Result<Vec<ItemKey>, DbError> {
        let mut tx = write_tx(self.pool).await?;
        let mut imported = Vec::new();
        for (version, row) in entries {
            let publication: Option<(String,String)> = sqlx::query_as("SELECT family,body FROM dashboard_shared_pr_assessments WHERE tenant_id=? AND item_key=? AND publication_id=?")
                .bind(tenant).bind(row.item_key.as_str()).bind(version.id).fetch_optional(&mut *tx).await?;
            let Some((family, body)) = publication else {
                continue;
            };

            let public = if family.starts_with("public-") {
                let Some((proofs, groups)) = serde_json::from_str::<PublicAnswer>(&body)
                    .ok()
                    .and_then(|a| a.admission(&row.item_key, |k| version.public.get(k).copied()))
                else {
                    continue;
                };
                if proofs.len() != version.public.len()
                    || !groups_current(&mut tx, self.pending, tenant, user, &groups).await?
                {
                    continue;
                }
                Some(proofs)
            } else {
                None
            };
            if let Some(sources) = admitted_sources(
                &mut tx,
                self.pending,
                user,
                &family,
                &body,
                version.proof,
                &now,
            )
            .await?
            {
                let mut row = row.clone();
                let body = row.body.as_object_mut().ok_or(DbError::Corrupt {
                    column: "dashboard_judgements.body",
                })?;
                if let Some(proofs) = public {
                    body.insert("public_import".into(), serde_json::to_value(proofs)?);
                }
                if let Some(proof) = version.proof {
                    body.insert(
                        "private_import".to_owned(),
                        serde_json::to_value(PrivateImport {
                            publication: version.id,
                            generation: proof.generation,
                            expires_at: proof.expires_at,
                            sources,
                        })?,
                    );
                }
                upsert_judgement(&mut tx, tenant, user, &row).await?;
                imported.push(row.item_key.clone());
            }
        }
        if let Some((refresh, attempt)) = ranking {
            let updated = sqlx::query("UPDATE dashboard_refreshes SET reused=reused+? WHERE id=? AND tenant_id=? AND user_id=? AND ranking_attempt=? AND state='ranking'")
                .bind(imported.len() as i64).bind(refresh.to_string()).bind(tenant).bind(user).bind(i64::from(attempt)).execute(&mut *tx).await?;
            if updated.rows_affected() != 1 {
                return Ok(Vec::new());
            }
        }
        tx.commit().await?;
        Ok(imported)
    }

    /// Returns only the requested (PR, canonical family) pairs in this tenant.
    pub async fn shared_pr_assessments(
        &self,
        tenant: &str,
        user: &str,
        keys: &[(&ItemKey, &str)],
        observed: &PublicObservations,
    ) -> Result<Vec<SharedPrAssessment>, DbError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query("SELECT a.* FROM json_each(?1) k JOIN dashboard_shared_pr_assessments a
             ON a.tenant_id=?2 AND a.item_key=json_extract(k.value, '$[0]') AND a.family=json_extract(k.value, '$[1]')
             ORDER BY a.judged_at DESC, a.variant")
            .bind(serde_json::to_string(keys)?).bind(tenant).fetch_all(self.pool).await?;
        let mut candidates = Vec::new();
        let mut required = GithubProofFloors::default();
        for row in &rows {
            let item_key = ItemKey::parse(&row.try_get::<String, _>("item_key")?)
                .map_err(|_| DbError::Corrupt { column: "item_key" })?;
            let family: String = row.try_get("family")?;
            let mut body = json_column(row, "body")?;
            let mut public = BTreeMap::new();
            let mut groups = SourceGroups::new();
            if family.starts_with("public-") {
                let Ok(answer) = PublicAnswer::deserialize(&body) else {
                    continue;
                };
                let Some(admission) =
                    answer.admission(&item_key, |k| observed.get(k).copied().flatten())
                else {
                    continue;
                };
                (public, groups) = admission;
                for (&generation, markers) in &groups {
                    required.require(generation, markers.iter().cloned());
                }
                body = answer.answer;
            }
            candidates.push((
                groups,
                SharedPrAssessment {
                    version: Publication {
                        id: row.try_get("publication_id")?,
                        proof: None,
                        public,
                    },
                    item_key,
                    family,
                    variant: row.try_get("variant")?,
                    body,
                    model: row.try_get("model")?,
                    judged_at: parse_ts(&row.try_get::<String, _>("judged_at")?, "judged_at")?,
                },
            ));
        }
        let versions = self.github_denial_versions(user, &required).await?;
        let answers = candidates
            .into_iter()
            .filter_map(|(groups, answer)| {
                groups
                    .iter()
                    .all(|(floor, keys)| {
                        keys.iter()
                            .all(|k| versions.get(k).is_none_or(|v| v <= floor))
                    })
                    .then_some(answer)
            })
            .collect();
        Ok(answers)
    }
}

pub(in crate::repo) async fn record_sign_in_denial(
    tx: &mut SqliteConnection,
    user: &str,
) -> Result<(), DbError> {
    // Migration 0051 introduced shared assessments and their reader-denial table together.
    let version: Option<i64> = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
        .fetch_one(&mut *tx)
        .await?;
    if version.is_some_and(|version| version < 51) {
        return Ok(());
    }
    if version.is_some_and(|version| version < 58) {
        sqlx::query(
            "INSERT OR REPLACE INTO dashboard_private_pr_denials(tenant_id,user_id,item_key)
                 SELECT tenant_id,user_id,? FROM memberships WHERE user_id=?",
        )
        .bind(PrivateSource::SignIn.marker())
        .bind(user)
        .execute(tx)
        .await?;
    } else {
        sqlx::query("INSERT OR REPLACE INTO dashboard_private_pr_denials(user_id,item_key) SELECT id,? FROM users WHERE id=?")
            .bind(PrivateSource::SignIn.marker()).bind(user).execute(tx).await?;
    }
    Ok(())
}

/// Authenticate the source keys in the actual stored/submitted envelope under the write lock.
async fn admitted_sources(
    tx: &mut Transaction<'static, Sqlite>,
    pending: &PendingDenials,
    user: &str,
    family: &str,
    body: &str,
    proof: Option<PrivateProof>,
    now: impl Fn() -> Timestamp,
) -> Result<Option<PrivateSources>, DbError> {
    if !family.starts_with("private-v1-") {
        return Ok(Some(BTreeMap::new()));
    }
    let Some(proof) = proof else {
        return Ok(None);
    };
    let Some(id) = PrivateImport::repository_id(family) else {
        return Ok(None);
    };
    #[derive(Deserialize)]
    struct Manifest {
        sources: PrivateSources,
    }
    let Ok(manifest) = serde_json::from_str::<Manifest>(body) else {
        return Ok(None);
    };
    if manifest.sources.is_empty()
        || manifest.sources.len() > contracts::agent::judge_work::MAX_ITEMS
    {
        return Ok(None);
    }
    let prefix = format!("private-v1-{id}-");
    let mut keys = BTreeSet::from([
        PrivateSource::SignIn.marker(),
        PrivateSource::Repository(id).marker(),
    ]);
    for (key, family) in &manifest.sources {
        let contracts::api::dashboard::ItemTarget::PullRequest { number, .. } = key.target() else {
            return Ok(None);
        };
        if !family.starts_with(&prefix) {
            return Ok(None);
        }
        keys.insert(key.as_str().to_owned());
        keys.insert(PrivateSource::Pull(id, number).marker());
    }
    let keys: Vec<_> = keys.into_iter().collect();
    Ok(
        (sources_current(tx, pending, user, proof.generation, &keys).await?
            && now() < proof.expires_at)
            .then_some(manifest.sources),
    )
}

async fn latest_denial(
    tx: &mut Transaction<'static, Sqlite>,
    user: &str,
    keys: &[impl Serialize],
) -> Result<i64, DbError> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(MAX(generation),0) FROM dashboard_private_pr_denials
         WHERE tenant_id IS NULL AND user_id=? AND item_key IN (SELECT value FROM json_each(?))",
    )
    .bind(user)
    .bind(serde_json::to_string(&keys)?)
    .fetch_one(&mut **tx)
    .await?)
}

async fn sources_current(
    tx: &mut Transaction<'static, Sqlite>,
    pending: &PendingDenials,
    user: &str,
    generation: i64,
    keys: &[String],
) -> Result<bool, DbError> {
    let latest = latest_denial(tx, user, keys).await?;
    let waiting = pending.sources(user);
    Ok(latest <= generation && keys.iter().all(|key| !waiting.contains_key(key)))
}

/// Check the floors of all original inputs in one database read and one pending-denial snapshot.
pub(super) async fn groups_current(
    tx: &mut Transaction<'static, Sqlite>,
    pending: &PendingDenials,
    tenant: &str,
    user: &str,
    groups: &BTreeMap<i64, Vec<String>>,
) -> Result<bool, DbError> {
    if groups.is_empty() {
        return Ok(true);
    }
    let revoked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM json_each(?1) floor JOIN json_each(floor.value) marker
         JOIN dashboard_private_pr_denials d ON (d.tenant_id IS NULL OR d.tenant_id=?2) AND d.user_id=?3 AND d.item_key=marker.value
         WHERE d.generation>CAST(floor.key AS INTEGER))",
    ).bind(serde_json::to_string(groups)?).bind(tenant).bind(user).fetch_one(&mut **tx).await?;
    let waiting = pending.sources(user);
    Ok(!revoked && groups.values().flatten().all(|k| !waiting.contains_key(k)))
}

impl SendSources {
    pub(super) async fn current(
        &self,
        tx: &mut Transaction<'static, Sqlite>,
        pending: &PendingDenials,
        tenant: &str,
        user: &str,
        now: impl Fn() -> Timestamp,
    ) -> Result<bool, DbError> {
        if !self.pulls.is_empty() {
            // A live recheck may have supplied an ID absent from the stored snapshot. Its
            // original proof is valid only for the same node and any known repository binding.
            let eligible: bool = sqlx::query_scalar(concat!(
                "WITH current AS (
                    SELECT lower((p.value->>'$.facts.repo.owner') || '~' || (p.value->>'$.facts.repo.name') ||
                           '~pr~' || (p.value->>'$.facts.number')) AS item_key,
                           p.value->>'$.node_id' AS node_id,
                           COALESCE(p.value->>'$.repository_id', p.value->>'$.internal_repository_id',
                                    p.value->>'$.partial_repository_id') AS repository_id,
                           p.value->>'$.denial_repository_id' AS denial_id
                    FROM dashboard_refreshes r, json_each(r.snapshot, '$.pull_requests') p WHERE r.id = (",
                current_snapshot_id!(),
                "))
                 SELECT NOT EXISTS (SELECT 1 FROM json_each(?3) src WHERE NOT EXISTS (
                     SELECT 1 FROM current c WHERE c.item_key=src.key AND c.node_id=src.value->>'$.node_id'
                     AND COALESCE(c.repository_id, CASE WHEN src.value->>'$.reader_verified'
                         THEN COALESCE(c.denial_id, src.value->>'$.repository_id') END)=src.value->>'$.repository_id'
                 ))"
            )).bind(tenant).bind(user).bind(serde_json::to_string(&self.pulls)?).fetch_one(&mut **tx).await?;
            if !eligible {
                return Ok(false);
            }
        }
        if !self.todos.is_empty() {
            let projects = read_settings(&mut **tx, tenant, user)
                .await?
                .map(|row| row.settings.memcan_projects())
                .unwrap_or_default();
            if self
                .todos
                .iter()
                .any(|task| !projects.contains(&task.project))
            {
                return Ok(false);
            }
            let eligible: bool = sqlx::query_scalar(concat!(
                "SELECT COALESCE((SELECT include_todos FROM dashboard_settings WHERE tenant_id=?1 AND user_id=?2), 1)
                 AND NOT EXISTS (SELECT value->>'$.id', value->>'$.project', value->>'$.change_key' FROM json_each(?3)
                     EXCEPT SELECT task.value->>'$.facts.id', task.value->>'$.project', task.value->>'$.change_key'
                     FROM dashboard_refreshes r, json_each(r.snapshot, '$.todos') task WHERE r.id = (",
                current_snapshot_id!(), "))"
            )).bind(tenant).bind(user).bind(serde_json::to_string(&self.todos)?).fetch_one(&mut **tx).await?;
            if !eligible {
                return Ok(false);
            }
        }
        let mut groups = std::borrow::Cow::Borrowed(&self.groups);
        for (generation, repositories) in &self.catalogues {
            let markers = groups.to_mut().entry(*generation).or_default();
            markers.extend(
                repositories
                    .iter()
                    .flat_map(|id| PrivateSource::catalogue_markers(*id)),
            );
        }
        Ok(groups_current(tx, pending, tenant, user, &groups).await?
            && self.expires_at.is_none_or(|at| now() < at))
    }
}

/// Evidence captured at reservation, rechecked before releasing a prompt or publishing its result.
pub(in crate::repo) async fn reserved_sources_current(
    tx: &mut Transaction<'static, Sqlite>,
    pending: &PendingDenials,
    job: JobId,
    now: impl Fn() -> Timestamp,
    require_reservation: bool,
) -> Result<bool, DbError> {
    let row = sqlx::query(
        "SELECT s.tenant_id,s.user_id,s.source_proof, s.released_at IS NULL AND s.refresh_id=j.refresh_id
             AND s.attempt=j.round AND s.user_id=j.payer_id AND s.tenant_id=j.tenant_id AS eligible
         FROM dashboard_sends s JOIN jobs j ON s.job_id=j.id WHERE s.job_id=?",
    )
    .bind(job.to_string())
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row else {
        return Ok(!require_reservation);
    };
    if !row.try_get::<bool, _>("eligible")? {
        return Ok(false);
    }
    let Some(raw) = row.try_get::<Option<String>, _>("source_proof")? else {
        return Ok(false);
    };
    if raw == "null" {
        return Ok(!require_reservation);
    }
    // Older reservations cannot attest to every PR target, catalogue and task in the prompt.
    let Ok(sources) = serde_json::from_str::<SendSources>(&raw) else {
        return Ok(false);
    };
    sources
        .current(
            tx,
            pending,
            row.try_get("tenant_id")?,
            row.try_get("user_id")?,
            now,
        )
        .await
}

pub(super) async fn save(
    pending: &PendingDenials,
    tx: &mut Transaction<'static, Sqlite>,
    tenant: &str,
    user: &str,
    assessments: &[SharedPrAssessment],
    now: impl Fn() -> Timestamp,
) -> Result<(), DbError> {
    for a in assessments {
        let body = serde_json::to_string(&a.body)?;
        if admitted_sources(tx, pending, user, &a.family, &body, a.version.proof, &now)
            .await?
            .is_none()
        {
            continue;
        }
        sqlx::query("INSERT OR REPLACE INTO dashboard_shared_pr_assessments (tenant_id,item_key,family,variant,body,model,judged_at)
            VALUES (?,?,?,?,?,?,?)")
            .bind(tenant).bind(a.item_key.as_str()).bind(&a.family).bind(&a.variant).bind(&body)
            .bind(&a.model).bind(ts(a.judged_at)).execute(&mut **tx).await?;
    }
    Ok(())
}

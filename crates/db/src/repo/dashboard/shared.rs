//! Validated, repository-only PR answers. Callers supply keys derived from the reader's own snapshot.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

type SourceVersions = BTreeMap<String, u64>;
#[derive(Default, Debug)]
pub(in crate::repo) struct PendingDenials {
    serial: AtomicU64,
    sources: Mutex<BTreeMap<(String, String), SourceVersions>>,
    flush: tokio::sync::Mutex<()>,
}
impl PendingDenials {
    fn register(&self, tenant: &str, user: &str, sources: BTreeSet<String>) {
        let serial = self.serial.fetch_add(1, Ordering::Relaxed);
        self.sources
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry((tenant.into(), user.into()))
            .or_default()
            .extend(sources.into_iter().map(|key| (key, serial)));
    }
    fn current(&self, tenant: &str, user: &str) -> SourceVersions {
        self.sources
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(tenant.into(), user.into()))
            .cloned()
            .unwrap_or_default()
    }
    fn committed(&self, tenant: &str, user: &str, written: &SourceVersions) {
        let mut sources = self.sources.lock().unwrap_or_else(PoisonError::into_inner);
        let scope = (tenant.into(), user.into());
        if let Some(keys) = sources.get_mut(&scope) {
            keys.retain(|key, serial| written.get(key) != Some(serial));
            if keys.is_empty() {
                sources.remove(&scope);
            }
        }
    }
}

impl Db {
    /// Register synchronously so cancellation of a GitHub aggregate cannot let a concurrent
    /// SQLite admission pass the observation. The detached writer survives its original reader.
    pub fn queue_source_denials(
        &self,
        tenant: &str,
        user: &str,
        sources: BTreeSet<String>,
    ) -> tokio::task::JoinHandle<Result<(), DbError>> {
        self.pending_denials.register(tenant, user, sources);
        let (db, tenant, user) = (self.clone(), tenant.to_owned(), user.to_owned());
        tokio::spawn(async move { db.dashboard().flush_denials(&tenant, &user).await })
    }
}

/// A private GitHub source independent of the repository's spelling.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum PrivateSource {
    /// A terminal rejection of this reader's GitHub sign-in.
    SignIn,
    /// An immutable repository ID across all PRs and spellings.
    Repository(i64),
    /// A PR number in an immutable repository.
    Pull(i64, u32),
}
impl PrivateSource {
    /// Disjoint from canonical dashboard item keys in the existing denial store.
    pub fn marker(self) -> String {
        match self {
            Self::SignIn => "github:sign-in".to_owned(),
            Self::Repository(id) => format!("github:{id}"),
            Self::Pull(id, n) => format!("github:{id}#{n}"),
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
#[derive(Clone, Copy, Debug, Default)]
pub struct Publication {
    /// Monotonic database publication identity.
    pub id: i64,
    /// Required for private imports and submissions.
    pub proof: Option<PrivateProof>,
    /// Reader snapshot admitting a public cache hit.
    pub public: Option<PublicProof>,
}

/// The reader's snapshot floor and repository binding for a public PR.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct PublicProof {
    /// Denial generation captured before the GitHub read.
    pub generation: i64,
    /// Optional immutable repository identity from the same observation.
    pub repository: Option<i64>,
}

impl PublicProof {
    /// Canonical item and any bound repository/pull markers covered by the reader's proof.
    pub fn markers(self, key: &ItemKey) -> Vec<String> {
        let mut keys = vec![key.as_str().to_owned()];
        if let (Some(id), contracts::api::dashboard::ItemTarget::PullRequest { number, .. }) =
            (self.repository, key.target())
        {
            keys.push(PrivateSource::Repository(id).marker());
            keys.push(PrivateSource::Pull(id, number).marker());
        }
        keys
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

    async fn flush_denials(&self, tenant: &str, user: &str) -> Result<(), DbError> {
        if self.pending.current(tenant, user).is_empty() {
            return Ok(());
        }
        let _writer = self.pending.flush.lock().await;
        let sources = self.pending.current(tenant, user);
        if !sources.is_empty() {
            self.record_source_denials(tenant, user, &sources.keys().cloned().collect())
                .await?;
            self.pending.committed(tenant, user, &sources);
        }
        Ok(())
    }

    /// A physical reader starts after its already observed denials are durable.
    pub async fn reader_generation(&self, tenant: &str, user: &str) -> Result<i64, DbError> {
        self.flush_denials(tenant, user).await?;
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
        tenant: &str,
        user: &str,
        sources: &std::collections::BTreeSet<String>,
    ) -> Result<(), DbError> {
        let mut tx = write_tx(self.pool).await?;
        sqlx::query("INSERT OR REPLACE INTO dashboard_private_pr_denials (tenant_id,user_id,item_key) SELECT ?,?,value FROM json_each(?)")
            .bind(tenant).bind(user).bind(serde_json::to_string(sources)?).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Sources with newer denials than the scan being admitted.
    pub async fn denied_since(
        &self,
        tenant: &str,
        user: &str,
        generation: i64,
    ) -> Result<std::collections::HashSet<String>, DbError> {
        self.flush_denials(tenant, user).await?;
        Ok(sqlx::query_scalar("SELECT item_key FROM dashboard_private_pr_denials WHERE tenant_id=? AND user_id=? AND generation>?")
            .bind(tenant).bind(user).bind(generation).fetch_all(self.pool).await?.into_iter().collect())
    }

    /// One consistent view of this reader's latest source generations since the scan started.
    pub async fn denial_versions(
        &self,
        tenant: &str,
        user: &str,
        generation: i64,
    ) -> Result<std::collections::BTreeMap<String, i64>, DbError> {
        self.flush_denials(tenant, user).await?;
        Ok(sqlx::query_as::<_,(String,i64)>("SELECT item_key,generation FROM dashboard_private_pr_denials WHERE tenant_id=? AND user_id=? AND generation>?")
            .bind(tenant).bind(user).bind(generation).fetch_all(self.pool).await?.into_iter().collect())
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
            if let Some((family, body)) = publication
                && (!family.starts_with("public-")
                    || match version.public {
                        Some(proof) => {
                            sources_current(
                                &mut tx,
                                self.pending,
                                tenant,
                                user,
                                proof.generation,
                                &proof.markers(&row.item_key),
                            )
                            .await?
                        }
                        None => false,
                    })
                && let Some(sources) = admitted_sources(
                    &mut tx,
                    self.pending,
                    (tenant, user),
                    &family,
                    &body,
                    version.proof,
                    &now,
                )
                .await?
            {
                let mut row = row.clone();
                if let Some(proof) = version.public {
                    let body = row.body.as_object_mut().ok_or(DbError::Corrupt {
                        column: "dashboard_judgements.body",
                    })?;
                    body.insert("public_import".into(), serde_json::to_value(proof)?);
                }
                if let Some(proof) = version.proof {
                    let body = row.body.as_object_mut().ok_or(DbError::Corrupt {
                        column: "dashboard_judgements.body",
                    })?;
                    body.insert(
                        "private_import".to_owned(),
                        serde_json::to_value(PrivateImport {
                            publication: version.id,
                            generation: proof.generation,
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
        keys: &[(&ItemKey, &str, Option<PublicProof>)],
    ) -> Result<Vec<SharedPrAssessment>, DbError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let requested: Vec<_> = keys
            .iter()
            .map(|(key, family, proof)| (key, family, proof, proof.map(|p| p.markers(key))))
            .collect();
        let mut waiting = self.pending.current(tenant, user);
        let rows = sqlx::query("SELECT a.*,json_extract(k.value, '$[2]') AS public_proof
             FROM json_each(?1) k JOIN dashboard_shared_pr_assessments a
             ON a.tenant_id=?2 AND a.item_key=json_extract(k.value, '$[0]') AND a.family=json_extract(k.value, '$[1]')
             WHERE a.family NOT LIKE 'public-%' OR (
                json_extract(k.value,'$[2]') IS NOT NULL AND NOT EXISTS (
                    SELECT 1 FROM dashboard_private_pr_denials d
                    WHERE d.tenant_id=?2 AND d.user_id=?3 AND d.generation>json_extract(k.value,'$[2].generation')
                      AND d.item_key IN (SELECT value FROM json_each(k.value,'$[3]'))))
             ORDER BY a.judged_at DESC, a.variant")
            .bind(serde_json::to_string(&requested)?).bind(tenant).bind(user).fetch_all(self.pool).await?;
        waiting.extend(self.pending.current(tenant, user));
        let mut answers = Vec::new();
        for row in &rows {
            let item_key = ItemKey::parse(&row.try_get::<String, _>("item_key")?)
                .map_err(|_| DbError::Corrupt { column: "item_key" })?;
            let family: String = row.try_get("family")?;
            let public: Option<PublicProof> = row
                .try_get::<Option<String>, _>("public_proof")?
                .map(|s| serde_json::from_str(&s))
                .transpose()?;
            if public.is_some_and(|p| p.markers(&item_key).iter().any(|k| waiting.contains_key(k)))
            {
                continue;
            }
            answers.push(SharedPrAssessment {
                version: Publication {
                    id: row.try_get("publication_id")?,
                    proof: None,
                    public,
                },
                item_key,
                family,
                variant: row.try_get("variant")?,
                body: json_column(row, "body")?,
                model: row.try_get("model")?,
                judged_at: parse_ts(&row.try_get::<String, _>("judged_at")?, "judged_at")?,
            });
        }
        Ok(answers)
    }
}

/// Authenticate the source keys in the actual stored/submitted envelope under the write lock.
async fn admitted_sources(
    tx: &mut Transaction<'static, Sqlite>,
    pending: &PendingDenials,
    (tenant, user): (&str, &str),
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
        (sources_current(tx, pending, tenant, user, proof.generation, &keys).await?
            && now() < proof.expires_at)
            .then_some(manifest.sources),
    )
}

pub(super) async fn sources_current(
    tx: &mut Transaction<'static, Sqlite>,
    pending: &PendingDenials,
    tenant: &str,
    user: &str,
    generation: i64,
    keys: &[String],
) -> Result<bool, DbError> {
    let latest: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(generation),0) FROM dashboard_private_pr_denials
         WHERE tenant_id=? AND user_id=? AND item_key IN (SELECT value FROM json_each(?))",
    )
    .bind(tenant)
    .bind(user)
    .bind(serde_json::to_string(&keys)?)
    .fetch_one(&mut **tx)
    .await?;
    let waiting = pending.current(tenant, user);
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
         JOIN dashboard_private_pr_denials d ON d.tenant_id=?2 AND d.user_id=?3 AND d.item_key=marker.value
         WHERE d.generation>CAST(floor.key AS INTEGER))",
    ).bind(serde_json::to_string(groups)?).bind(tenant).bind(user).fetch_one(&mut **tx).await?;
    let waiting = pending.current(tenant, user);
    Ok(!revoked && groups.values().flatten().all(|k| !waiting.contains_key(k)))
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
    type Manifest = (BTreeMap<i64, Vec<String>>, Option<Timestamp>);
    let Some((groups, expiry)) = serde_json::from_str::<Option<Manifest>>(&raw)? else {
        return Ok(!require_reservation);
    };
    Ok(groups_current(
        tx,
        pending,
        row.try_get("tenant_id")?,
        row.try_get("user_id")?,
        &groups,
    )
    .await?
        && expiry.is_none_or(|at| now() < at))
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
        if admitted_sources(
            tx,
            pending,
            (tenant, user),
            &a.family,
            &body,
            a.version.proof,
            &now,
        )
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

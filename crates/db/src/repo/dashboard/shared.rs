//! Validated, repository-only PR answers. Callers supply keys derived from the reader's own snapshot.
use super::*;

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

    /// Internal generation watermark to capture before GitHub reads.
    pub async fn denial_generation(&self) -> Result<i64, DbError> {
        Ok(sqlx::query_scalar(
            "SELECT COALESCE(MAX(generation),0) FROM dashboard_private_pr_denials",
        )
        .fetch_one(self.pool)
        .await?)
    }

    /// Record the rejected sources for this membership independently of dashboard display settings.
    pub async fn deny_sources(
        &self,
        tenant: &str,
        user: &str,
        sources: &std::collections::BTreeSet<ItemKey>,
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
        Ok(sqlx::query_scalar("SELECT item_key FROM dashboard_private_pr_denials WHERE tenant_id=? AND user_id=? AND generation>?")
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
                && permitted(&mut tx, tenant, user, &family, &body, version.proof, &now).await?
            {
                upsert_judgement(&mut tx, tenant, user, row).await?;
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
        keys: &[(&ItemKey, &str)],
    ) -> Result<Vec<SharedPrAssessment>, DbError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query("SELECT a.* FROM json_each(?) k JOIN dashboard_shared_pr_assessments a
             ON a.tenant_id=? AND a.item_key=json_extract(k.value, '$[0]') AND a.family=json_extract(k.value, '$[1]')
             ORDER BY a.judged_at DESC, a.variant")
            .bind(serde_json::to_string(keys)?).bind(tenant).fetch_all(self.pool).await?;
        rows.iter()
            .map(|row| {
                Ok(SharedPrAssessment {
                    version: Publication {
                        id: row.try_get("publication_id")?,
                        proof: None,
                    },
                    item_key: ItemKey::parse(&row.try_get::<String, _>("item_key")?)
                        .map_err(|_| DbError::Corrupt { column: "item_key" })?,
                    family: row.try_get("family")?,
                    variant: row.try_get("variant")?,
                    body: json_column(row, "body")?,
                    model: row.try_get("model")?,
                    judged_at: parse_ts(&row.try_get::<String, _>("judged_at")?, "judged_at")?,
                })
            })
            .collect()
    }
}

/// Authenticate the source keys in the actual stored/submitted envelope under the write lock.
async fn permitted(
    tx: &mut Transaction<'static, Sqlite>,
    tenant: &str,
    user: &str,
    family: &str,
    body: &str,
    proof: Option<PrivateProof>,
    now: impl Fn() -> Timestamp,
) -> Result<bool, DbError> {
    if !family.starts_with("private-v1-") {
        return Ok(true);
    }
    let Some(proof) = proof else {
        return Ok(false);
    };
    let allowed: bool = sqlx::query_scalar("SELECT count(*)>0 AND COALESCE(MAX(d.generation),0)<=? FROM json_each(?, '$.sources') s
        LEFT JOIN dashboard_private_pr_denials d ON d.tenant_id=? AND d.user_id=? AND d.item_key=s.key")
        .bind(proof.generation).bind(body).bind(tenant).bind(user).fetch_one(&mut **tx).await?;
    Ok(allowed && now() < proof.expires_at)
}

pub(super) async fn save(
    tx: &mut Transaction<'static, Sqlite>,
    tenant: &str,
    user: &str,
    assessments: &[SharedPrAssessment],
    now: impl Fn() -> Timestamp,
) -> Result<(), DbError> {
    for a in assessments {
        let body = serde_json::to_string(&a.body)?;
        if !permitted(tx, tenant, user, &a.family, &body, a.version.proof, &now).await? {
            continue;
        }
        sqlx::query("INSERT OR REPLACE INTO dashboard_shared_pr_assessments (tenant_id,item_key,family,variant,body,model,judged_at)
            VALUES (?,?,?,?,?,?,?)")
            .bind(tenant).bind(a.item_key.as_str()).bind(&a.family).bind(&a.variant).bind(&body)
            .bind(&a.model).bind(ts(a.judged_at)).execute(&mut **tx).await?;
    }
    Ok(())
}

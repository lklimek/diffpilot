//! Durable annotation demand, batch admission, and verified results for one PR revision.

use std::collections::{BTreeMap, HashSet};

use contracts::agent::{
    JobKind,
    explain_lines::{ExplainLinesOutput, Explanation},
};
use contracts::api::line_annotations::{LineAnnotation, LineAnnotations, LineAnnotationsState};
use contracts::common::{LineSide, LlmLanguage};
use contracts::ids::{CommitSha, JobId, LineAnnotationRunId};
use contracts::job::{
    access::AgentAccess,
    spec::{JobLimits, JobSpec, JobTarget, ModelChoice},
};
use contracts::time::Timestamp;
use serde_json::Value;
use sqlx::{Row, Sqlite, Transaction};

use super::{
    Db,
    jobs::{parse_wire, ts, wire_name},
};
use crate::error::DbError;

/// Shared annotation identity. Text is reused only for the same pinned revision and language.
#[derive(Clone, Copy, Debug)]
pub struct AnnotationRevision<'a> {
    /// Tenant owning the admitted PR.
    pub tenant: &'a str,
    /// Stable PR row.
    pub pr_id: i64,
    /// Merge base of the diff.
    pub base: &'a CommitSha,
    /// Head of the diff.
    pub head: &'a CommitSha,
    /// Language of the explanation text.
    pub language: LlmLanguage,
}

/// One deterministic prompt prepared for a file and side.
#[derive(Debug)]
pub struct AnnotationBatch {
    /// Canonical path in the Files tree.
    pub file: String,
    /// Actual path at the given side's commit.
    pub path: String,
    /// Side of this batch.
    pub side: LineSide,
    /// Exact permitted anchors in sorted order.
    pub expected: Vec<u32>,
    /// Prompt text and bounded code excerpts.
    pub prompt: String,
}

/// Annotation persistence through the existing job queue.
pub struct LineAnnotationRepo<'a>(&'a Db);

impl Db {
    /// Line annotation requests and results.
    pub fn line_annotations(&self) -> LineAnnotationRepo<'_> {
        LineAnnotationRepo(self)
    }
}

impl LineAnnotationRepo<'_> {
    /// Whether this head or an older head has annotation work in this language.
    pub async fn known_heads(
        &self,
        tenant: &str,
        pr_id: i64,
        head: &CommitSha,
        language: LlmLanguage,
    ) -> Result<(bool, bool), DbError> {
        Ok(sqlx::query_as(
            "SELECT COALESCE(MAX(head_sha=?),0), COALESCE(MAX(head_sha<>?),0)
            FROM line_annotation_runs WHERE tenant_id=? AND pull_request_id=? AND language=?",
        )
        .bind(&head.0)
        .bind(&head.0)
        .bind(tenant)
        .bind(pr_id)
        .bind(wire_name(language)?)
        .fetch_one(&self.0.pool)
        .await?)
    }

    /// Tracks demand and queues only incomplete inactive batches in one write.
    pub async fn request(
        &self,
        revision: AnnotationRevision<'_>,
        user: &str,
        batches: Vec<AnnotationBatch>,
        choice: ModelChoice,
        schema: Value,
        now: Timestamp,
    ) -> Result<(), DbError> {
        let db = self.0;
        let mut tx = super::write_tx(&db.pool).await?;
        let existing = find(&mut tx, revision).await?;
        let run = existing.unwrap_or_else(LineAnnotationRunId::new_random);
        let run_key = run.to_string();
        if existing.is_none() {
            sqlx::query("INSERT INTO line_annotation_runs VALUES (?, ?, ?, ?, ?, ?, ?)")
                .bind(&run_key)
                .bind(revision.tenant)
                .bind(revision.pr_id)
                .bind(&revision.base.0)
                .bind(&revision.head.0)
                .bind(wire_name(revision.language)?)
                .bind(ts(now))
                .execute(&mut *tx)
                .await?;
        }
        let mut due = Vec::new();
        for (index, batch) in (0u32..).zip(batches) {
            if existing.is_none() {
                sqlx::query(
                    "INSERT INTO line_annotation_batches (run_id,tenant_id,batch,file,path,side,expected)
                    VALUES (?,?,?,?,?,?,?)",
                )
                .bind(&run_key)
                .bind(revision.tenant)
                .bind(index)
                .bind(&batch.file)
                .bind(&batch.path)
                .bind(wire_name(batch.side)?)
                .bind(serde_json::to_string(&batch.expected)?)
                .execute(&mut *tx)
                .await?;
                due.push((index, batch.prompt));
            } else {
                let remaining: bool = sqlx::query_scalar("SELECT json_array_length(b.accepted)<json_array_length(b.expected)
                    AND (j.state IS NULL OR j.state IN ('succeeded','failed','cancelled'))
                    FROM line_annotation_batches b LEFT JOIN jobs j ON j.id=b.job_id
                    WHERE b.run_id=? AND b.batch=? AND b.file=? AND b.path=? AND b.side=? AND b.expected=?")
                    .bind(&run_key).bind(index).bind(&batch.file).bind(&batch.path)
                    .bind(wire_name(batch.side)?).bind(serde_json::to_string(&batch.expected)?)
                    .fetch_optional(&mut *tx).await?.ok_or(DbError::Conflict)?;
                if remaining {
                    due.push((index, batch.prompt));
                }
            }
        }
        let linked: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM llm_credentials WHERE user_id=? AND state='linked')",
        )
        .bind(user)
        .fetch_one(&mut *tx)
        .await?;
        if !due.is_empty() && !linked {
            return Err(DbError::CredentialUnlinked);
        }
        let model = serde_json::to_string(&choice)?;
        sqlx::query("INSERT INTO line_annotation_requests (run_id,tenant_id,user_id,model_choice) VALUES (?,?,?,?)
            ON CONFLICT(run_id,user_id) DO UPDATE SET model_choice=excluded.model_choice")
            .bind(&run_key)
            .bind(revision.tenant)
            .bind(user)
            .bind(&model)
            .execute(&mut *tx)
            .await?;
        if linked {
            // An explicit request can sponsor batches blocked on a previous payer's missing or paused plan.
            sqlx::query("UPDATE jobs AS j SET payer_id=?2, spec=json_set(spec,'$.payer',?2,'$.model',json(?3))
                WHERE line_annotation_run_id=?1 AND state='queued' AND attempt=0 AND payer_id<>?2
                  AND EXISTS (SELECT 1 FROM llm_credentials c WHERE c.user_id=?2 AND c.state='linked'
                              AND (c.paused_until IS NULL OR c.paused_until<=?4))
                  AND NOT EXISTS (SELECT 1 FROM llm_credentials c WHERE c.user_id=j.payer_id AND c.state='linked'
                                  AND (c.paused_until IS NULL OR c.paused_until<=?4))")
                .bind(&run_key).bind(user).bind(&model).bind(ts(now)).execute(&mut *tx).await?;
        }
        for (index, prompt) in due {
            let spec = JobSpec {
                assessment: None,
                job_id: JobId::new_random(),
                attempt: 0,
                kind: JobKind::ExplainLines,
                target: JobTarget::LineAnnotations {
                    pull_request_id: revision.pr_id,
                    run_id: run,
                    batch: index,
                },
                prompt,
                output_schema: schema.clone(),
                flow_file: None,
                pr_data: None,
                model: choice.clone(),
                limits: JobLimits::default(),
                payer: contracts::ids::UserId(user.to_owned()),
                session: None,
                working_session: None,
                context_pack: None,
                skills: Vec::new(),
                access: AgentAccess::default(),
            };
            sqlx::query("INSERT INTO jobs (id,tenant_id,line_annotation_run_id,kind,priority,state,spec,payer_id,pull_request_id,stage,created_at)
                        VALUES (?,?,?,'explain_lines',1,'queued',?,?,?,?,?)")
                .bind(spec.job_id.to_string()).bind(revision.tenant).bind(&run_key)
                .bind(serde_json::to_string(&spec)?).bind(user).bind(revision.pr_id)
                .bind(format!("line_annotations:{index}")).bind(ts(now)).execute(&mut *tx).await?;
            sqlx::query("UPDATE line_annotation_batches SET job_id=? WHERE run_id=? AND batch=?")
                .bind(spec.job_id.to_string())
                .bind(&run_key)
                .bind(index)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        db.job_changes.publish(revision.tenant);
        Ok(())
    }

    /// Withdraw this reader's demand and cancel unclaimed work if it has no other requester.
    pub async fn withdraw(
        &self,
        revision: AnnotationRevision<'_>,
        user: &str,
        now: Timestamp,
    ) -> Result<(), DbError> {
        let db = self.0;
        let mut tx = super::write_tx(&db.pool).await?;
        let Some(run) = find(&mut tx, revision).await? else {
            return Ok(());
        };
        let run = run.to_string();
        let deleted =
            sqlx::query("DELETE FROM line_annotation_requests WHERE run_id=? AND user_id=?")
                .bind(&run)
                .bind(user)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        if deleted != 0 {
            let sponsor: Option<(String, String)> = sqlx::query_as(
                "SELECT r.user_id,r.model_choice FROM line_annotation_requests r
                 JOIN llm_credentials c ON c.user_id=r.user_id
                 WHERE r.run_id=? AND c.state='linked'
                 ORDER BY COALESCE(c.paused_until>?,0), r.user_id LIMIT 1",
            )
            .bind(&run)
            .bind(ts(now))
            .fetch_optional(&mut *tx)
            .await?;
            if let Some((payer, model)) = sponsor {
                sqlx::query("UPDATE jobs SET payer_id=?3, spec=json_set(spec,'$.payer',?3,'$.model',json(?4))
                    WHERE line_annotation_run_id=?1 AND payer_id=?2 AND state='queued' AND attempt=0")
                    .bind(&run).bind(user).bind(payer).bind(model).execute(&mut *tx).await?;
            }
            let rows = sqlx::query(
                "SELECT id, attempt FROM jobs
                WHERE line_annotation_run_id=?1 AND state='queued' AND attempt=0
                  AND (payer_id=?2 OR NOT EXISTS (SELECT 1 FROM line_annotation_requests WHERE run_id=?1))",
            )
            .bind(&run)
            .bind(user)
            .fetch_all(&mut *tx)
            .await?;
            super::flow_work::withdraw(&mut tx, rows, now).await?;
        }
        tx.commit().await?;
        if deleted != 0 {
            db.job_changes.publish(revision.tenant);
        }
        Ok(())
    }

    /// Returns counts across the revision and line text only for the requested file.
    pub async fn snapshot(
        &self,
        revision: AnnotationRevision<'_>,
        user: &str,
        file: Option<&str>,
    ) -> Result<LineAnnotations, DbError> {
        let mut tx = super::read_tx(&self.0.pool).await?;
        let run = find(&mut tx, revision).await?;
        let Some(run) = run else {
            return Ok(LineAnnotations {
                state: LineAnnotationsState::Idle,
                requested: false,
                completed_lines: 0,
                total_lines: 0,
                detail: None,
                lines: Vec::new(),
            });
        };
        let key = run.to_string();
        let (completed_lines, total_lines, running, queued, attempted, eligible, limited, unlinked):
            (u32, u32, bool, bool, bool, bool, bool, bool) =
            sqlx::query_as("SELECT COALESCE(SUM(json_array_length(b.accepted)),0),
                                   COALESCE(SUM(json_array_length(b.expected)),0),
                                   COALESCE(MAX(j.state IN ('claimed','running')),0),
                                   COALESCE(MAX(j.state IN ('queued','paused')),0),
                                   COALESCE(MAX(j.state IN ('succeeded','failed') OR j.attempt>0),0),
                                   COALESCE(MAX(j.state='queued' AND c.state='linked'
                                       AND (c.paused_until IS NULL OR c.paused_until<=?2)),0),
                                   COALESCE(MAX(j.state='paused'
                                       OR (j.state='queued' AND c.paused_until>?2)),0),
                                   COALESCE(MAX(j.state='queued' AND COALESCE(c.state,'unlinked')<>'linked'),0)
                            FROM line_annotation_batches b LEFT JOIN jobs j ON j.id=b.job_id
                            LEFT JOIN llm_credentials c ON c.user_id=j.payer_id WHERE b.run_id=?1")
                .bind(&key).bind(ts(Timestamp::now())).fetch_one(&mut *tx).await?;
        let requested: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM line_annotation_requests WHERE run_id=? AND user_id=?)",
        )
        .bind(&key)
        .bind(user)
        .fetch_one(&mut *tx)
        .await?;
        let mut lines = Vec::new();
        if let Some(file) = file {
            let rows = sqlx::query(
                "SELECT path, side, accepted FROM line_annotation_batches
                                    WHERE run_id=? AND file=? ORDER BY batch",
            )
            .bind(&key)
            .bind(file)
            .fetch_all(&mut *tx)
            .await?;
            for row in rows {
                let path: String = row.try_get("path")?;
                let side = parse_wire(
                    &row.try_get::<String, _>("side")?,
                    "line_annotation_batches.side",
                )?;
                let accepted: Vec<Explanation> = serde_json::from_str(row.try_get("accepted")?)?;
                lines.extend(accepted.into_iter().map(|line| LineAnnotation {
                    path: path.clone(),
                    side,
                    line: line.line,
                    text: line.text,
                }));
            }
        }
        tx.commit().await?;
        let state = match (running, queued, completed_lines, attempted) {
            (true, _, _, _) => LineAnnotationsState::Running,
            (_, true, _, _) => LineAnnotationsState::Queued,
            (_, _, count, _) if count == total_lines => LineAnnotationsState::Ready,
            (_, _, 0, true) => LineAnnotationsState::Failed,
            (_, _, 0, false) => LineAnnotationsState::Idle,
            _ => LineAnnotationsState::Partial,
        };
        let detail = match (state, eligible, unlinked, limited) {
            (LineAnnotationsState::Queued, false, true, _) => {
                Some("Waiting for a connected LLM provider.")
            }
            (LineAnnotationsState::Queued, false, false, true) => {
                Some("Waiting for the Codex usage limit to reset.")
            }
            _ => None,
        };
        Ok(LineAnnotations {
            state,
            requested,
            completed_lines,
            total_lines,
            detail: detail.map(str::to_owned),
            lines,
        })
    }
}

async fn find(
    tx: &mut Transaction<'_, Sqlite>,
    revision: AnnotationRevision<'_>,
) -> Result<Option<LineAnnotationRunId>, DbError> {
    let id: Option<String> = sqlx::query_scalar(
        "SELECT id FROM line_annotation_runs WHERE tenant_id=? AND pull_request_id=?
                                                AND base_sha=? AND head_sha=? AND language=?",
    )
    .bind(revision.tenant)
    .bind(revision.pr_id)
    .bind(&revision.base.0)
    .bind(&revision.head.0)
    .bind(wire_name(revision.language)?)
    .fetch_optional(&mut **tx)
    .await?;
    id.as_deref()
        .map(|id| parse_wire(id, "line_annotation_runs.id"))
        .transpose()
}

pub(super) async fn accept(
    tx: &mut Transaction<'_, Sqlite>,
    job: JobId,
    output: &Value,
) -> Result<(), DbError> {
    let Some((expected, prior)): Option<(String, String)> =
        sqlx::query_as("SELECT expected, accepted FROM line_annotation_batches WHERE job_id=?")
            .bind(job.to_string())
            .fetch_optional(&mut **tx)
            .await?
    else {
        return Ok(());
    };
    let Ok(result) = ExplainLinesOutput::deserialize(output) else {
        return Ok(());
    };
    let expected: Vec<u32> = serde_json::from_str(&expected)?;
    let prior: Vec<Explanation> = serde_json::from_str(&prior)?;
    let accepted = verified(&expected, prior, result.lines);
    sqlx::query("UPDATE line_annotation_batches SET accepted=? WHERE job_id=?")
        .bind(serde_json::to_string(&accepted)?)
        .bind(job.to_string())
        .execute(&mut **tx)
        .await?;
    Ok(())
}

use serde::Deserialize as _;

fn verified(
    expected: &[u32],
    prior: Vec<Explanation>,
    output: Vec<Explanation>,
) -> Vec<Explanation> {
    let mut new = BTreeMap::new();
    let mut seen = HashSet::new();
    for mut item in output {
        if !seen.insert(item.line) {
            new.remove(&item.line);
            continue;
        }
        let text = item.text.trim();
        if !text.is_empty()
            && text.chars().count() <= 500
            && expected.binary_search(&item.line).is_ok()
        {
            item.text = text.to_owned();
            new.insert(item.line, item);
        }
    }
    new.extend(prior.into_iter().map(|item| (item.line, item)));
    new.into_values().collect()
}

#[cfg(test)]
mod tests {
    use contracts::job::{result::JobOutcome, spec::ReasoningEffort, state::JobState};
    use serde_json::json;

    use crate::repo::{
        DEFAULT_TENANT,
        analyses::testing::{seed_analysis, seed_payer},
        jobs::{ClaimParams, server_result},
    };

    use super::*;

    #[test]
    fn only_expected_unambiguous_explanations_can_fill_missing_anchors() {
        let item = |line, text: &str| Explanation {
            line,
            text: text.to_owned(),
        };
        let lines = verified(
            &[5, 6, 9, 10],
            vec![item(5, "retained")],
            vec![
                item(5, "rewrite"),
                item(6, "  added field "),
                item(7, "context"),
                item(9, "first claim"),
                item(9, "second claim"),
                item(10, " "),
            ],
        );
        assert_eq!(
            lines
                .iter()
                .map(|line| (line.line, line.text.as_str()))
                .collect::<Vec<_>>(),
            vec![(5, "retained"), (6, "added field")]
        );
    }

    #[tokio::test]
    async fn comment_translation_migration_preserves_existing_annotation_batches_and_leases() {
        use crate::repo::{MIGRATIONS, migrate, migration_count_through};

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .in_memory(true)
                    .foreign_keys(true),
            )
            .await
            .unwrap();
        migrate(&pool, migration_count_through(46)).await.unwrap();
        let db = Db::from_pool(pool.clone());
        let analysis = seed_analysis(&db).await.unwrap();
        sqlx::query("INSERT INTO llm_credentials (user_id,tenant_id,state) VALUES ('u1','default','linked')")
            .execute(&pool).await.unwrap();
        let pinned = db.analyses().get(analysis).await.unwrap();
        let revision = AnnotationRevision {
            tenant: DEFAULT_TENANT,
            pr_id: 1,
            base: &pinned.base_sha,
            head: &pinned.head_sha,
            language: LlmLanguage::En,
        };
        let now = Timestamp::now();
        db.line_annotations()
            .request(
                revision,
                "u1",
                vec![AnnotationBatch {
                    file: "one.rs".to_owned(),
                    path: "one.rs".to_owned(),
                    side: LineSide::Head,
                    expected: vec![3],
                    prompt: "fake excerpt".to_owned(),
                }],
                ModelChoice {
                    model: "fake".to_owned(),
                    reasoning_effort: ReasoningEffort::Low,
                },
                json!({}),
                now,
            )
            .await
            .unwrap();
        // Seed the lease as stored by schema 46.
        let job_id: String = sqlx::query_scalar(
            "UPDATE jobs SET state='claimed', attempt=1, spec=json_set(spec,'$.attempt',1),
                 claimed_at=?, lease_expires_at=?, job_token_hash=zeroblob(32)
             WHERE kind='explain_lines' AND state='queued' RETURNING id",
        )
        .bind(ts(now))
        .bind(ts(now + jiff::SignedDuration::from_secs(30)))
        .fetch_one(&pool)
        .await
        .unwrap();
        let claimed = db
            .jobs()
            .get(parse_wire(&job_id, "jobs.id").unwrap())
            .await
            .unwrap();
        let prior = db
            .line_annotations()
            .snapshot(revision, "u1", None)
            .await
            .unwrap();
        migrate(&pool, MIGRATIONS.len()).await.unwrap();
        assert_eq!(db.jobs().get(claimed.id).await.unwrap(), claimed);
        let after = db
            .line_annotations()
            .snapshot(revision, "u1", None)
            .await
            .unwrap();
        assert_eq!(json!(after), json!(prior));
        assert!(
            sqlx::query("PRAGMA foreign_key_check")
                .fetch_all(&pool)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn concurrent_demands_share_batches_and_last_withdrawal_spares_claimed_work() {
        let db = Db::in_memory().await.unwrap();
        let analysis = seed_analysis(&db).await.unwrap();
        seed_payer(&db, "bob").await.unwrap();
        sqlx::query("INSERT INTO llm_credentials (user_id,tenant_id,state) VALUES ('u1','default','linked'),('bob','default','linked')")
            .execute(&db.pool).await.unwrap();
        let pinned = db.analyses().get(analysis).await.unwrap();
        let revision = AnnotationRevision {
            tenant: DEFAULT_TENANT,
            pr_id: 1,
            base: &pinned.base_sha,
            head: &pinned.head_sha,
            language: LlmLanguage::En,
        };
        let now = Timestamp::now();
        let repo = db.line_annotations();
        let request = |user| {
            repo.request(
                revision,
                user,
                ["first.rs", "second.rs"]
                    .into_iter()
                    .map(|path| AnnotationBatch {
                        file: path.to_owned(),
                        path: path.to_owned(),
                        side: LineSide::Head,
                        expected: vec![3],
                        prompt: "fake excerpt".to_owned(),
                    })
                    .collect(),
                ModelChoice {
                    model: format!("fake-{user}"),
                    reasoning_effort: ReasoningEffort::Low,
                },
                json!({}),
                now,
            )
        };
        let (alice, bob) = tokio::join!(request("u1"), request("bob"));
        alice.unwrap();
        bob.unwrap();
        assert_eq!(
            repo.snapshot(revision, "u1", None).await.unwrap().state,
            LineAnnotationsState::Queued
        );
        sqlx::query("UPDATE llm_credentials SET paused_until=? WHERE user_id IN ('u1','bob')")
            .bind(ts(now + jiff::SignedDuration::from_secs(30)))
            .execute(&db.pool)
            .await
            .unwrap();
        let allowance = repo.snapshot(revision, "bob", None).await.unwrap();
        assert_eq!(allowance.state, LineAnnotationsState::Queued);
        assert_eq!(
            allowance.detail.as_deref(),
            Some("Waiting for the Codex usage limit to reset.")
        );
        assert_eq!(
            db.jobs()
                .activity(DEFAULT_TENANT, "u1")
                .await
                .unwrap()
                .jobs
                .len(),
            2
        );
        let payer: String =
            sqlx::query_scalar("SELECT DISTINCT payer_id FROM jobs WHERE kind='explain_lines'")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        let remaining = if payer == "u1" { "bob" } else { "u1" };
        repo.withdraw(revision, &payer, now).await.unwrap();
        let sponsored: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT payer_id,json_extract(spec,'$.payer'),json_extract(spec,'$.model.model')
                FROM jobs WHERE kind='explain_lines' ORDER BY rowid",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(
            sponsored,
            vec![
                (
                    remaining.to_owned(),
                    remaining.to_owned(),
                    format!("fake-{remaining}")
                );
                2
            ]
        );
        assert_eq!(
            repo.snapshot(revision, remaining, None)
                .await
                .unwrap()
                .detail
                .as_deref(),
            Some("Waiting for the Codex usage limit to reset.")
        );
        sqlx::query("UPDATE llm_credentials SET paused_until=NULL WHERE user_id IN ('u1','bob')")
            .execute(&db.pool)
            .await
            .unwrap();
        assert_eq!(
            db.jobs()
                .activity(DEFAULT_TENANT, "u1")
                .await
                .unwrap()
                .jobs
                .len(),
            2
        );
        let job = db
            .jobs()
            .claim_linked(ClaimParams {
                payer_ids: &["u1".to_owned(), "bob".to_owned()],
                job_token_hash: &[0; 32],
                lease_until: now + jiff::SignedDuration::from_secs(30),
                now,
            })
            .await
            .unwrap()
            .unwrap();
        repo.withdraw(revision, remaining, now).await.unwrap();
        assert_eq!(
            db.jobs()
                .activity(DEFAULT_TENANT, "u1")
                .await
                .unwrap()
                .jobs
                .len(),
            1
        );
        assert_eq!(
            db.jobs().get(job.id).await.unwrap().state,
            JobState::Claimed
        );
        db.jobs().complete(&server_result(job.id, job.attempt, JobOutcome::Succeeded {
            output: json!({"lines":[{"line":3,"text":"Added behavior."},{"line":7,"text":"Wrong anchor."}]}),
        }), now).await.unwrap();
        let partial = repo
            .snapshot(revision, "u1", Some("first.rs"))
            .await
            .unwrap();
        assert_eq!(partial.state, LineAnnotationsState::Partial);
        assert_eq!((partial.completed_lines, partial.total_lines), (1, 2));
        assert_eq!(partial.lines[0].line, 3);
        request("u1").await.unwrap();
        assert_eq!(
            db.jobs()
                .activity(DEFAULT_TENANT, "u1")
                .await
                .unwrap()
                .jobs
                .len(),
            1
        );
    }
}

//! Reader-owned analysis requests shared by the PR landing page and the review sections.

use contracts::common::LlmLanguage;
use contracts::ids::{AnalysisId, CommitSha, FlowId};
use contracts::time::Timestamp;
use sqlx::{Sqlite, Transaction};

use super::{
    Db,
    jobs::{ts, wire_name},
};
use crate::error::DbError;

/// One PR head in the reader's language.
#[derive(Clone, Copy, Debug)]
pub struct DemandSubject<'a> {
    /// Tenant owning the admitted PR.
    pub tenant: &'a str,
    /// Database PR id.
    pub pr_id: i64,
    /// Checked GitHub head.
    pub head: &'a CommitSha,
    /// Language of the initial and flow analyses.
    pub language: LlmLanguage,
}

/// A selection held by one reader.
#[derive(Clone, Copy, Debug)]
pub enum DemandKind<'a> {
    /// Initial plan and PR context.
    Initial,
    /// All flows when no flow id is supplied, otherwise an explicit override.
    Flow(Option<&'a FlowId>),
    /// The PR-wide comment assessment.
    Comments,
}

impl DemandKind<'_> {
    fn key(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::Flow(_) => "flow",
            Self::Comments => "comments",
        }
    }

    fn target(self) -> String {
        match self {
            Self::Flow(Some(flow)) => flow.0.clone(),
            _ => String::new(),
        }
    }

    fn language(self, language: LlmLanguage) -> Result<String, DbError> {
        match self {
            Self::Comments => Ok(String::new()),
            _ => wire_name(language),
        }
    }
}

/// Per-reader demand for a PR.
pub struct PrAnalysisDemand<'a>(&'a Db);

impl Db {
    /// Durable root and per-flow checkboxes.
    pub fn pr_analysis_demand(&self) -> PrAnalysisDemand<'_> {
        PrAnalysisDemand(self)
    }
}

pub(super) async fn record_request(
    tx: &mut Transaction<'_, Sqlite>,
    subject: DemandSubject<'_>,
    user: &str,
    kind: DemandKind<'_>,
    requested: bool,
    now: Timestamp,
) -> Result<(), DbError> {
    sqlx::query(
        "INSERT INTO pr_analysis_demand
        (pull_request_id,tenant_id,user_id,head,language,kind,target,requested,updated_at)
        VALUES (?,?,?,?,?,?,?,?,?)
        ON CONFLICT(pull_request_id,head,language,kind,target,user_id) DO UPDATE
        SET requested=excluded.requested, updated_at=excluded.updated_at",
    )
    .bind(subject.pr_id)
    .bind(subject.tenant)
    .bind(user)
    .bind(&subject.head.0)
    .bind(kind.language(subject.language)?)
    .bind(kind.key())
    .bind(kind.target())
    .bind(requested)
    .bind(ts(now))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

impl PrAnalysisDemand<'_> {
    /// Returns whether the reader selected this row, including their all-flows default.
    pub async fn selected(
        &self,
        subject: DemandSubject<'_>,
        user: &str,
        kind: DemandKind<'_>,
    ) -> Result<bool, DbError> {
        let kind_key = kind.key();
        let selected = sqlx::query_scalar(
            "SELECT requested FROM pr_analysis_demand WHERE pull_request_id=? AND tenant_id=? AND head=?
                 AND user_id=? AND language=? AND kind=? AND (target=? OR target='')
             ORDER BY target <> '' DESC LIMIT 1",
        )
        .bind(subject.pr_id).bind(subject.tenant).bind(&subject.head.0)
        .bind(user).bind(kind.language(subject.language)?).bind(kind_key).bind(kind.target())
        .fetch_optional(&self.0.pool).await?;
        Ok(selected.unwrap_or(false))
    }

    /// Changes a selection and reconciles unstarted flows for a known analysis inside the same transaction.
    pub async fn set(
        &self,
        subject: DemandSubject<'_>,
        user: &str,
        kind: DemandKind<'_>,
        requested: bool,
        analysis: Option<AnalysisId>,
        now: Timestamp,
    ) -> Result<(), DbError> {
        let db = self.0;
        let mut tx = super::write_tx(&db.pool).await?;
        let language = kind.language(subject.language)?;
        let kind_key = kind.key();
        let target = kind.target();
        let withdrawing: bool = !requested
            && sqlx::query_scalar(
                "SELECT EXISTS (
            SELECT 1 FROM pr_analysis_demand WHERE pull_request_id=? AND tenant_id=? AND user_id=?
            AND head=? AND language=? AND kind=? AND target=? AND requested=1)",
            )
            .bind(subject.pr_id)
            .bind(subject.tenant)
            .bind(user)
            .bind(&subject.head.0)
            .bind(&language)
            .bind(kind_key)
            .bind(&target)
            .fetch_one(&mut *tx)
            .await?;
        if matches!(kind, DemandKind::Flow(None)) {
            sqlx::query(
                "DELETE FROM pr_analysis_demand WHERE pull_request_id=? AND tenant_id=?
                AND head=? AND language=? AND kind='flow' AND target<>'' AND user_id=?",
            )
            .bind(subject.pr_id)
            .bind(subject.tenant)
            .bind(&subject.head.0)
            .bind(&language)
            .bind(user)
            .execute(&mut *tx)
            .await?;
        }
        record_request(&mut tx, subject, user, kind, requested, now).await?;
        if let (DemandKind::Flow(flow), Some(id)) = (kind, analysis) {
            reconcile(&mut tx, id, flow, now).await?;
            if requested {
                if let Some(flow) = flow {
                    let changed = sqlx::query("UPDATE flow_work AS w SET requested_at=?1
                        WHERE analysis_id=?2 AND flow_id=?3 AND requested_at IS NOT NULL
                          AND NOT EXISTS (SELECT 1 FROM documents d WHERE d.analysis_id=?2 AND d.kind='flow' AND d.key=?3)")
                        .bind(ts(now)).bind(id.to_string()).bind(&flow.0).execute(&mut *tx).await?;
                    if changed.rows_affected() != 0 {
                        super::flow_work::demanded(&mut tx, id, flow, now).await?;
                    }
                } else {
                    sqlx::query("UPDATE analyses SET state='running' WHERE id=?1 AND state='finished'
                        AND EXISTS (SELECT 1 FROM flow_work w WHERE w.analysis_id=?1 AND w.requested_at IS NOT NULL
                           AND NOT EXISTS (SELECT 1 FROM documents d WHERE d.analysis_id=?1 AND d.kind='flow' AND d.key=w.flow_id))")
                        .bind(id.to_string()).execute(&mut *tx).await?;
                }
            }
        }
        if withdrawing {
            match (kind, analysis) {
                (DemandKind::Initial, Some(id)) => {
                    withdraw_initial(&mut tx, subject, &language, id, now).await?
                }
                (DemandKind::Comments, _) => withdraw_comments(&mut tx, subject, now).await?,
                _ => {}
            }
        }
        tx.commit().await?;
        db.job_changes.publish(subject.tenant);
        Ok(())
    }

    /// Applies selections made before a plan existed, once. Safe on restart after storing the plan.
    pub async fn apply_to_new_plan(&self, id: AnalysisId, now: Timestamp) -> Result<(), DbError> {
        let mut tx = super::write_tx(&self.0.pool).await?;
        let loaded: bool = sqlx::query_scalar("SELECT flow_demand_loaded FROM analyses WHERE id=?")
            .bind(id.to_string())
            .fetch_one(&mut *tx)
            .await?;
        if !loaded {
            reconcile(&mut tx, id, None, now).await?;
            sqlx::query("UPDATE analyses SET flow_demand_loaded=1 WHERE id=?")
                .bind(id.to_string())
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Whether a runner has ever claimed a plan or PR-context job.
    pub async fn initial_started(&self, id: AnalysisId) -> Result<bool, DbError> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE analysis_id=?
            AND kind IN ('plan','pr_context') AND attempt>0)",
        )
        .bind(id.to_string())
        .fetch_one(&self.0.pool)
        .await?)
    }

    /// Joins only a live PR-wide pass for the requested head.
    pub async fn join_comments(
        &self,
        subject: DemandSubject<'_>,
        user: &str,
        now: Timestamp,
    ) -> Result<bool, DbError> {
        let mut tx = super::write_tx(&self.0.pool).await?;
        let running: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM comment_passes
                WHERE tenant_id=? AND pull_request_id=? AND head=?
                  AND cause IN ('opened','read','watch') AND state IN ('queued','running'))",
        )
        .bind(subject.tenant)
        .bind(subject.pr_id)
        .bind(&subject.head.0)
        .fetch_one(&mut *tx)
        .await?;
        if running {
            record_request(&mut tx, subject, user, DemandKind::Comments, true, now).await?;
        }
        tx.commit().await?;
        Ok(running)
    }

    /// Whether a PR-wide assessment is running, waiting, or has ever been claimed in its current pass.
    pub async fn comment_progress(
        &self,
        subject: DemandSubject<'_>,
    ) -> Result<(bool, bool, bool), DbError> {
        Ok(sqlx::query_as("SELECT COALESCE(MAX(j.state IN ('claimed','running')),0),
            COALESCE(MAX(j.state IN ('queued','paused')),0), COALESCE(MAX(j.attempt>0),0)
            FROM comment_passes p JOIN jobs j ON (j.pass_id=p.id OR j.assessment_pass_id=p.id)
            WHERE p.pull_request_id=? AND p.tenant_id=? AND p.head=? AND p.state IN ('queued','running')
              AND p.cause IN ('opened','read','watch')")
            .bind(subject.pr_id).bind(subject.tenant).bind(&subject.head.0).fetch_one(&self.0.pool).await?)
    }
}

async fn withdraw_initial(
    tx: &mut Transaction<'_, Sqlite>,
    subject: DemandSubject<'_>,
    language: &str,
    id: AnalysisId,
    now: Timestamp,
) -> Result<(), DbError> {
    let id = id.to_string();
    let cancelled = sqlx::query("UPDATE analyses AS a
        SET state='cancelled', finished_at=?1, user_paused_at=NULL, user_paused_by=NULL, paused_until=NULL
        WHERE a.id=?2 AND a.tenant_id=?3 AND a.pull_request_id=?4 AND a.head_sha=?5 AND a.language=?6
          AND a.state IN ('planning','running','paused') AND a.finished_at IS NULL
          AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.analysis_id=a.id AND j.kind IN ('plan','pr_context') AND j.attempt>0)
          AND EXISTS (SELECT 1 FROM pr_analysis_demand w WHERE w.pull_request_id=?4 AND w.head=?5 AND w.language=?6
                      AND w.kind='initial' AND w.user_id=a.created_by)
          AND NOT EXISTS (SELECT 1 FROM pr_analysis_demand w WHERE w.pull_request_id=?4 AND w.head=?5 AND w.language=?6
                          AND w.kind='initial' AND w.requested=1)")
        .bind(ts(now)).bind(&id).bind(subject.tenant).bind(subject.pr_id).bind(&subject.head.0)
        .bind(language).execute(&mut **tx).await?.rows_affected();
    if cancelled > 0 {
        let jobs = sqlx::query(
            "SELECT id,attempt FROM jobs WHERE analysis_id=? AND state='queued' AND attempt=0",
        )
        .bind(&id)
        .fetch_all(&mut **tx)
        .await?;
        super::flow_work::withdraw(tx, jobs, now).await?;
    }
    Ok(())
}

async fn withdraw_comments(
    tx: &mut Transaction<'_, Sqlite>,
    subject: DemandSubject<'_>,
    now: Timestamp,
) -> Result<(), DbError> {
    let queued = sqlx::query("SELECT j.id,j.attempt FROM comment_passes p
        JOIN jobs j ON (j.pass_id=p.id OR j.assessment_pass_id=p.id)
        WHERE p.pull_request_id=?1 AND p.tenant_id=?2 AND p.head=?3 AND p.cause='opened'
          AND p.state IN ('queued','running') AND j.state='queued' AND j.attempt=0
          AND NOT EXISTS (SELECT 1 FROM jobs r WHERE (r.pass_id=p.id OR r.assessment_pass_id=p.id) AND r.attempt>0)
          AND NOT EXISTS (SELECT 1 FROM pr_watches w WHERE w.pull_request_id=?1 AND w.state NOT IN ('paused','ended'))
          AND EXISTS (SELECT 1 FROM pr_analysis_demand w WHERE w.pull_request_id=?1 AND w.head=?3
                      AND w.kind='comments' AND w.user_id=p.user_id)
          AND NOT EXISTS (SELECT 1 FROM pr_analysis_demand w WHERE w.pull_request_id=?1 AND w.head=?3
                          AND w.kind='comments' AND w.requested=1)")
        .bind(subject.pr_id).bind(subject.tenant).bind(&subject.head.0).fetch_all(&mut **tx).await?;
    super::flow_work::withdraw(tx, queued, now).await?;
    Ok(())
}

async fn reconcile(
    tx: &mut Transaction<'_, Sqlite>,
    id: AnalysisId,
    flow: Option<&FlowId>,
    now: Timestamp,
) -> Result<(), DbError> {
    let id = id.to_string();
    sqlx::query(
        "WITH planned AS (
             SELECT a.tenant_id, a.id, a.pull_request_id, a.language, a.head_sha,
                    json_extract(f.value,'$.id') AS flow_id
             FROM analyses a JOIN documents d ON d.analysis_id=a.id, json_each(d.body,'$.flows') f
             WHERE a.id=?1 AND d.kind='plan' AND d.key='' AND (?2 IS NULL OR json_extract(f.value,'$.id')=?2)
         ), wanted AS (
             SELECT p.tenant_id, p.id, p.flow_id, EXISTS (
                 SELECT 1 FROM pr_analysis_demand w
                 WHERE w.pull_request_id=p.pull_request_id AND w.tenant_id=p.tenant_id AND w.head=p.head_sha
                   AND w.language=p.language AND w.kind='flow' AND w.requested=1 AND
                   (w.target=p.flow_id OR (w.target='' AND NOT EXISTS (
                     SELECT 1 FROM pr_analysis_demand x WHERE x.pull_request_id=w.pull_request_id AND x.head=w.head
                       AND x.language=w.language AND x.kind='flow' AND x.user_id=w.user_id AND x.target=p.flow_id AND x.requested=0
                   )))
             ) AS requested FROM planned p WHERE NOT EXISTS (
                 SELECT 1 FROM documents done WHERE done.analysis_id=p.id AND done.kind='flow' AND done.key=p.flow_id
             )
         )
         INSERT INTO flow_work (tenant_id,analysis_id,flow_id,requested_at)
         SELECT tenant_id,id,flow_id,CASE WHEN requested THEN ?3 END FROM wanted WHERE true
         ON CONFLICT(analysis_id,flow_id) DO UPDATE SET requested_at=
             CASE WHEN excluded.requested_at IS NOT NULL OR flow_work.legacy_request=1
                  THEN COALESCE(flow_work.requested_at,excluded.requested_at) END",
    )
    .bind(&id).bind(flow.map(|flow| flow.0.as_str())).bind(ts(now)).execute(&mut **tx).await?;
    let queued = sqlx::query(
        "SELECT j.id,j.attempt FROM jobs j JOIN analyses a ON a.id=j.analysis_id
         WHERE j.analysis_id=?1 AND j.kind='analyse_flow' AND j.state='queued' AND j.attempt=0
           AND a.background_analysis=0 AND (?2 IS NULL OR j.flow_id=?2)
           AND NOT EXISTS (SELECT 1 FROM flow_work w WHERE w.analysis_id=a.id AND w.flow_id=j.flow_id AND w.requested_at IS NOT NULL)",
    )
    .bind(&id).bind(flow.map(|flow| flow.0.as_str())).fetch_all(&mut **tx).await?;
    super::flow_work::withdraw(tx, queued, now).await?;
    Ok(())
}

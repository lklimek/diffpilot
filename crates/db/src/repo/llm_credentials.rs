//! Per-user gateway-observed connection status, usage pauses and last-call outcomes; no provider secrets.

use contracts::ids::UserId;
use contracts::job::result::{
    JobFailureKind, LlmCallDiagnostic, LlmCallOutcome, LlmCallStatus, LlmErrorCode,
};
use contracts::time::Timestamp;
use sqlx::sqlite::{SqliteQueryResult, SqliteRow};
use sqlx::{Row, SqlitePool};

use crate::error::DbError;
use crate::repo::jobs::{parse_ts, ts};
use crate::repo::settings::CallFailure;

/// Access to LLM credentials.
#[derive(Debug)]
pub struct LlmCredentials<'a> {
    pub(crate) pool: &'a SqlitePool,
}

/// A stored credential reference with its status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialRecord {
    /// The credential.
    pub payer: UserId,
    /// Whether this account can supply a runner credential.
    pub linked: bool,
    /// The gateway must reconcile a usage limit before another claim.
    pub quota_sync_pending: bool,
    /// Paused by a usage limit until then.
    pub paused_until: Option<Timestamp>,
    /// Unusable since then (refresh failed; the owner must sign in again).
    pub unusable_since: Option<Timestamp>,
    /// Outcome of the last call made with it.
    pub last_call: Option<LlmCallOutcome>,
}

impl CredentialRecord {
    /// Temporary claim blockers shared by queued jobs and waiting payers.
    pub fn claims_paused(&self, now: Timestamp) -> bool {
        self.quota_sync_pending || self.paused_until.is_some_and(|until| until > now)
    }
}

fn optional_ts(row: &SqliteRow, column: &'static str) -> Result<Option<Timestamp>, DbError> {
    row.try_get::<Option<String>, _>(column)?
        .map(|at| parse_ts(&at, column))
        .transpose()
}

fn diagnostic_call_failure(diagnostic: LlmCallDiagnostic) -> CallFailure {
    match diagnostic.code {
        LlmErrorCode::ModelUnavailable => CallFailure::Failed(JobFailureKind::ModelUnavailable),
        LlmErrorCode::QuotaExceeded => CallFailure::UsageLimited,
        LlmErrorCode::AuthFailed => CallFailure::Failed(JobFailureKind::CredentialRelink),
        LlmErrorCode::Timeout => CallFailure::Failed(JobFailureKind::Timeout),
        LlmErrorCode::InvalidJsonSchema => CallFailure::Failed(JobFailureKind::InvalidJsonSchema),
        LlmErrorCode::InvalidRequest => CallFailure::Failed(JobFailureKind::UpstreamRejected),
        LlmErrorCode::OutputNotJson => CallFailure::Failed(JobFailureKind::OutputNotJson),
        LlmErrorCode::AskCompactionUnconfirmed => {
            CallFailure::Failed(JobFailureKind::AskCompactionUnconfirmed)
        }
        LlmErrorCode::WorkerUnavailable => CallFailure::Failed(JobFailureKind::WorkerUnavailable),
        LlmErrorCode::Configuration => CallFailure::Failed(JobFailureKind::Configuration),
        LlmErrorCode::PermissionDenied
        | LlmErrorCode::RateLimited
        | LlmErrorCode::ContextLengthExceeded
        | LlmErrorCode::UpstreamServerError
        | LlmErrorCode::UpstreamUnavailable
        | LlmErrorCode::Unknown => CallFailure::Failed(JobFailureKind::ProviderFailed),
    }
}

pub(crate) fn last_call_from_row(row: &SqliteRow) -> Result<Option<LlmCallOutcome>, DbError> {
    let Some(at) = optional_ts(row, "last_call_at")? else {
        return Ok(None);
    };
    let ok: bool = row.try_get("last_call_ok")?;
    let status = if ok {
        LlmCallStatus::Working
    } else {
        LlmCallStatus::NotWorking {
            message: row
                .try_get::<Option<String>, _>("last_call_message")?
                .unwrap_or_default(),
            diagnostic: None,
        }
    };
    Ok(Some(LlmCallOutcome { at, status }))
}

fn updated(result: SqliteQueryResult) -> Result<(), DbError> {
    if result.rows_affected() == 0 {
        return Err(DbError::NotFound);
    }
    Ok(())
}

/// Local link and quota version observed before a Settings request to the gateway.
#[derive(Debug)]
pub struct StatusRead {
    user: String,
    before: Option<(u32, i64)>,
}

/// A short reservation for one gateway status read, invalidated by a new limit or a retry.
#[derive(Debug)]
pub struct QuotaSync {
    user: String,
    /// Link that must be covered by the gateway observation.
    pub generation: u32,
    version: i64,
}

impl LlmCredentials<'_> {
    /// Payers linked by the gateway; runner claims cannot create or revive credentials.
    pub async fn linked_payers(&self) -> Result<Vec<String>, DbError> {
        Ok(self.claim_payers(Timestamp::now()).await?.0)
    }

    /// The ordinary payer lookup also finds the oldest due check for queued work.
    pub async fn claim_payers(
        &self,
        now: Timestamp,
    ) -> Result<(Vec<String>, Option<UserId>), DbError> {
        let mut tx = super::read_tx(self.pool).await?;
        let users: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT user_id, CASE WHEN quota_sync_due <= ? THEN
                CASE WHEN EXISTS (SELECT 1 FROM jobs j WHERE j.payer_id=c.user_id AND j.state='queued')
                    THEN quota_sync_due END END
             FROM llm_credentials c WHERE state='linked' ORDER BY user_id",
        )
        .bind(ts(now))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let due = users
            .iter()
            .filter_map(|(id, due)| Some((due.as_ref()?, id)))
            .min()
            .map(|(_, id)| UserId(id.clone()));
        Ok((users.into_iter().map(|(id, _)| id).collect(), due))
    }

    /// Reserve a single due check. A disconnected caller leaves a bounded retry delay.
    pub async fn reserve_quota_sync(
        &self,
        user: &str,
        now: Timestamp,
        retry: Timestamp,
    ) -> Result<Option<QuotaSync>, DbError> {
        let mut tx = super::write_tx(self.pool).await?;
        let row: Option<(u32, i64)> = sqlx::query_as(
            "UPDATE llm_credentials SET quota_sync_due=?, quota_sync_version=quota_sync_version+1
             WHERE user_id=? AND state='linked' AND quota_sync_due<=?
             RETURNING link_generation, quota_sync_version",
        )
        .bind(ts(retry))
        .bind(user)
        .bind(ts(now))
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row.map(|(generation, version)| QuotaSync {
            user: user.to_owned(),
            generation,
            version,
        }))
    }

    /// Apply a current observation and clear its admission hold in the same transaction.
    pub async fn reconcile_quota(
        &self,
        check: QuotaSync,
        status: &contracts::gateway::CredentialStatus,
    ) -> Result<(), DbError> {
        if status.telemetry.link_generation.unwrap_or_default() < check.generation {
            return Ok(());
        }
        let mut tx = super::write_tx(self.pool).await?;
        let tenant: Option<String> = sqlx::query_scalar(
            "UPDATE llm_credentials SET quota_sync_due=NULL
             WHERE user_id=? AND state='linked' AND link_generation=? AND quota_sync_version=?
             AND quota_sync_due IS NOT NULL RETURNING tenant_id",
        )
        .bind(&check.user)
        .bind(check.generation)
        .bind(check.version)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(tenant) = tenant {
            let read = StatusRead {
                user: check.user,
                before: Some((check.generation, check.version)),
            };
            Self::merge_status(&mut tx, &tenant, read, status).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Removes local status after an explicit gateway unlink; this never revokes an upstream credential.
    pub async fn remove_status(&self, user: &str) -> Result<bool, DbError> {
        let mut tx = super::write_tx(self.pool).await?;
        let removed = sqlx::query("DELETE FROM llm_credentials WHERE user_id=?")
            .bind(user)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(removed)
    }

    /// Snapshot the link before network I/O. A concurrent settlement can invalidate the read.
    pub async fn begin_status_read(&self, user: &str) -> Result<StatusRead, DbError> {
        let before = sqlx::query_as(
            "SELECT link_generation, quota_sync_version FROM llm_credentials WHERE user_id=?",
        )
        .bind(user)
        .fetch_optional(self.pool)
        .await?;
        Ok(StatusRead {
            user: user.to_owned(),
            before,
        })
    }

    /// Store a status already in hand. For a remote read, take the snapshot before requesting it.
    pub async fn put_status(
        &self,
        tenant: &str,
        user: &str,
        status: &contracts::gateway::CredentialStatus,
    ) -> Result<(), DbError> {
        self.finish_status_read(tenant, self.begin_status_read(user).await?, status)
            .await
    }

    /// Merge current-link observations, discarding the old account's quota and health on replacement.
    pub async fn finish_status_read(
        &self,
        tenant: &str,
        read: StatusRead,
        status: &contracts::gateway::CredentialStatus,
    ) -> Result<(), DbError> {
        let mut tx = super::write_tx(self.pool).await?;
        Self::merge_status(&mut tx, tenant, read, status).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn merge_status(
        tx: &mut sqlx::SqliteConnection,
        tenant: &str,
        read: StatusRead,
        status: &contracts::gateway::CredentialStatus,
    ) -> Result<(), DbError> {
        let user = &read.user;
        let generation = status.telemetry.link_generation.unwrap_or_default();
        let replaced: Option<(u32, i64)> = sqlx::query_as(
            "DELETE FROM llm_credentials WHERE user_id=? AND link_generation<?
             RETURNING link_generation, quota_sync_version",
        )
        .bind(user)
        .bind(generation)
        .fetch_optional(&mut *tx)
        .await?;
        // A limit may have arrived after the replacement's snapshot but before this write.
        // Recheck the new account before releasing work instead of copying the previous pause.
        let recheck = replaced.is_some() && replaced != read.before;
        let (incoming_at, incoming_ok, incoming_message, incoming_failure) = match &status.last_call
        {
            Some(call) => match &call.status {
                LlmCallStatus::Working => (Some(ts(call.at)), Some(true), None, None),
                LlmCallStatus::NotWorking {
                    message,
                    diagnostic,
                } => {
                    let failure = diagnostic
                        .filter(LlmCallDiagnostic::is_valid)
                        .map(|diag| diagnostic_call_failure(diag).wire());
                    (
                        Some(ts(call.at)),
                        Some(false),
                        Some(message.as_str()),
                        failure,
                    )
                }
            },
            None => (None, None, None, None),
        };
        sqlx::query(
            "INSERT INTO llm_credentials(user_id,tenant_id,state,relink_reason,plan,label,paused_until,last_call_at,last_call_ok,last_call_message,last_call_failure,link_generation,quota_sync_due,mode)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)
             ON CONFLICT(user_id) DO UPDATE SET
                mode=excluded.mode,
                state=excluded.state,
                relink_reason=excluded.relink_reason,
                plan=excluded.plan,
                label=excluded.label,
                paused_until=CASE WHEN excluded.paused_until IS NULL THEN llm_credentials.paused_until
                    ELSE MAX(COALESCE(llm_credentials.paused_until,excluded.paused_until),excluded.paused_until) END,
                last_call_at=CASE WHEN excluded.last_call_at>COALESCE(llm_credentials.last_call_at,'')
                    THEN excluded.last_call_at ELSE llm_credentials.last_call_at END,
                last_call_ok=CASE WHEN excluded.last_call_at>COALESCE(llm_credentials.last_call_at,'')
                    THEN excluded.last_call_ok ELSE llm_credentials.last_call_ok END,
                last_call_message=CASE WHEN excluded.last_call_at>COALESCE(llm_credentials.last_call_at,'')
                    THEN excluded.last_call_message ELSE llm_credentials.last_call_message END,
                last_call_failure=CASE WHEN excluded.last_call_at>COALESCE(llm_credentials.last_call_at,'')
                    THEN excluded.last_call_failure ELSE llm_credentials.last_call_failure END
             WHERE excluded.link_generation = llm_credentials.link_generation",
        )
        .bind(user)
        .bind(tenant)
        .bind(crate::repo::jobs::wire_name(status.state)?)
        .bind(
            status
                .relink_reason
                .map(crate::repo::jobs::wire_name)
                .transpose()?,
        )
        .bind(&status.plan)
        .bind(&status.label)
        .bind(status.paused_until.map(ts))
        .bind(incoming_at)
        .bind(incoming_ok)
        .bind(incoming_message)
        .bind(incoming_failure)
        .bind(generation)
        .bind(recheck.then(|| ts(Timestamp::now())))
        .bind(crate::repo::jobs::wire_name(status.mode)?)
        .execute(&mut *tx)
        .await?;
        Ok(())
    }

    /// Reads a user's common connection status; gateway rotation state is stored elsewhere.
    pub async fn status(
        &self,
        user: &str,
    ) -> Result<Option<contracts::gateway::CredentialStatus>, DbError> {
        let mut tx = super::read_tx(self.pool).await?;
        let row = sqlx::query("SELECT * FROM llm_credentials WHERE user_id=?")
            .bind(user)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        row.map(|r| {
            Ok(contracts::gateway::CredentialStatus {
                telemetry: contracts::gateway::CredentialTelemetry {
                    link_generation: Some(r.try_get::<u32, _>("link_generation")?)
                        .filter(|&g| g != 0),
                    ..Default::default()
                },
                challenge: None,
                mode: crate::repo::jobs::parse_wire(
                    &r.try_get::<String, _>("mode")?,
                    "llm_credentials.mode",
                )?,
                state: crate::repo::jobs::parse_wire(
                    &r.try_get::<String, _>("state")?,
                    "llm_credentials.state",
                )?,
                relink_reason: r
                    .try_get::<Option<String>, _>("relink_reason")?
                    .map(|s| crate::repo::jobs::parse_wire(&s, "llm_credentials.relink_reason"))
                    .transpose()?,
                plan: r.try_get("plan")?,
                label: r.try_get("label")?,
                paused_until: optional_ts(&r, "paused_until")?,
                last_call: last_call_from_row(&r)?,
            })
        })
        .transpose()
    }

    /// Seeds safe payer status in isolated test databases.
    #[cfg(any(test, feature = "test-util"))]
    pub async fn register(
        &self,
        tenant_id: &str,
        credential: &UserId,
        usable: bool,
        now: Timestamp,
    ) -> Result<(), DbError> {
        let mut tx = super::write_tx(self.pool).await?;
        sqlx::query(
            "INSERT INTO llm_credentials (user_id, tenant_id, state, relink_reason, relink_needed_at)
             VALUES (?1, ?2, CASE WHEN ?3 THEN 'linked' ELSE 'relink_needed' END,
                 CASE WHEN ?3 THEN NULL ELSE 'terminal' END, ?4)
             ON CONFLICT (user_id) DO UPDATE SET state = excluded.state, relink_reason = excluded.relink_reason,
                 relink_needed_at = CASE WHEN ?4 IS NULL THEN NULL ELSE COALESCE(relink_needed_at, ?4) END",
        )
        .bind(&credential.0)
        .bind(tenant_id)
        .bind(usable)
        .bind((!usable).then(|| ts(now)))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// A credential.
    pub async fn get(&self, id: &str) -> Result<CredentialRecord, DbError> {
        let mut tx = super::read_tx(self.pool).await?;
        let row = sqlx::query(
            "SELECT user_id AS id, state, quota_sync_due IS NOT NULL AS quota_sync_pending, paused_until, relink_needed_at AS unusable_since, last_call_at, last_call_ok, last_call_message
             FROM llm_credentials WHERE user_id = ?",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(CredentialRecord {
            payer: contracts::ids::UserId(row.try_get("id")?),
            linked: row.try_get::<&str, _>("state")? == "linked",
            quota_sync_pending: row.try_get("quota_sync_pending")?,
            paused_until: optional_ts(&row, "paused_until")?,
            unusable_since: optional_ts(&row, "unusable_since")?,
            last_call: last_call_from_row(&row)?,
        })
    }

    /// Records the outcome of a call made with the credential.
    pub async fn record_call(&self, id: &str, outcome: &LlmCallOutcome) -> Result<(), DbError> {
        let mut tx = super::write_tx(self.pool).await?;
        let (ok, message) = match &outcome.status {
            LlmCallStatus::Working => (true, None),
            LlmCallStatus::NotWorking { message, .. } => (false, Some(message.as_str())),
        };
        updated(
            sqlx::query(
                "UPDATE llm_credentials SET last_call_at = ?, last_call_ok = ?, last_call_message = ?,
                     last_call_failure = NULL WHERE user_id = ?",
            )
            .bind(ts(outcome.at))
            .bind(ok)
            .bind(message)
            .bind(id)
            .execute(&mut *tx)
            .await?,
        )?;
        tx.commit().await?;
        Ok(())
    }

    /// Pauses the credential until the usage limit resets.
    pub async fn pause(&self, id: &str, until: Timestamp) -> Result<(), DbError> {
        let mut tx = super::write_tx(self.pool).await?;
        updated(
            sqlx::query("UPDATE llm_credentials SET paused_until = ? WHERE user_id = ?")
                .bind(ts(until))
                .bind(id)
                .execute(&mut *tx)
                .await?,
        )?;
        tx.commit().await?;
        Ok(())
    }

    /// Marks the credential unusable.
    pub async fn mark_unusable(&self, id: &str, now: Timestamp) -> Result<(), DbError> {
        let mut tx = super::write_tx(self.pool).await?;
        updated(
            sqlx::query(
                "UPDATE llm_credentials SET state = 'relink_needed', relink_reason = 'terminal', relink_needed_at = COALESCE(relink_needed_at, ?) WHERE user_id = ?",
            )
            .bind(ts(now))
            .bind(id)
            .execute(&mut *tx)
            .await?,
        )?;
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::repo::Db;

    fn at(minute: u32) -> Timestamp {
        format!("2026-11-16T12:{minute:02}:00Z")
            .parse::<Timestamp>()
            .expect("time")
    }

    async fn fixture() -> Db {
        let db = Db::in_memory().await.unwrap();
        sqlx::query("INSERT INTO users(id,github_id,login,created_at,updated_at) VALUES ('c1',1,'c1','t','t'),('c2',2,'c2','t','t')").execute(&db.pool).await.unwrap();
        db
    }

    fn credential(id: &str) -> UserId {
        contracts::ids::UserId(id.to_owned())
    }

    #[tokio::test]
    async fn register_tracks_usability_and_keeps_the_first_unusable_time() {
        let db = fixture().await;
        let credentials = db.llm_credentials();
        credentials
            .register("default", &credential("c1"), true, at(1))
            .await
            .expect("register");
        let record = credentials.get("c1").await.expect("get");
        assert_eq!(record.payer, credential("c1"));
        assert_eq!(record.unusable_since, None);
        assert_eq!(record.last_call, None);
        credentials
            .register("default", &credential("c1"), false, at(2))
            .await
            .expect("unusable");
        credentials
            .register("default", &credential("c1"), false, at(3))
            .await
            .expect("still unusable");
        assert_eq!(
            credentials.get("c1").await.expect("get").unusable_since,
            Some(at(2))
        );
        credentials
            .register("default", &credential("c1"), true, at(4))
            .await
            .expect("usable again");
        assert_eq!(
            credentials.get("c1").await.expect("get").unusable_since,
            None
        );
        credentials.mark_unusable("c1", at(5)).await.expect("mark");
        credentials.pause("c1", at(30)).await.expect("pause");
        let record = credentials.get("c1").await.expect("get");
        assert_eq!(record.unusable_since, Some(at(5)));
        assert_eq!(record.paused_until, Some(at(30)));
        assert!(matches!(
            credentials.pause("missing", at(30)).await,
            Err(DbError::NotFound)
        ));
    }

    #[tokio::test]
    async fn last_call_is_private_to_the_payer() {
        let db = fixture().await;
        let credentials = db.llm_credentials();
        assert_eq!(credentials.status("c1").await.unwrap(), None);
        for id in ["c1", "c2"] {
            credentials
                .register("default", &credential(id), true, at(0))
                .await
                .expect("register");
        }
        let failed = LlmCallOutcome {
            at: at(9),
            status: LlmCallStatus::NotWorking {
                message: "The sign-in expired.".to_owned(),
                diagnostic: None,
            },
        };
        credentials
            .record_call(
                "c1",
                &LlmCallOutcome {
                    at: at(5),
                    status: LlmCallStatus::Working,
                },
            )
            .await
            .expect("record");
        credentials
            .record_call("c2", &failed)
            .await
            .expect("record");
        assert_eq!(
            credentials.get("c2").await.expect("last").last_call,
            Some(failed.clone())
        );
        assert_eq!(
            credentials.get("c2").await.expect("get").last_call,
            Some(failed)
        );
        assert!(matches!(
            credentials
                .get("c1")
                .await
                .unwrap()
                .last_call
                .unwrap()
                .status,
            LlmCallStatus::Working
        ));
        assert!(matches!(
            credentials
                .record_call(
                    "missing",
                    &LlmCallOutcome {
                        at: at(1),
                        status: LlmCallStatus::Working
                    }
                )
                .await,
            Err(DbError::NotFound)
        ));
    }

    #[tokio::test]
    async fn completions_and_gateway_syncs_never_cross_attribute_concurrent_errors() {
        use crate::repo::analyses::testing::{job_spec, seed_analysis};
        use crate::repo::jobs::{ClaimParams, JobStage, NewJob};
        use contracts::agent::JobKind;
        use contracts::gateway::{CredentialMode, CredentialState, CredentialStatus};
        use contracts::job::result::{JobOutcome, JobResult, LlmCallDiagnostic, UpstreamErrorCode};
        use contracts::job::spec::JobPriority;

        let db = Db::in_memory().await.unwrap();
        let analysis = seed_analysis(&db).await.unwrap();
        let credentials = db.llm_credentials();
        let status_with = |generation, last_call| CredentialStatus {
            telemetry: contracts::gateway::CredentialTelemetry {
                link_generation: Some(generation),
                ..Default::default()
            },
            challenge: None,
            mode: CredentialMode::ChatgptPlan,
            state: CredentialState::Linked,
            relink_reason: None,
            label: Some("u1@example.invalid".into()),
            plan: Some("plus".into()),
            paused_until: None,
            last_call,
        };
        credentials
            .put_status("default", "u1", &status_with(1, None))
            .await
            .unwrap();

        // 1. Ordinary completion without an llm_call persists cleanly (no missing claimed_at column).
        let mut spec0 = job_spec(analysis, JobKind::Plan);
        spec0.payer = UserId("u1".into());
        let job0 = db
            .jobs()
            .enqueue(
                NewJob {
                    spec: spec0,
                    priority: JobPriority::Batch,
                    stage: JobStage::Plan { batch: 0 },
                    generation: 0,
                },
                "2026-12-18T10:00:00Z".parse().unwrap(),
            )
            .await
            .unwrap()
            .id;
        db.jobs()
            .claim(ClaimParams {
                payer_ids: &["u1".to_owned()],
                job_token_hash: b"hash-0",
                now: "2026-12-18T10:00:01Z".parse().unwrap(),
                lease_until: "2026-12-18T10:05:00Z".parse().unwrap(),
            })
            .await
            .unwrap()
            .unwrap();
        db.jobs()
            .complete(
                &JobResult {
                    assessment: None,
                    report: None,
                    job_id: job0,
                    attempt: 1,
                    outcome: JobOutcome::Cancelled,
                    session: None,
                    usage: None,
                    skills_commit: None,
                    llm_call: None,
                },
                "2026-12-18T10:00:02Z".parse().unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            db.settings().last_call("default", "u1").await.unwrap(),
            None
        );

        let diag = LlmCallDiagnostic::from_upstream(Some(400), Some("model_unavailable"));
        assert_eq!(
            diag.upstream_code,
            Some(UpstreamErrorCode::ModelUnavailable)
        );

        // 2. Concurrent order A: Job B starts, Test A fails with model_unavailable at t=10:01:02,
        //    then Job B finishes at t=10:01:05 with ProviderFailed. Job B must NOT inherit Test A's cause.
        let mut spec1 = job_spec(analysis, JobKind::Plan);
        spec1.payer = UserId("u1".into());
        let job1 = db
            .jobs()
            .enqueue(
                NewJob {
                    spec: spec1,
                    priority: JobPriority::Batch,
                    stage: JobStage::Plan { batch: 1 },
                    generation: 0,
                },
                "2026-12-18T10:00:50Z".parse().unwrap(),
            )
            .await
            .unwrap()
            .id;
        db.jobs()
            .claim(ClaimParams {
                payer_ids: &["u1".to_owned()],
                job_token_hash: b"hash-1",
                now: "2026-12-18T10:01:00Z".parse().unwrap(),
                lease_until: "2026-12-18T10:05:00Z".parse().unwrap(),
            })
            .await
            .unwrap()
            .unwrap();
        let test_a_call = LlmCallOutcome {
            at: "2026-12-18T10:01:02Z".parse().unwrap(),
            status: LlmCallStatus::from_diagnostic(diag),
        };
        credentials
            .put_status("default", "u1", &status_with(1, Some(test_a_call.clone())))
            .await
            .unwrap();
        let after_test_a = db
            .settings()
            .last_call("default", "u1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            after_test_a.failure,
            Some(CallFailure::Failed(JobFailureKind::ModelUnavailable))
        );
        let run_result = JobResult {
            assessment: None,
            report: None,
            job_id: job1,
            attempt: 1,
            outcome: JobOutcome::Failed {
                kind: JobFailureKind::ProviderFailed,
                message: "stream interrupted".into(),
            },
            session: None,
            usage: None,
            skills_commit: None,
            llm_call: Some(LlmCallOutcome {
                at: "2026-12-18T10:01:05Z".parse().unwrap(),
                status: LlmCallStatus::NotWorking {
                    message: "stream interrupted".into(),
                    diagnostic: None,
                },
            }),
        };
        db.jobs()
            .complete(&run_result, "2026-12-18T10:01:05Z".parse().unwrap())
            .await
            .unwrap();
        // Subsequent gateway sync reporting Test A's earlier timestamp must not overwrite Job B.
        credentials
            .put_status("default", "u1", &status_with(1, Some(test_a_call)))
            .await
            .unwrap();
        let job_b_status = db
            .settings()
            .last_call("default", "u1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            job_b_status.outcome.at,
            "2026-12-18T10:01:05Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(
            job_b_status.failure,
            Some(CallFailure::Failed(JobFailureKind::ProviderFailed))
        );
        assert_eq!(
            job_b_status.outcome.status,
            LlmCallStatus::NotWorking {
                message: "stream interrupted".into(),
                diagnostic: None,
            }
        );

        // 3. Concurrent order B: a strictly newer gateway test succeeds at t=10:02:03 while a slower job
        //    whose call ended at t=10:02:01 completes afterwards -> older job must not regress last_call.
        let mut spec2 = job_spec(analysis, JobKind::Plan);
        spec2.payer = UserId("u1".into());
        let job2 = db
            .jobs()
            .enqueue(
                NewJob {
                    spec: spec2,
                    priority: JobPriority::Batch,
                    stage: JobStage::Plan { batch: 2 },
                    generation: 0,
                },
                "2026-12-18T10:01:50Z".parse().unwrap(),
            )
            .await
            .unwrap()
            .id;
        db.jobs()
            .claim(ClaimParams {
                payer_ids: &["u1".to_owned()],
                job_token_hash: b"hash-2",
                now: "2026-12-18T10:02:00Z".parse().unwrap(),
                lease_until: "2026-12-18T10:05:00Z".parse().unwrap(),
            })
            .await
            .unwrap()
            .unwrap();
        credentials
            .put_status(
                "default",
                "u1",
                &status_with(
                    1,
                    Some(LlmCallOutcome {
                        at: "2026-12-18T10:02:03Z".parse().unwrap(),
                        status: LlmCallStatus::Working,
                    }),
                ),
            )
            .await
            .unwrap();
        db.jobs()
            .complete(
                &JobResult {
                    job_id: job2,
                    outcome: JobOutcome::Failed {
                        kind: JobFailureKind::Timeout,
                        message: "timed out".into(),
                    },
                    llm_call: Some(LlmCallOutcome {
                        at: "2026-12-18T10:02:01Z".parse().unwrap(),
                        status: LlmCallStatus::NotWorking {
                            message: "timed out".into(),
                            diagnostic: None,
                        },
                    }),
                    ..run_result
                },
                "2026-12-18T10:02:04Z".parse().unwrap(),
            )
            .await
            .unwrap();
        let after_older_job = db
            .settings()
            .last_call("default", "u1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_older_job.outcome.status, LlmCallStatus::Working);
        assert_eq!(
            after_older_job.outcome.at,
            "2026-12-18T10:02:03Z".parse::<Timestamp>().unwrap()
        );

        // 4. Account relink (generation 2) wipes previous link's last_call completely.
        credentials
            .put_status("default", "u1", &status_with(2, None))
            .await
            .unwrap();
        assert_eq!(
            db.settings().last_call("default", "u1").await.unwrap(),
            None
        );
    }
}

//! Cut-over contract: keep identity/configuration bytes; discard old runtime data atomically.

use std::collections::BTreeSet;

use sqlx::AssertSqlSafe;

use super::*;

const KEPT: &[&str] = &[
    "access_tokens",
    "agent_subscriptions",
    "controlled_owners",
    "controlled_owners_changed",
    "dashboard_hidden_mentions",
    "dashboard_settings",
    "dashboard_snoozes",
    "llm_selection",
    "memberships",
    "notification_channels",
    "oauth_logins",
    "pr_watches",
    "repos",
    "sessions",
    "tenant_allowed_logins",
    "tenants",
    "user_tokens",
    "users",
];
const CLEANED: &[&str] = &[
    "analyses",
    "comment_assessments",
    "comment_carry_events",
    "comment_decision_undos",
    "comment_decisions",
    "comment_effect_reports",
    "comment_effects",
    "comment_item_skips",
    "comment_items",
    "comment_passes",
    "comment_prs",
    "comment_requests",
    "dashboard_judgements",
    "dashboard_refreshes",
    "documents",
    "feedback",
    "flow_work",
    "installation_tokens",
    "job_events",
    "jobs",
    "llm_credentials",
    "notification_deliveries",
    "notification_sends",
    "questions",
    "review_states",
    "user_events",
    "working_sessions",
];
const NEW: &[&str] = &[
    "pr_head_sources",
    "app_repositories",
    "comment_decision_origins",
    "comment_visits",
    "comment_linked_account_pins",
    "comment_item_marks",
    "dashboard_p0_suppressions",
    "dashboard_private_pr_denials",
    "dashboard_shared_pr_assessments",
    "dashboard_ranking_resets",
    "dashboard_sends",
    "github_deliveries",
    "github_pr_lifecycle_signals",
    "pr_page_openings",
    "analytic_threads",
    "assessment_attempt_usage",
    "assessment_comparison_items",
    "assessment_config",
    "assessment_daily_usage",
    "assessment_method_runs",
    "assessment_owner_decisions",
    "assessment_passes",
    "comment_sources",
    "user_llm_selection",
    "agent_comment_submissions",
    "line_annotation_runs",
    "line_annotation_requests",
    "line_annotation_batches",
    "pr_analysis_demand",
];
const WATCH_RUNTIME: &[&str] = &[
    "probe",
    "last_probe_at",
    "last_auto_pass_at",
    "last_auto_pass_questions",
    "state",
    "pass_due_at",
    "notified_for",
];

async fn tables(pool: &SqlitePool) -> BTreeSet<String> {
    sqlx::query_scalar(
        "SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' AND name <> '_sqlx_migrations'",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .collect()
}

// Include rowid, SQLite type and every byte (including BLOBs and embedded NULs).
async fn snapshot(pool: &SqlitePool, table: &str, excluded: &[&str]) -> (String, Vec<String>) {
    let columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info(?) ORDER BY cid")
            .bind(table)
            .fetch_all(pool)
            .await
            .unwrap();
    let expressions = std::iter::once("quote(rowid)".to_owned())
        .chain(
            columns
                .iter()
                .filter(|c| !excluded.contains(&c.as_str()))
                .map(|c| format!("typeof(\"{c}\") || ':' || hex(CAST(\"{c}\" AS BLOB))")),
        )
        .collect::<Vec<_>>()
        .join(" || '|' || ");
    let rows = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {expressions} FROM \"{table}\" ORDER BY rowid"
    )))
    .fetch_all(pool)
    .await
    .unwrap();
    let schema = sqlx::query_scalar("SELECT sql FROM sqlite_schema WHERE name=? AND type='table'")
        .bind(table)
        .fetch_one(pool)
        .await
        .unwrap();
    (schema, rows)
}

async fn assert_clean(db: &Db) {
    let stale_watches: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pr_watches WHERE probe IS NOT NULL OR last_probe_at IS NOT NULL
         OR last_auto_pass_at IS NOT NULL OR last_auto_pass_questions IS NOT NULL
         OR pass_due_at IS NOT NULL OR notified_for IS NOT NULL
         OR state NOT IN ('active', 'paused', 'ended')",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        stale_watches, 0,
        "watches must rebuild the cleaned review loop"
    );
    for table in CLEANED.iter().chain(NEW) {
        let count: i64 = sqlx::query_scalar(AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "{table} must start empty");
    }
    let non_default_slots: i64 =
        sqlx::query_scalar("SELECT count(*) FROM users WHERE llm_job_slots IS NOT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        non_default_slots, 0,
        "migrated users start with one job slot"
    );
    let fk_errors: Vec<String> =
        sqlx::query_scalar("SELECT \"table\" FROM pragma_foreign_key_check")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert!(fk_errors.is_empty(), "{fk_errors:?}");
    let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(integrity, "ok");
}

#[tokio::test]
async fn migration_0030_cleans_populated_0029_and_preserves_identity_and_settings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("diffpilot.sqlite");
    testing::pre_container_database(&path).await.unwrap();
    let old = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .foreign_keys(true),
        )
        .await
        .unwrap();
    let expected: BTreeSet<_> = KEPT
        .iter()
        .chain(CLEANED)
        .copied()
        .chain(["pull_requests"])
        .map(str::to_owned)
        .collect();
    assert_eq!(
        tables(&old).await,
        expected,
        "classify every pre-0030 table"
    );
    for table in &expected {
        let count: i64 = sqlx::query_scalar(AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(&old)
            .await
            .unwrap();
        assert!(count > 0, "fixture must populate {table}");
    }
    let automatic: String =
        sqlx::query_scalar("SELECT trigger FROM dashboard_refreshes WHERE id='r1'")
            .fetch_one(&old)
            .await
            .unwrap();
    assert_eq!(automatic, "automatic", "exercise the 0029 row shape");
    let mut kept = Vec::new();
    for table in KEPT {
        let excluded = match *table {
            "pr_watches" => WATCH_RUNTIME,
            "users" => &["llm_job_slots"],
            _ => &[],
        };
        let mut expected = snapshot(&old, table, excluded).await;
        if *table == "users" {
            // SQLite appends the 0040 column definition inside the existing CREATE TABLE.
            let definition = expected.0.strip_suffix(") STRICT").unwrap();
            expected.0 = format!(
                "{definition}, llm_job_slots INTEGER NOT NULL DEFAULT 1\n    CHECK (llm_job_slots BETWEEN 1 AND 65535)) STRICT"
            );
        }
        kept.push((*table, excluded, expected));
    }
    let thread_columns = ["agent_thread_id", "analytic_generation", "session_state"];
    let pr = snapshot(&old, "pull_requests", &thread_columns).await;
    old.close().await;

    // Use the actual startup path, including SQLx checksums and FK-enabled WAL connections.
    let db = Db::open(&path).await.unwrap();
    for (table, excluded, before) in &kept {
        assert_eq!(
            &snapshot(&db.pool, table, excluded).await,
            before,
            "{table}"
        );
    }
    let lifecycle_columns = ["lifecycle", "lifecycle_updated_at", "lifecycle_read_at"];
    assert_eq!(
        snapshot(&db.pool, "pull_requests", &lifecycle_columns)
            .await
            .1,
        pr.1
    );
    let removed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pragma_table_info('pull_requests') WHERE name IN ('agent_thread_id','analytic_generation','session_state')",
    ).fetch_one(&db.pool).await.unwrap();
    assert_eq!(removed, 0);
    let expected: BTreeSet<_> = expected
        .into_iter()
        .chain(NEW.iter().map(|s| (*s).to_owned()))
        .collect();
    assert_eq!(
        tables(&db.pool).await,
        expected,
        "classify every table after startup migrations"
    );
    assert_clean(&db).await;
    db.pool.close().await;
    let reopened = Db::open(&path).await.unwrap();
    assert_clean(&reopened).await;
    for (table, excluded, before) in &kept {
        assert_eq!(
            &snapshot(&reopened.pool, table, excluded).await,
            before,
            "{table} on reopen"
        );
    }
}

#[tokio::test]
async fn migration_0030_empty_database_starts_clean() {
    let db = Db::in_memory().await.unwrap();
    assert_clean(&db).await;
    let tenants: i64 = sqlx::query_scalar("SELECT count(*) FROM tenants")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(tenants, 1);
}

#[tokio::test]
async fn migration_0030_cleanup_failure_rolls_back_data_and_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("diffpilot.sqlite");
    testing::pre_container_database(&path).await.unwrap();
    let old = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .foreign_keys(true),
        )
        .await
        .unwrap();
    let mut before = Vec::new();
    for table in tables(&old).await {
        before.push((table.clone(), snapshot(&old, &table, &[]).await));
    }
    sqlx::raw_sql("CREATE TRIGGER refuse_cleanup BEFORE DELETE ON analyses BEGIN SELECT RAISE(ABORT, 'injected cleanup failure'); END;")
        .execute(&old).await.unwrap();
    assert!(migrate(&old, MIGRATIONS.len()).await.is_err());
    for (table, data) in before {
        assert_eq!(snapshot(&old, &table, &[]).await, data, "rollback {table}");
    }
    let applied: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version=30")
        .fetch_one(&old)
        .await
        .unwrap();
    assert_eq!(applied, 0);
    let fk: Vec<String> = sqlx::query_scalar("SELECT \"table\" FROM pragma_foreign_key_check")
        .fetch_all(&old)
        .await
        .unwrap();
    assert!(fk.is_empty());
    sqlx::raw_sql("DROP TRIGGER refuse_cleanup;")
        .execute(&old)
        .await
        .unwrap();
    migrate(&old, MIGRATIONS.len()).await.unwrap();
    assert_clean(&Db::from_pool(old)).await;
}

#[tokio::test]
async fn migration_0035_preserves_installed_repositories_and_installation_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("diffpilot.sqlite");
    let before = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
    migrate(&before, migration_count_through(34)).await.unwrap();
    sqlx::query(
        "INSERT INTO app_repositories VALUES ('Acme', 'Core', 17, 42, 1, '2026-11-25T09:00:00Z')",
    )
    .execute(&before)
    .await
    .unwrap();
    let rows = snapshot(&before, "app_repositories", &[]).await.1;
    before.close().await;

    let db = Db::open(&path).await.unwrap();
    assert_eq!(snapshot(&db.pool, "app_repositories", &[]).await.1, rows);
    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM pragma_index_info('app_repositories_by_installation')",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(columns, ["installation_id"]);
    let inserted = sqlx::query(
        "INSERT INTO app_repositories VALUES
        ('Acme', 'First', NULL, 42, 0, '2026-11-25T10:00:00Z'),
        ('Acme', 'Second', NULL, 42, 0, '2026-11-25T10:00:00Z')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(inserted.rows_affected(), 2);
}

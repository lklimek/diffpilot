use axum::body::Body;
use axum::http::{Request, StatusCode};
use contracts::time::Timestamp;
use serde_json::json;
use tower::ServiceExt;

use super::*;
use crate::state::tests::test_state;

#[tokio::test]
async fn translation_requires_a_session() {
    let request = Request::post("/api/v1/comment-translation")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"text":"Sprawdź."}"#))
        .unwrap();
    let response = crate::api::router(test_state().await)
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[test]
fn translated_markdown_keeps_code_paths_links_and_github_refs() {
    let source = "## Przykład\n\n1. Sprawdź **wynik** w src/user.rs (`user_id`) i owner/repo#42.\n2. Zobacz [test](https://github.com/acme/demo/pull/42) i @alice.\n\n~~~rust\nlet wynik = load_user(user_id);\n~~~";
    let target = "## Example\n\n1. Check the **result** in src/user.rs (`user_id`) and owner/repo#42.\n2. See the [test](https://github.com/acme/demo/pull/42) and @alice.\n\n~~~rust\nlet wynik = load_user(user_id);\n~~~";
    assert_eq!(
        validated(source, json!({"already_english": false, "text": target})).unwrap(),
        target
    );
    for (before, after) in [
        ("src/user.rs", "src/member.rs"),
        ("`user_id`", "`member_id`"),
        ("owner/repo#42", "owner/repo#43"),
        ("pull/42", "pull/43"),
        ("@alice", "@bob"),
        ("let wynik", "let result"),
        ("~~~rust", "```rust"),
        ("**result**", "result"),
    ] {
        let changed = target.replace(before, after);
        assert!(
            validated(source, json!({"already_english": false, "text": changed})).is_err(),
            "{before}"
        );
    }
}

#[test]
fn unquoted_path_prefixes_and_location_suffixes_cannot_change() {
    for (path, changed) in [
        ("/tmp/data", "tmp/data"),
        ("tmp/data", "/tmp/data"),
        ("/tmp", "tmp"),
        ("./src/lib.rs", "src/lib.rs"),
        ("../src/lib.rs", "./src/lib.rs"),
        ("~/.config/diffpilot", "/.config/diffpilot"),
        (r"C:\work\repo", r"D:\work\repo"),
        (r"C:work\repo", r"work\repo"),
        (r"\\server\share", r"server\share"),
        ("///tmp/data", "//tmp/data"),
        ("src//lib.rs", "src/lib.rs"),
        ("src/lib.rs:12:8", "src/lib.rs:12:9"),
        ("src/lib.rs#L12-L14", "src/lib.rs#L12-L15"),
        ("/tmp/cache/", "/tmp/cache"),
        ("src/", "src"),
        ("/tmp/..", "/tmp/"),
    ] {
        let source = format!("Sprawdź {path}.");
        let good = format!("Check {path}.");
        let bad = format!("Check {changed}.");
        assert_eq!(
            validated(&source, json!({"already_english": false, "text": good})).unwrap(),
            good
        );
        assert!(
            validated(&source, json!({"already_english": false, "text": bad})).is_err(),
            "{path} changed to {changed}"
        );
    }
}

#[test]
fn moving_a_directory_to_the_end_keeps_the_same_protected_path() {
    for directory in ["src/", "/tmp/cache/", r"C:\work\"] {
        let source = format!("Sprawdź {directory} przed testem.");
        let translation = format!("Before the test, check {directory}.");
        assert_eq!(
            validated(
                &source,
                json!({"already_english": false, "text": translation})
            )
            .unwrap(),
            translation
        );
    }
    let source = "Sprawdź /tmp/. przed testem.";
    assert!(
        validated(
            source,
            json!({"already_english": false, "text": "Check /tmp/ before the test."})
        )
        .is_err()
    );
}

#[test]
fn prose_abbreviations_can_change_without_exempting_paths_or_code() {
    let source = "Zobacz np. /tmp/data, tj. pliki m.in. dla `i/lub`, i/lub por. z.B. w src/z.B.";
    let target =
        "See e.g. /tmp/data, i.e. files including `i/lub`, and/or see src/z.B for an example.";
    assert_eq!(
        validated(source, json!({"already_english": false, "text": target})).unwrap(),
        target
    );
    for (before, after) in [
        ("/tmp/data", "tmp/data"),
        ("src/z.B", "src/z.C"),
        ("`i/lub`", "`and/or`"),
    ] {
        assert!(
            validated(
                source,
                json!({"already_english": false, "text": target.replace(before, after)}),
            )
            .is_err(),
            "{before}"
        );
    }
}

#[test]
fn inflected_acronyms_translate_in_prose_and_stay_literal_in_code() {
    for (source, target) in [
        ("Popraw te PRy.", "Fix these PRs."),
        ("Sprawdź PRa.", "Check the PR."),
        ("Pracuj nad PRem.", "Work on the pull request."),
        ("Sprawdź URLe.", "Check the URLs."),
        ("Sprawdź APIa i IDki.", "Check the APIs and IDs."),
    ] {
        assert_eq!(
            validated(source, json!({"already_english":false, "text":target})).unwrap(),
            target
        );
    }
    for (source, changed) in [
        ("Sprawdź `PRy`.", "Check `PRs`."),
        ("Sprawdź src/PRem.", "Check src/PR."),
        ("Sprawdź PRId.", "Check PR."),
    ] {
        assert!(validated(source, json!({"already_english":false, "text":changed})).is_err());
    }
}

#[test]
fn plain_acronym_suffixes_translate_only_in_prose() {
    for (source, target) in [
        ("Zaktualizuj oba zestawy SDK.", "Update both SDKs."),
        ("Uruchom dwie maszyny wirtualne.", "Start two VMs."),
        (
            "Sprawdź JSONa i pole w JSONie.",
            "Check the JSON and its field.",
        ),
        (
            "Użyj SDKa i sprawdź PRki.",
            "Use the SDK and check the pull requests.",
        ),
        ("Dołącz IDka z HTMLu.", "Include the ID from the HTML."),
    ] {
        assert_eq!(
            validated(source, json!({"already_english":false, "text":target})).unwrap(),
            target
        );
    }
    for (source, changed) in [
        ("Sprawdź `SDK`.", "Check `SDKs`."),
        ("Sprawdź sdk::VMs.", "Check sdk::VM."),
        ("Sprawdź src/SDKs.", "Check src/SDK."),
        ("Sprawdź SDKClient.", "Check SDKs."),
        ("Sprawdź IPv6.", "Check IPv4."),
        ("Sprawdź `JSONie`.", "Check `JSON`."),
        ("Sprawdź core::JSONie.", "Check core::JSON."),
        ("Sprawdź src/SDKa.", "Check src/SDK."),
    ] {
        assert!(validated(source, json!({"already_english":false, "text":changed})).is_err());
    }
}

#[test]
fn plain_pascal_case_references_must_survive_translation() {
    for name in ["JobResult", "HTTPResponse", "GitHub", "IPv6Address"] {
        let source = format!("Czytaj {name}.");
        assert!(
            validated(
                &source,
                json!({"already_english": false, "text": "Read Object."})
            )
            .is_err()
        );
        let target = format!("Read {name}.");
        assert_eq!(
            validated(&source, json!({"already_english": false, "text": target})).unwrap(),
            target
        );
    }
}

#[test]
fn english_draft_is_returned_byte_for_byte() {
    let source = "Please check `user_id`.\r\n\r\n";
    assert_eq!(
        validated(
            source,
            json!({"already_english": true, "text": "Rephrased."})
        )
        .unwrap(),
        source
    );
}

#[tokio::test]
async fn translation_uses_authenticated_payer_and_keeps_draft_out_of_online_backups() {
    use contracts::job::result::JobResult;
    use contracts::job::spec::{ModelChoice, ReasoningEffort};
    use db::repo::settings::LlmSelectionUpdate;
    use http_body_util::BodyExt;

    let dir = tempfile::tempdir().unwrap();
    let db = db::repo::testing::file_backed(dir.path()).await.unwrap();
    let state = AppState::with_queue(crate::config::tests::test_config(), db);
    let cookie = crate::test_support::other_user_cookie(&state).await;
    let app = crate::api::router(state.clone());
    let request = |csrf: Option<&str>, text: &str| {
        let mut builder = Request::post(TRANSLATE_COMMENT.path)
            .header("content-type", "application/json")
            .header("cookie", &cookie);
        if let Some(token) = csrf {
            builder = builder.header("x-csrf-token", token);
        }
        builder
            .body(Body::from(json!({"text": text}).to_string()))
            .unwrap()
    };
    assert_eq!(
        app.clone()
            .oneshot(request(None, "Sprawdź."))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(request(Some("csrf"), "\n  "))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let now = Timestamp::now();
    let expected_model = ModelChoice {
        model: "gpt-6.2-sol".into(),
        reasoning_effort: ReasoningEffort::Low,
    };
    state
        .db
        .settings()
        .set_llm_selection("u2", LlmSelectionUpdate::Model(expected_model.clone()), now)
        .await
        .unwrap();
    let response = tokio::spawn(
        app.clone()
            .oneshot(request(Some("csrf"), "Sprawdź szkicmarker `user_id`.")),
    );
    let claim = claim_translation(&state).await;
    let job = state.db.jobs().get(claim.spec.job_id).await.unwrap();
    assert!(job.spec.prompt.is_empty());
    assert_eq!(job.kind, KIND);
    assert_eq!(job.spec.payer, UserId("u2".into()));
    assert_eq!(job.spec.model, expected_model);
    assert_eq!(job.spec.access, Default::default());
    assert!(job.spec.target.checkout().is_none());
    assert!(job.spec.session.is_none());
    assert!(job.spec.skills.is_empty());
    assert!(
        claim
            .spec
            .prompt
            .ends_with("\"Sprawdź szkicmarker `user_id`.\"")
    );
    assert_eq!(
        app.oneshot(request(Some("csrf"), "Kolejny szkic."))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    let events = contracts::routes::RUNNER_EVENTS
        .path
        .replace("{id}", &job.id.to_string());
    let ready = contracts::routes::RUNNER_OUTPUT
        .path
        .replace("{id}", &job.id.to_string());
    let token = claim.job_token.expose();
    let (status, _) = runner_post(&state, &events, token, json!({
        "attempt": job.attempt, "events": [{"seq": 1, "at": now, "activity": "command", "summary": "eventmarker"}]
    })).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = runner_post(
        &state,
        &ready,
        token,
        json!({"attempt": job.attempt, "output":"earlymarker"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    check_backup(&state, &dir.path().join("active.db")).await;
    assert!(!format!("{state:?}").contains("szkicmarker"));
    let result = JobResult {
        job_id: job.id,
        attempt: job.attempt,
        outcome: JobOutcome::Succeeded {
            output: json!({"already_english": false, "text": "Check replymarker `user_id`."}),
        },
        assessment: None,
        report: None,
        session: None,
        usage: None,
        skills_commit: None,
        llm_call: None,
    };
    let uri = contracts::routes::RUNNER_RESULT
        .path
        .replace("{id}", &job.id.to_string());
    let (status, _) = runner_post(&state, &uri, claim.job_token.expose(), json!(result)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let response = response.await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&response.into_body().collect().await.unwrap().to_bytes())
            .unwrap(),
        json!({"text": "Check replymarker `user_id`."}),
    );
    check_backup(&state, &dir.path().join("finished.db")).await;
    let stored = state.db.jobs().get(job.id).await.unwrap();
    assert!(stored.spec.prompt.is_empty());
    assert_eq!(
        stored.result.unwrap().outcome,
        JobOutcome::Succeeded {
            output: Value::Null
        }
    );
}

async fn check_backup(state: &AppState, path: &std::path::Path) {
    db::repo::testing::backup(&state.db, path).await.unwrap();
    let backup = std::fs::read(path).unwrap();
    assert!(backup.starts_with(b"SQLite format 3"));
    let database = std::fs::read(path.with_file_name("diffpilot.sqlite")).unwrap();
    let wal = std::fs::read(path.with_file_name("diffpilot.sqlite-wal")).unwrap();
    for marker in ["szkicmarker", "replymarker", "eventmarker", "earlymarker"] {
        for bytes in [&backup, &database, &wal] {
            assert!(
                !bytes.windows(marker.len()).any(|s| s == marker.as_bytes()),
                "{marker}"
            );
        }
    }
}

async fn runner_post(state: &AppState, uri: &str, token: &str, body: Value) -> (StatusCode, Value) {
    use http_body_util::BodyExt;
    let request = Request::post(uri)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = crate::api::runner_router(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

async fn claim_translation(state: &AppState) -> contracts::job::protocol::Claim {
    use contracts::job::protocol::ClaimResponse;
    use secrecy::ExposeSecret;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (status, response) = runner_post(
                state,
                contracts::routes::RUNNER_CLAIM.path,
                state.config.runner_secret.expose_secret(),
                json!({"runner_id":"synthetic-runner", "retired":[], "accept_job": true}),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{response}");
            if let Some(claim) = serde_json::from_value::<ClaimResponse>(response)
                .unwrap()
                .claim
            {
                break claim;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

async fn start_translation(state: &AppState) -> tokio::task::JoinHandle<axum::response::Response> {
    let cookie = crate::test_support::other_user_cookie(state).await;
    let request = Request::post(TRANSLATE_COMMENT.path)
        .header("content-type", "application/json")
        .header("cookie", cookie)
        .header("x-csrf-token", "csrf")
        .body(Body::from(r#"{"text":"Przykład."}"#))
        .unwrap();
    let app = crate::api::router(state.clone());
    tokio::spawn(async move { app.oneshot(request).await.unwrap() })
}

async fn wait_for_cancellation(state: &AppState, job: JobId) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !state.db.jobs().get(job).await.unwrap().cancel_requested {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn translation_disconnect_cancels_claim_and_discards_late_success() {
    let state = test_state().await;
    let response = start_translation(&state).await;
    let claim = claim_translation(&state).await;
    let job = claim.spec.job_id;
    response.abort();
    assert!(response.await.unwrap_err().is_cancelled());
    assert!(state.translations.prompt(job).is_none());
    wait_for_cancellation(&state, job).await;
    let uri = contracts::routes::RUNNER_RESULT
        .path
        .replace("{id}", &job.to_string());
    let (status, _) = runner_post(&state, &uri, claim.job_token.expose(), json!({
        "job_id":job, "attempt":claim.spec.attempt, "outcome":{"outcome":"succeeded","output":"late reply"}
    })).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        state
            .db
            .jobs()
            .get(job)
            .await
            .unwrap()
            .result
            .unwrap()
            .outcome,
        JobOutcome::Cancelled
    );
}

#[tokio::test]
async fn translation_queue_timeout_cancels_without_a_runner() {
    let state = test_state().await;
    let response = start_translation(&state).await;
    let job = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let activity = state
                .db
                .jobs()
                .activity(db::repo::DEFAULT_TENANT, "u2")
                .await
                .unwrap();
            if let Some(own) = activity.jobs.into_iter().find_map(|job| job.own) {
                break own.id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::pause();
    tokio::time::advance(REQUEST_BUDGET + Duration::from_secs(1)).await;
    tokio::time::resume();
    assert_eq!(
        response.await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    wait_for_cancellation(&state, job).await;
    let stored = state.db.jobs().get(job).await.unwrap();
    assert_eq!(stored.result.unwrap().outcome, JobOutcome::Cancelled);
    assert!(state.translations.prompt(job).is_none());
}

#[tokio::test]
async fn translation_reservation_survives_disconnect_during_admission_and_releases_on_error() {
    use axum::extract::FromRequestParts;
    use std::task::Poll;

    let dir = tempfile::tempdir().unwrap();
    let db = db::repo::testing::file_backed(dir.path()).await.unwrap();
    let state = AppState::with_queue(crate::config::tests::test_config(), db);
    let cookie = crate::test_support::other_user_cookie(&state).await;
    let (mut parts, ()) = Request::post(TRANSLATE_COMMENT.path)
        .header("cookie", cookie)
        .header("x-csrf-token", "csrf")
        .body(())
        .unwrap()
        .into_parts();
    let reader = SessionCsrf::from_request_parts(&mut parts, &state)
        .await
        .unwrap();
    let call = || {
        Box::pin(translate(
            State(state.clone()),
            reader.clone(),
            Ok(Json(TranslateCommentRequest {
                text: "Przykład.".into(),
            })),
        ))
    };

    let writer = db::repo::testing::hold_write_lock(&state.db).await.unwrap();
    let mut first = call();
    assert!(futures::poll!(&mut first).is_pending());
    tokio::task::yield_now().await;
    assert!(matches!(
        futures::poll!(call()),
        Poll::Ready(Err(ApiFailure(TranslationError::Busy)))
    ));
    drop(first);
    assert!(matches!(
        futures::poll!(call()),
        Poll::Ready(Err(ApiFailure(TranslationError::Busy)))
    ));
    assert!(state.translations.reserve("another-payer").is_some());
    drop(writer);

    tokio::time::timeout(Duration::from_secs(3), async {
        while state.translations.reserve("u2").is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    state
        .db
        .llm_credentials()
        .remove_status("u2")
        .await
        .unwrap();
    for _ in 0..2 {
        assert!(matches!(
            call().await,
            Err(ApiFailure(TranslationError::Credential))
        ));
    }
}

#[tokio::test]
async fn translation_usage_limit_returns_rate_limited_with_reported_usage() {
    let state = test_state().await;
    let response = start_translation(&state).await;
    let claim = claim_translation(&state).await;
    let job = claim.spec.job_id;
    let uri = contracts::routes::RUNNER_RESULT
        .path
        .replace("{id}", &job.to_string());
    let (status, _) = runner_post(&state, &uri, claim.job_token.expose(), json!({
        "job_id":job, "attempt":claim.spec.attempt, "outcome":{"outcome":"usage_limited","resets_at":null},
        "usage":{"input_tokens":19,"cached_input_tokens":0,"output_tokens":0}
    })).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let response = tokio::time::timeout(Duration::from_secs(3), response)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let ended = state.db.jobs().get(job).await.unwrap();
    assert_eq!(ended.attempt, 1);
    assert_eq!(ended.result.unwrap().usage.unwrap().input_tokens, 19);
}

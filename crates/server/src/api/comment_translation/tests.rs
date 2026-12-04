use axum::body::Body;
use axum::http::{Request, StatusCode};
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
async fn translation_uses_authenticated_payer_and_discards_draft_after_response() {
    use contracts::job::result::JobResult;
    use contracts::job::spec::{ModelChoice, ReasoningEffort};
    use db::repo::jobs::ClaimParams;
    use db::repo::settings::LlmSelectionUpdate;
    use http_body_util::BodyExt;
    use jiff::SignedDuration;

    let state = test_state().await;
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
            .oneshot(request(Some("csrf"), "Sprawdź `user_id`.")),
    );
    let job = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(job) = state
                .db
                .jobs()
                .claim_linked(ClaimParams {
                    payer_ids: &["u2".into()],
                    job_token_hash: &[0; 32],
                    lease_until: now + SignedDuration::from_secs(60),
                    now,
                })
                .await
                .unwrap()
            {
                break job;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(job.kind, KIND);
    assert_eq!(job.spec.payer, UserId("u2".into()));
    assert_eq!(job.spec.model, expected_model);
    assert_eq!(job.spec.access, Default::default());
    assert!(job.spec.target.checkout().is_none());
    assert!(job.spec.session.is_none());
    assert!(job.spec.skills.is_empty());
    assert!(job.spec.prompt.ends_with("\"Sprawdź `user_id`.\""));
    assert_eq!(
        app.oneshot(request(Some("csrf"), "Kolejny szkic."))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    let result = JobResult {
        job_id: job.id,
        attempt: job.attempt,
        outcome: JobOutcome::Succeeded {
            output: json!({"already_english": false, "text": "Check `user_id`."}),
        },
        assessment: None,
        report: None,
        session: None,
        usage: None,
        skills_commit: None,
        llm_call: None,
    };
    state
        .db
        .jobs()
        .complete(&result, Timestamp::now())
        .await
        .unwrap();
    let response = response.await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&response.into_body().collect().await.unwrap().to_bytes())
            .unwrap(),
        json!({"text": "Check `user_id`."}),
    );
    let stored = state.db.jobs().get(job.id).await.unwrap();
    assert!(stored.spec.prompt.is_empty());
    assert_eq!(
        stored.result.unwrap().outcome,
        JobOutcome::Succeeded {
            output: Value::Null
        }
    );
}

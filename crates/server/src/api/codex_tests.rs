//! Codex settings routes with the authenticated HTTP harness.
use super::tests::*;
use super::*;
use axum::http::StatusCode;
use contracts::job::result::JobOutcome;
use db::repo::DEFAULT_TENANT;
use serde_json::{Value, json};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn codex_linking_syncs_only_the_signed_in_payers_safe_status_and_unlinks() {
    let gateway = MockServer::start().await;
    let mut h = harness().await;
    std::sync::Arc::get_mut(&mut h.state.config)
        .unwrap()
        .codex_gateway = Some(
        crate::gateway::client::Admin::new(
            gateway.uri().parse().unwrap(),
            "fake-credentials-scope".into(),
        )
        .unwrap(),
    );
    db::repo::analyses::testing::seed_payer(&h.state.db, "codex-1")
        .await
        .expect("separate payer");
    crate::test_support::link_payer(&h.state.db, DEFAULT_TENANT, "codex-1").await;
    let route = "/api/v1/settings/codex";
    let linking = format!("{route}/link");
    let common = |state, reason| {
        json!({"mode":"chatgpt_plan", "state":state, "relink_reason":reason,
        "label":"Fake plan", "plan":"fake", "paused_until":null, "last_call":null,
        "access_token":"gateway-only-access-canary", "refresh_token":"gateway-only-refresh-canary"})
    };
    for method in ["POST", "DELETE"] {
        let path = if method == "POST" { &linking } else { route };
        let (status, _) = h
            .send(
                method,
                path,
                Some(&h.cookie),
                false,
                Some(json!({"mode":"chatgpt_plan"})),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    for body in [
        json!({"mode":"api_key"}),
        json!({"mode":"chatgpt_plan", "access_token":"forbidden"}),
        json!({"mode":"chatgpt_plan", "base_url":"http://127.0.0.1"}),
    ] {
        let (status, _) = h
            .send("POST", &linking, Some(&h.cookie), true, Some(body))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    assert!(gateway.received_requests().await.unwrap().is_empty());
    Mock::given(method("POST")).and(path("/admin/credentials/u1/link"))
        .and(header("authorization", "Bearer fake-credentials-scope"))
        .and(wiremock::matchers::body_json(json!({"mode":"chatgpt_plan"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"user_code":"FAKE-CODE", "verification_url":"http://127.0.0.1/device", "expires_at":"2026-11-24T12:00:00Z", "access_token":"must-not-cross"})))
        .expect(1).mount(&gateway).await;
    Mock::given(method("GET"))
        .and(path("/admin/credentials/u1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(common("linking", Value::Null)))
        .mount(&gateway)
        .await;
    let (status, challenge) = h
        .send(
            "POST",
            &linking,
            Some(&h.cookie),
            true,
            Some(json!({"mode":"chatgpt_plan"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{challenge}");
    assert_eq!(challenge.as_object().unwrap().len(), 3);
    assert_eq!(
        h.state
            .db
            .llm_credentials()
            .status("u1")
            .await
            .unwrap()
            .unwrap()
            .state,
        contracts::gateway::CredentialState::Linking
    );
    gateway.reset().await;
    for (state, reason) in [
        ("linked", Value::Null),
        ("relink_needed", json!("quarantined")),
        ("relink_needed", json!("terminal")),
    ] {
        Mock::given(method("GET"))
            .and(path("/admin/credentials/u1"))
            .and(header("authorization", "Bearer fake-credentials-scope"))
            .respond_with(ResponseTemplate::new(200).set_body_json(common(state, reason.clone())))
            .mount(&gateway)
            .await;
        Mock::given(method("GET"))
            .and(path("/admin/credentials/u1/link"))
            .respond_with(ResponseTemplate::new(200).set_body_json(common(state, reason.clone())))
            .mount(&gateway)
            .await;
        for endpoint in [route, &linking] {
            let (status, response) = h.get(endpoint).await;
            assert_eq!(status, StatusCode::OK, "{response}");
            assert_eq!(response["state"], state);
            assert_eq!(response["relink_reason"], reason);
            assert!(!response.to_string().contains("canary"));
            let saved = h
                .state
                .db
                .llm_credentials()
                .status("u1")
                .await
                .unwrap()
                .unwrap();
            let mut public: contracts::gateway::CredentialStatus =
                serde_json::from_value(response).unwrap();
            assert_eq!(public.telemetry.live_containers, Some(vec![]));
            public.telemetry.live_containers = None;
            assert_eq!(
                saved, public,
                "credential persistence excludes the live server view"
            );
        }
        gateway.reset().await;
    }
    Mock::given(method("DELETE"))
        .and(path("/admin/credentials/u1"))
        .and(wiremock::matchers::body_json(json!({"user":"u1"})))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&gateway)
        .await;
    let (status, _) = h.send("DELETE", route, Some(&h.cookie), true, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        h.state
            .db
            .llm_credentials()
            .status("u1")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        h.state
            .db
            .llm_credentials()
            .status("codex-1")
            .await
            .unwrap()
            .is_some(),
        "another payer is untouched"
    );
}

#[tokio::test]
async fn codex_gateway_failure_preserves_status_and_redacts_its_body() {
    let gateway = MockServer::start().await;
    let mut h = harness().await;
    std::sync::Arc::get_mut(&mut h.state.config)
        .unwrap()
        .codex_gateway = Some(
        crate::gateway::client::Admin::new(gateway.uri().parse().unwrap(), "fake-scope".into())
            .unwrap(),
    );
    let before = h.state.db.llm_credentials().status("u1").await.unwrap();
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503).set_body_string("upstream-secret-canary"))
        .mount(&gateway)
        .await;
    let (status, body) = h.get("/api/v1/settings/codex").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!body.to_string().contains("canary"));
    assert_eq!(
        h.state.db.llm_credentials().status("u1").await.unwrap(),
        before
    );
}

#[tokio::test]
async fn codex_status_rejects_redirects_and_oversized_or_malformed_replies() {
    let gateway = MockServer::start().await;
    let destination = MockServer::start().await;
    let mut h = harness().await;
    std::sync::Arc::get_mut(&mut h.state.config)
        .unwrap()
        .codex_gateway = Some(
        crate::gateway::client::Admin::new(gateway.uri().parse().unwrap(), "fake-scope".into())
            .unwrap(),
    );
    let before = h.state.db.llm_credentials().status("u1").await.unwrap();
    for reply in [
        ResponseTemplate::new(302).insert_header("location", destination.uri()),
        ResponseTemplate::new(200).set_body_string("x".repeat(16_385)),
        ResponseTemplate::new(200).set_body_json(json!({"access_token":"invalid-status-canary"})),
    ] {
        Mock::given(method("GET"))
            .respond_with(reply)
            .mount(&gateway)
            .await;
        let (status, _) = h.get("/api/v1/settings/codex").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            h.state.db.llm_credentials().status("u1").await.unwrap(),
            before
        );
        gateway.reset().await;
    }
    assert!(destination.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn codex_unlink_requires_gateway_acknowledgement() {
    let gateway = MockServer::start().await;
    let mut h = harness().await;
    std::sync::Arc::get_mut(&mut h.state.config)
        .unwrap()
        .codex_gateway = Some(
        crate::gateway::client::Admin::new(gateway.uri().parse().unwrap(), "fake-scope".into())
            .unwrap(),
    );
    crate::test_support::link_payer(&h.state.db, DEFAULT_TENANT, "u1").await;
    for status in [302, 202, 503] {
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&gateway)
            .await;
        let (response, _) = h
            .send(
                "DELETE",
                "/api/v1/settings/codex",
                Some(&h.cookie),
                true,
                None,
            )
            .await;
        assert_eq!(response, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            h.state
                .db
                .llm_credentials()
                .status("u1")
                .await
                .unwrap()
                .unwrap()
                .state,
            contracts::gateway::CredentialState::Linked
        );
        gateway.reset().await;
    }
}

#[tokio::test]
async fn codex_status_refresh_preserves_server_pause_and_typed_failure() {
    let gateway = MockServer::start().await;
    let mut h = harness().await;
    std::sync::Arc::get_mut(&mut h.state.config)
        .unwrap()
        .codex_gateway = Some(
        crate::gateway::client::Admin::new(gateway.uri().parse().unwrap(), "fake-scope".into())
            .unwrap(),
    );
    fail_one_job(
        &h,
        "u1",
        JobOutcome::UsageLimited { resets_at: None },
        "server-call-canary",
    )
    .await;
    let before = h
        .state
        .db
        .llm_credentials()
        .status("u1")
        .await
        .unwrap()
        .unwrap();
    let until = before.paused_until.unwrap();
    assert!(until > Timestamp::now() + jiff::SignedDuration::from_mins(29));
    let last = before.last_call.as_ref().unwrap();
    for gateway_call in [
        None,
        Some(last.clone()),
        Some(LlmCallOutcome {
            at: last.at - jiff::SignedDuration::from_secs(1),
            status: LlmCallStatus::Working,
        }),
    ] {
        let mut remote = before.clone();
        remote.paused_until = gateway_call
            .as_ref()
            .map(|_| until - jiff::SignedDuration::from_secs(1));
        remote.last_call = gateway_call;
        if let Some(LlmCallOutcome {
            status: LlmCallStatus::NotWorking { message, .. },
            ..
        }) = &mut remote.last_call
        {
            *message = "Model request returned HTTP 429".into();
        }
        Mock::given(method("GET"))
            .and(path("/admin/credentials/u1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&remote))
            .mount(&gateway)
            .await;
        for endpoint in ["/api/v1/settings/codex", "/api/v1/settings/codex/link"] {
            Mock::given(method("GET"))
                .and(path("/admin/credentials/u1/link"))
                .respond_with(ResponseTemplate::new(200).set_body_json(&remote))
                .mount(&gateway)
                .await;
            let (status, _) = h.get(endpoint).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                h.state.db.llm_credentials().status("u1").await.unwrap(),
                Some(before.clone())
            );
            assert_eq!(h.llm_status().await["status"]["message"], USAGE_LIMIT);
            assert_eq!(
                h.state
                    .db
                    .settings()
                    .last_call(DEFAULT_TENANT, "u1")
                    .await
                    .unwrap()
                    .unwrap()
                    .failure,
                Some(CallFailure::UsageLimited)
            );
        }
        gateway.reset().await;
    }
    let mut newer = before.clone();
    newer.last_call = Some(LlmCallOutcome {
        at: last.at + jiff::SignedDuration::from_secs(1),
        status: LlmCallStatus::Working,
    });
    newer.paused_until = Some(until + jiff::SignedDuration::from_secs(1));
    newer.label = Some("Updated fake label".into());
    Mock::given(method("GET"))
        .and(path("/admin/credentials/u1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&newer))
        .mount(&gateway)
        .await;
    let (status, _) = h.get("/api/v1/settings/codex").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        h.state.db.llm_credentials().status("u1").await.unwrap(),
        Some(newer)
    );
    let call = h
        .state
        .db
        .settings()
        .last_call(DEFAULT_TENANT, "u1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(call.failure, None);
    assert_eq!(call.outcome.status, LlmCallStatus::Working);
}

#[tokio::test]
async fn sub2api_is_session_scoped_and_only_provider_status_is_mirrored() {
    let gateway = MockServer::start().await;
    let mut h = harness().await;
    std::sync::Arc::get_mut(&mut h.state.config)
        .unwrap()
        .codex_gateway = Some(
        crate::gateway::client::Admin::new(gateway.uri().parse().unwrap(), "fake-scope".into())
            .unwrap(),
    );
    let (status, error) = h
        .send(
            "DELETE",
            "/api/v1/settings/codex?link_generation=-1",
            Some(&h.cookie),
            true,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "invalid_request");
    let route = "/api/v1/settings/codex/sub2api";
    let key = json!({"api_key":"sk-test-only","link_generation":0,"base_url":"https://api.example/v1","headers":[{"name":"X-Example","value":"demo"}]});
    for (csrf, body, expected) in [
        (false, key.clone(), StatusCode::FORBIDDEN),
        (
            true,
            json!({"api_key":"sk-test-only","link_generation":0,"user":"u2"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            true,
            json!({"api_key":"sk-test-only","link_generation":0,"base_url":"http://other.invalid"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            true,
            json!({"api_key":"","link_generation":0}),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (status, result) = h
            .send("PUT", route, Some(&h.cookie), csrf, Some(body))
            .await;
        assert_eq!(status, expected);
        assert!(!result.to_string().contains("sk-test-only"));
    }
    assert!(gateway.received_requests().await.unwrap().is_empty());
    Mock::given(method("PUT"))
        .and(path("/admin/credentials/u1/sub2api"))
        .and(header("authorization", "Bearer fake-scope"))
        .and(wiremock::matchers::body_json(key.clone()))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&gateway)
        .await;
    Mock::given(method("GET"))
        .and(path("/admin/credentials/u1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"mode":"sub2api","state":"linked","label":"Sub2API"})),
        )
        .mount(&gateway)
        .await;
    let (status, _) = h.send("PUT", route, Some(&h.cookie), true, Some(key)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let status = h
        .state
        .db
        .llm_credentials()
        .status("u1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(serde_json::to_value(status.mode).unwrap(), "sub2api");
    assert!(
        h.state
            .db
            .llm_credentials()
            .linked_payers()
            .await
            .unwrap()
            .contains(&"u1".to_string())
    );

    Mock::given(method("DELETE"))
        .and(path("/admin/credentials/u1"))
        .and(wiremock::matchers::body_json(
            json!({"user":"u1","link_generation":9}),
        ))
        .respond_with(ResponseTemplate::new(409))
        .expect(1)
        .mount(&gateway)
        .await;
    let (status, _) = h
        .send(
            "DELETE",
            "/api/v1/settings/codex?link_generation=9",
            Some(&h.cookie),
            true,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        h.state
            .db
            .llm_credentials()
            .status("u1")
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn test_llm_uses_saved_model_enforces_csrf_prevents_duplicates_and_syncs_diagnostics() {
    use contracts::gateway::{CredentialMode, CredentialState, CredentialStatus, LlmTestResult};
    use contracts::job::result::{
        JobFailureKind, LlmCallDiagnostic, LlmCallOutcome, LlmCallStatus, LlmErrorCode,
        UpstreamErrorCode,
    };
    use contracts::routes::{GET_LLM_ACTIVITY, SET_LLM, TEST_LLM};

    let gateway = MockServer::start().await;
    let mut h = harness().await;
    std::sync::Arc::get_mut(&mut h.state.config)
        .unwrap()
        .codex_gateway = Some(
        crate::gateway::client::Admin::new(
            gateway.uri().parse().unwrap(),
            "fake-credentials-scope".into(),
        )
        .unwrap(),
    );

    // Unauthenticated and missing-CSRF requests are refused before contacting the gateway.
    let (status, _) = h.send("POST", TEST_LLM.path, None, false, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = h
        .send("POST", TEST_LLM.path, Some(&h.cookie), false, None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(gateway.received_requests().await.unwrap().is_empty());

    // Save Sol 6.2 as the payer's model; the test route must send that saved model to the gateway.
    let (status, _) = h
        .send(
            "PUT",
            SET_LLM.path,
            Some(&h.cookie),
            true,
            Some(json!({"model": "gpt-6.2-sol", "reasoning_effort": "high"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Unlinked payer -> gateway 403 maps to 409 Conflict.
    Mock::given(method("POST"))
        .and(path("/admin/credentials/u1/test"))
        .and(wiremock::matchers::body_json(
            json!({"model":"gpt-6.2-sol"}),
        ))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&gateway)
        .await;
    let (status, body) = h
        .send("POST", TEST_LLM.path, Some(&h.cookie), true, None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "conflict");
    gateway.reset().await;

    // Concrete HTTP 400 model_unavailable diagnostic is returned and mirrored to Settings & Activity.
    let diag = LlmCallDiagnostic::from_upstream(Some(400), Some("model_unavailable"));
    let test_at: contracts::time::Timestamp = "2026-12-18T12:00:00Z".parse().unwrap();
    let test_result = LlmTestResult {
        at: test_at,
        mode: CredentialMode::ChatgptPlan,
        model: "gpt-6.2-sol".into(),
        duration_ms: 145,
        status: LlmCallStatus::from_diagnostic(diag),
    };
    let gw_status = CredentialStatus {
        telemetry: contracts::gateway::CredentialTelemetry {
            link_generation: Some(1),
            ..Default::default()
        },
        challenge: None,
        mode: CredentialMode::ChatgptPlan,
        state: CredentialState::Linked,
        relink_reason: None,
        label: Some("u1@example.invalid".into()),
        plan: Some("plus".into()),
        paused_until: None,
        last_call: Some(LlmCallOutcome {
            at: test_at,
            status: LlmCallStatus::from_diagnostic(diag),
        }),
    };
    Mock::given(method("POST"))
        .and(path("/admin/credentials/u1/test"))
        .and(header("authorization", "Bearer fake-credentials-scope"))
        .and(wiremock::matchers::body_json(
            json!({"model":"gpt-6.2-sol"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(&test_result))
        .expect(1)
        .mount(&gateway)
        .await;
    Mock::given(method("GET"))
        .and(path("/admin/credentials/u1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&gw_status))
        .expect(1)
        .mount(&gateway)
        .await;

    let (status, body) = h
        .send("POST", TEST_LLM.path, Some(&h.cookie), true, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let parsed: LlmTestResult = serde_json::from_value(body).unwrap();
    assert_eq!(parsed, test_result);

    // Settings & Activity mirror the typed failure class; the signed-in credential status retains the exact gateway HTTP/code diagnostic.
    let llm = h.llm_status().await;
    assert_eq!(llm["status"]["state"], "not_working");
    assert_eq!(
        llm["status"]["message"],
        "The selected model is unavailable for your provider account."
    );
    assert_eq!(llm["status"]["diagnostic"]["code"], "model_unavailable");

    let (status, activity) = h.get(GET_LLM_ACTIVITY.path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(activity["last_call"], llm);

    Mock::given(method("GET"))
        .and(path("/admin/credentials/u1/link"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&gw_status))
        .expect(1)
        .mount(&gateway)
        .await;
    Mock::given(method("GET"))
        .and(path("/admin/credentials/u1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&gw_status))
        .expect(1)
        .mount(&gateway)
        .await;
    let (status, codex_link) = h.get("/api/v1/settings/codex/link").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        codex_link["last_call"]["status"]["message"],
        "The selected model is unavailable for your provider account (HTTP 400, model_unavailable)."
    );
    assert_eq!(
        codex_link["last_call"]["status"]["diagnostic"]["http_status"],
        400
    );
    assert_eq!(
        codex_link["last_call"]["status"]["diagnostic"]["upstream_code"],
        "model_unavailable"
    );
    gateway.reset().await;

    // Normal job hitting confirmed HTTP 401 keeps sign-in advice in Settings and preserves the exact 401 diagnostic in credential status after refresh.
    let h_401 = harness().await;
    let mut h_401 = h_401;
    std::sync::Arc::get_mut(&mut h_401.state.config)
        .unwrap()
        .codex_gateway = Some(
        crate::gateway::client::Admin::new(
            gateway.uri().parse().unwrap(),
            "fake-credentials-scope".into(),
        )
        .unwrap(),
    );
    fail_one_job(
        &h_401,
        "u1",
        JobOutcome::Failed {
            kind: JobFailureKind::CredentialRelink,
            message: "relink needed".into(),
        },
        "relink needed",
    )
    .await;
    let diag_401 = LlmCallDiagnostic::from_upstream(Some(401), Some("invalid_credentials"));
    let gw_401_at = Timestamp::now() - jiff::SignedDuration::from_secs(2);
    let gw_401 = CredentialStatus {
        telemetry: contracts::gateway::CredentialTelemetry {
            link_generation: Some(1),
            ..Default::default()
        },
        challenge: None,
        mode: CredentialMode::ChatgptPlan,
        state: CredentialState::RelinkNeeded,
        relink_reason: Some(contracts::gateway::RelinkReason::Terminal),
        label: Some("u1@example.invalid".into()),
        plan: Some("plus".into()),
        paused_until: None,
        last_call: Some(LlmCallOutcome {
            at: gw_401_at,
            status: LlmCallStatus::from_diagnostic(diag_401),
        }),
    };
    Mock::given(method("GET"))
        .and(path("/admin/credentials/u1/link"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&gw_401))
        .expect(1)
        .mount(&gateway)
        .await;
    Mock::given(method("GET"))
        .and(path("/admin/credentials/u1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&gw_401))
        .expect(1)
        .mount(&gateway)
        .await;
    let (status, relink_codex) = h_401.get("/api/v1/settings/codex/link").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(relink_codex["state"], "relink_needed");
    assert_eq!(
        relink_codex["last_call"]["status"]["diagnostic"]["http_status"],
        401
    );
    assert_eq!(
        relink_codex["last_call"]["status"]["diagnostic"]["upstream_code"],
        "invalid_credentials"
    );
    let relink_settings = h_401.llm_status().await;
    assert_eq!(
        relink_settings["status"]["message"],
        "Link your Codex account in Settings"
    );
    gateway.reset().await;

    // Concurrent duplicate test for the same user is rejected immediately without calling the gateway twice.
    let working_at: contracts::time::Timestamp = "2026-12-18T12:01:00Z".parse().unwrap();
    let ok_result = LlmTestResult {
        at: working_at,
        mode: CredentialMode::Sub2api,
        model: "gpt-6.2-sol".into(),
        duration_ms: 80,
        status: LlmCallStatus::Working,
    };
    let mut working_status = gw_status.clone();
    working_status.mode = CredentialMode::Sub2api;
    working_status.last_call = Some(LlmCallOutcome {
        at: working_at,
        status: LlmCallStatus::Working,
    });
    Mock::given(method("POST"))
        .and(path("/admin/credentials/u1/test"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(200))
                .set_body_json(&ok_result),
        )
        .expect(1)
        .mount(&gateway)
        .await;
    Mock::given(method("GET"))
        .and(path("/admin/credentials/u1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&working_status))
        .expect(1)
        .mount(&gateway)
        .await;

    let first = h.send("POST", TEST_LLM.path, Some(&h.cookie), true, None);
    let second = async {
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        h.send("POST", TEST_LLM.path, Some(&h.cookie), true, None)
            .await
    };
    let ((s1, b1), (s2, b2)) = tokio::join!(first, second);
    assert_eq!(s1, StatusCode::OK, "{b1}");
    assert_eq!(s2, StatusCode::CONFLICT, "{b2}");
    assert_eq!(b2["code"], "conflict");
    assert_eq!(h.llm_status().await["status"]["state"], "working");
    gateway.reset().await;

    // Runner ModelUnavailable and UpstreamRejected have concrete messages even without gateway sync.
    for (kind, expected_snippet) in [
        (
            JobFailureKind::ModelUnavailable,
            "selected model is unavailable",
        ),
        (
            JobFailureKind::UpstreamRejected,
            "rejected before or by the LLM provider",
        ),
        (
            JobFailureKind::WorkerUnavailable,
            "worker running the LLM job",
        ),
        (
            JobFailureKind::WorkerLost,
            "worker running the LLM job disconnected",
        ),
    ] {
        let h2 = harness().await;
        fail_one_job(
            &h2,
            "u1",
            JobOutcome::Failed {
                kind,
                message: "raw-canary".into(),
            },
            "raw-canary",
        )
        .await;
        let llm = h2.llm_status().await;
        let message = llm["status"]["message"].as_str().unwrap();
        assert!(message.contains(expected_snippet), "{kind:?}: {message}");
        assert!(!message.contains("server log"), "{kind:?}: {message}");
        assert!(!message.contains("raw-canary"), "{kind:?}: {message}");
    }
    let _ = (
        LlmErrorCode::ModelUnavailable,
        UpstreamErrorCode::ModelUnavailable,
    );
}

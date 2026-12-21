use super::*;
use axum::body::Bytes;
use serde_json::json;

#[test]
fn body_policy_covers_responses_lite_and_nested_namespaces() {
    let valid = json!({"store":false,"stream":true,"input":[{"type":"additional_tools","tools":[
        {"type":"namespace","name":"functions","tools":[{"type":"custom","name":"exec"}]}
    ]}]});
    assert!(validate_body(&valid).is_ok());
    for kind in [
        "web_search",
        "image_generation",
        "mcp",
        "file_search",
        "unknown",
    ] {
        let mut bad = valid.clone();
        bad["input"][0]["tools"][0]["tools"][0]["type"] = json!(kind);
        assert!(validate_body(&bad).is_err(), "{kind}");
        assert!(
            validate_body(&json!({"store":false,"stream":true,"tools":[{"type":kind}]})).is_err()
        );
    }
    for bad in [
        json!({}),
        json!({"store":true,"stream":true}),
        json!({"store":false,"stream":false}),
        json!({"store":false,"stream":true,"previous_response_id":null}),
        json!({"store":false,"stream":true,"tools":{}}),
    ] {
        assert!(validate_body(&bad).is_err());
    }
}

use contracts::{
    gateway::{CredentialState, RelinkReason},
    ids::UserId,
    job::result::Usage,
    runtime::ContainerId,
};
use std::{sync::Arc, time::Duration};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

async fn fixture() -> (tempfile::TempDir, MockServer, Arc<Gateway>, UserId) {
    let dir = tempfile::tempdir().expect("temp");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
        .expect("private directory");
    let upstream = MockServer::start().await;
    let gateway = Gateway::for_test(dir.path(), &upstream.uri()).expect("gateway");
    let user = UserId("payer-1".into());
    (dir, upstream, Arc::new(gateway), user)
}

fn bundle(expiry: i64) -> auth::Bundle {
    auth::Bundle {
        access: "fake-access".into(),
        refresh: "fake-refresh-0".into(),
        id_token: "fake-id".into(),
        account: "fake-account".into(),
        label: "fake@example.invalid".into(),
        plan: "plus".into(),
        fedramp: false,
        expires_at: expiry,
        earliest_refresh_at: None,
        scope: "openid offline_access".into(),
    }
}

async fn seed(g: &Gateway, user: &UserId, value: auth::Bundle) {
    let mut tx = g.store.lock(user).await.expect("lock");
    tx.record.bundle = Some(value);
    tx.save().expect("seed");
}

fn token_json(refresh: &str) -> serde_json::Value {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let claims = json!({"iss":"https://auth.openai.com","aud":auth::CLIENT_ID,"exp":now()+3600,
        "email":"fake@example.invalid","https://api.openai.com/auth": {
            "chatgpt_account_id":"fake-account","chatgpt_plan_type":"plus","chatgpt_account_is_fedramp":false}});
    let jwt = format!("e30.{}.fake", URL_SAFE_NO_PAD.encode(claims.to_string()));
    json!({"access_token":"fake-access-1","refresh_token":refresh,"id_token":jwt,
        "expires_in":3600,"earliest_refresh_at":now()+3000,"scope":"openid offline_access","token_type":"Bearer"})
}

#[tokio::test]
async fn refresh_is_near_expiry_only_and_respects_earliest_timing() {
    let (_d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 864000)).await;
    assert_eq!(
        g.access(&u, None).await.expect("access").token.expose(),
        "fake-access"
    );
    let mut b = bundle(now() + 30);
    b.earliest_refresh_at = Some(now() + 20);
    seed(&g, &u, b).await;
    assert_eq!(
        g.access(&u, None)
            .await
            .expect("not before earliest")
            .token
            .expose(),
        "fake-access"
    );
    assert!(up.received_requests().await.expect("requests").is_empty());
    g.shutdown().await;
}

#[tokio::test]
async fn replica_race_exchanges_once_and_commits_before_use() {
    let (d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 5)).await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(token_json("fake-refresh-1")))
        .expect(1)
        .mount(&up)
        .await;
    let other = Gateway::for_test(d.path(), &up.uri()).expect("replica");
    let (a, b) = tokio::join!(g.access(&u, None), other.access(&u, None));
    assert_eq!(a.expect("first").token.expose(), "fake-access-1");
    assert_eq!(b.expect("second").token.expose(), "fake-access-1");
    let tx = g.store.lock(&u).await.expect("read");
    assert_eq!(tx.record.generation, 1);
    assert!(!tx.record.inflight);
    assert_eq!(
        tx.record.bundle.as_ref().expect("bundle").refresh.expose(),
        "fake-refresh-1"
    );
    drop(tx);
    let reqs = up.received_requests().await.expect("requests");
    assert_eq!(
        reqs[0].body_json::<serde_json::Value>().expect("body")["refresh_reason"],
        "proactive_expiry"
    );
    g.shutdown().await;
    other.shutdown().await;
}

#[tokio::test]
async fn unknown_exchange_never_replays_and_terminal_errors_stay_distinct() {
    for (status, body, reason) in [
        (500, json!({}), RelinkReason::Quarantined),
        (
            200,
            json!({"access_token":"incomplete"}),
            RelinkReason::Quarantined,
        ),
        (401, json!({}), RelinkReason::Terminal),
        (
            400,
            json!({"error":"invalid_grant"}),
            RelinkReason::Terminal,
        ),
        (
            400,
            json!({"error":{"code":"refresh_token_reused"}}),
            RelinkReason::Terminal,
        ),
    ] {
        let (_d, up, g, u) = fixture().await;
        seed(&g, &u, bundle(now() + 1)).await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .expect(1)
            .mount(&up)
            .await;
        assert!(g.access(&u, None).await.is_err());
        assert!(g.access(&u, None).await.is_err());
        assert_eq!(
            g.status(&u).await.expect("status").relink_reason,
            Some(reason)
        );
        g.shutdown().await;
    }
}

#[tokio::test]
async fn disconnected_refresh_commits_and_shutdown_waits_for_it() {
    let (d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 1)).await;
    let stale = std::fs::read(g.store.record_path(&u)).expect("backup");
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(token_json("fake-refresh-1"))
                .set_delay(Duration::from_millis(200)),
        )
        .expect(1)
        .mount(&up)
        .await;
    let task = {
        let g = g.clone();
        let u = u.clone();
        tokio::spawn(async move { g.access(&u, None).await })
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while up.received_requests().await.expect("requests").is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("request sent");
    task.abort();
    assert!(matches!(task.await, Err(error) if error.is_cancelled()));
    g.shutdown().await;
    let other = Gateway::for_test(d.path(), &up.uri()).expect("restart");
    assert!(other.access(&u, None).await.is_ok());
    assert_eq!(
        other.store.lock(&u).await.expect("read").record.generation,
        1
    );
    std::fs::write(g.store.record_path(&u), stale).expect("simulate stale snapshot");
    assert!(other.access(&u, None).await.is_err());
    other.shutdown().await;
}

#[tokio::test]
async fn failed_persistence_after_exchange_never_publishes_replacement() {
    let (_d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 1)).await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(token_json("fake-refresh-1")))
        .expect(1)
        .mount(&up)
        .await;
    g.store
        .fail_after_marker
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(g.access(&u, None).await, Err(Error::Io(_))));
    g.store
        .fail_after_marker
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(g.access(&u, None).await, Err(Error::Unlinked)));
    assert_eq!(
        g.status(&u).await.expect("status").relink_reason,
        Some(RelinkReason::Quarantined)
    );
    g.shutdown().await;
}

#[tokio::test]
async fn key_rotation_is_local_and_explicit_unlink_revokes_only_its_payer() {
    let (_d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 3600)).await;
    let other = UserId("payer-2".into());
    seed(&g, &other, bundle(now() + 3600)).await;
    let container = ContainerId::Judge { payer: u.clone() };
    let a = g.mint(&container).await.expect("key");
    let b = g.mint(&container).await.expect("rotate");
    assert!(g.authenticate(a.key.expose()).await.is_err());
    assert!(g.authenticate(b.key.expose()).await.is_ok());
    g.revoke(&container).await.expect("local revoke");
    assert!(up.received_requests().await.expect("requests").is_empty());
    Mock::given(method("POST"))
        .and(path("/oauth/revoke"))
        .respond_with(ResponseTemplate::new(500))
        .expect(1)
        .mount(&up)
        .await;
    g.unlink(&u, None).await.expect("best effort unlink");
    assert!(g.access(&other, None).await.is_ok());
    assert!(g.access(&u, None).await.is_err());
    g.shutdown().await;
}

#[tokio::test]
async fn usage_deduplicates_response_ids_across_keys_and_restart_without_time_windows() {
    let (d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 3600)).await;
    let key = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .expect("key");
    let usage = Usage {
        input_tokens: 9,
        cached_input_tokens: 3,
        output_tokens: 2,
        requests: Some(1),
    };
    g.store
        .meter(&u, &key.id, "response-a", usage, 0)
        .await
        .expect("meter");
    g.store
        .meter(&u, &key.id, "response-a", usage, 0)
        .await
        .expect("duplicate");
    let next = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .expect("rotate");
    g.store
        .meter(&u, &next.id, "response-a", usage, 0)
        .await
        .expect("cross-key duplicate");
    g.store
        .meter(&u, &key.id, "response-final", usage, 0)
        .await
        .expect("late final");
    let other = Gateway::for_test(d.path(), &up.uri()).expect("restart");
    assert_eq!(
        other
            .usage(&u, None)
            .await
            .expect("usage")
            .usage
            .input_tokens,
        18
    );
    assert_eq!(
        other
            .usage(&u, Some(&key.id))
            .await
            .expect("key usage")
            .usage
            .requests,
        Some(2)
    );
    assert_eq!(
        other
            .usage(&u, Some(&next.id))
            .await
            .expect("next usage")
            .usage
            .input_tokens,
        0
    );
    g.shutdown().await;
    other.shutdown().await;
}

#[tokio::test]
async fn failed_link_preserves_existing_connection_and_does_not_revoke() {
    let (_d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 3600)).await;
    Mock::given(method("POST"))
        .and(path("/api/accounts/deviceauth/usercode"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&up)
        .await;
    assert!(g.begin_link(&u).await.is_err());
    assert_eq!(
        g.status(&u).await.expect("status").state,
        CredentialState::Linked
    );
    assert_eq!(
        g.access(&u, None).await.expect("old access").token.expose(),
        "fake-access"
    );
    g.shutdown().await;
}

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use tower::ServiceExt;
use wiremock::matchers::header;

async fn call(
    router: axum::Router,
    method: &str,
    path: &str,
    bearer: &str,
    body: serde_json::Value,
) -> axum::response::Response {
    router
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", format!("Bearer {bearer}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .expect("request"),
        )
        .await
        .expect("response")
}
async fn collect(response: axum::response::Response) -> axum::body::Bytes {
    response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes()
}

#[tokio::test]
async fn model_listener_logs_rejection_reasons_without_request_data() {
    let (_dir, upstream, gateway, user) = fixture().await;
    seed(&gateway, &user, bundle(now() + 3600)).await;
    let key = gateway
        .mint(&ContainerId::Judge { payer: user })
        .await
        .expect("key");
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(429).set_body_string("private-upstream-body"))
        .expect(1)
        .mount(&upstream)
        .await;
    let logs = crate::test_support::logs::LogCapture::start();
    for (method, path, body, status, reason) in [
        (
            "GET",
            "/v1/private-path?token=private-query",
            json!(null),
            404,
            "unsupported_route",
        ),
        (
            "GET",
            "/v1/responses",
            json!(null),
            405,
            "unsupported_method",
        ),
        (
            "GET",
            "/v1/models?unexpected=private-query",
            json!(null),
            400,
            "invalid_models_query",
        ),
        (
            "POST",
            "/v1/responses",
            json!({"store":false,"stream":true,"privateFieldName":"private-field-value"}),
            400,
            "unsupported_field",
        ),
        (
            "POST",
            "/v1/responses",
            json!({"store":false,"stream":true,"tools":[{"type":"privateToolName"}]}),
            400,
            "unsupported_tool",
        ),
        (
            "POST",
            "/v1/responses",
            json!({"store":false,"stream":false}),
            400,
            "stream_must_be_true",
        ),
        (
            "POST",
            "/v1/responses",
            json!({"store":false,"stream":true,"input":[{"text":"private-prompt"}]}),
            429,
            "upstream_rejected",
        ),
    ] {
        let response = call(gateway.model_router(), method, path, key.key.expose(), body).await;
        assert_eq!(response.status().as_u16(), status);
        let captured = logs.text();
        let line = captured.lines().last().unwrap_or_default();
        assert!(line.contains("gateway model request rejected"), "{line}");
        assert!(line.contains(&format!("reason={reason:?}")), "{line}");
        assert!(line.contains(&format!("status={status}")), "{line}");
        let route = match reason {
            "unsupported_route" => "other",
            "invalid_models_query" => "models",
            _ => "responses",
        };
        assert!(line.contains(&format!("route={route:?}")), "{line}");
        if status == 429 {
            assert!(line.contains("upstream_status=429"), "{line}");
        }
    }
    let captured = logs.text();
    assert_eq!(
        captured.matches("gateway model request rejected").count(),
        7
    );
    for sensitive in [
        "private-path",
        "private-query",
        "privateFieldName",
        "private-field-value",
        "privateToolName",
        "private-prompt",
        "private-upstream-body",
        key.key.expose(),
    ] {
        assert!(
            !captured.contains(sensitive),
            "gateway logged sensitive data"
        );
    }
    gateway.shutdown().await;
}

#[tokio::test]
async fn only_a_live_key_can_reach_model_json_parsing() {
    let (_dir, upstream, gateway, user) = fixture().await;
    seed(&gateway, &user, bundle(now() + 3600)).await;
    let key = gateway
        .mint(&ContainerId::Judge { payer: user })
        .await
        .expect("key");
    let logs = crate::test_support::logs::LogCapture::start();
    for (bearer, status, reason) in [
        ("bad-key", StatusCode::UNAUTHORIZED, "invalid_virtual_key"),
        (key.key.expose(), StatusCode::BAD_REQUEST, "invalid_json"),
    ] {
        let response = gateway
            .model_router()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/responses")
                    .header("authorization", format!("Bearer {bearer}"))
                    .body(Body::from("{malformed-private-body"))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), status);
        assert!(
            logs.text()
                .lines()
                .last()
                .unwrap_or_default()
                .contains(reason)
        );
    }
    assert!(!logs.text().contains("malformed-private-body"));
    assert!(
        upstream
            .received_requests()
            .await
            .expect("requests")
            .is_empty()
    );
    gateway.shutdown().await;
}

#[tokio::test]
async fn listeners_scopes_and_plan_only_link_contract_do_not_cross() {
    let (_d, up, g, _u) = fixture().await;
    for path in [
        "/admin/keys/mint",
        "/admin/credentials/payer-1/link",
        "/v1/responses/compact",
        "/oauth/token",
    ] {
        assert_eq!(
            call(g.model_router(), "POST", path, &"c".repeat(32), json!({}))
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        call(
            g.admin_router(),
            "POST",
            "/v1/responses",
            &"k".repeat(32),
            json!({})
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(
            g.admin_router(),
            "GET",
            "/admin/credentials/payer-1",
            &"k".repeat(32),
            json!({})
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            g.admin_router(),
            "POST",
            "/admin/keys/mint",
            &"c".repeat(32),
            json!({})
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    for body in [
        json!({"mode":"api_key"}),
        json!({"mode":"chatgpt_plan","token":"x"}),
        json!({"mode":"chatgpt_plan","base_url":"http://evil.invalid"}),
    ] {
        assert_eq!(
            call(
                g.admin_router(),
                "POST",
                "/admin/credentials/payer-1/link",
                &"c".repeat(32),
                body
            )
            .await
            .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    assert_eq!(
        call(
            g.model_router(),
            "POST",
            "/v1/responses",
            "bad-key",
            json!({"store":false,"stream":true})
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(up.received_requests().await.expect("requests").is_empty());
    g.shutdown().await;
}

#[tokio::test]
async fn persistent_upstream_401_is_confirmed_without_refresh_or_revoke() {
    let (_d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 864000)).await;
    let key = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .expect("key");
    let upstream_id = "req_123456789abcdeffedcba98765432100";
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(401)
                .insert_header("x-request-id", upstream_id)
                .set_body_json(json!({"error":"revoked"})),
        )
        .expect(2)
        .mount(&up)
        .await;
    let logs = crate::test_support::logs::LogCapture::start();
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        key.key.expose(),
        json!({"store":false,"stream":true}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let captured = logs.text();
    assert!(
        captured.contains("status=403 upstream_status=401"),
        "{captured}"
    );
    assert!(!captured.contains(upstream_id));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&collect(response).await).expect("json")["error"]
            ["code"],
        "credential_unlinked"
    );
    assert_eq!(
        g.status(&u).await.expect("status").relink_reason,
        Some(RelinkReason::Terminal)
    );
    assert_eq!(up.received_requests().await.expect("requests").len(), 2);
    g.shutdown().await;
}

#[tokio::test]
async fn rejected_old_generation_uses_committed_successor_without_refresh() {
    let (_d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 864000)).await;
    let mut tx = g.store.lock(&u).await.expect("lock");
    tx.record.generation = 1;
    tx.record.bundle.as_mut().expect("bundle").access = "replacement".into();
    tx.save().expect("commit");
    drop(tx);
    assert_eq!(
        g.access(&u, Some(0)).await.expect("reload").token.expose(),
        "replacement"
    );
    assert!(up.received_requests().await.expect("requests").is_empty());
    g.shutdown().await;
}

#[tokio::test]
async fn body_rejection_never_reaches_backend_and_key_expiry_is_401() {
    let (_d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 3600)).await;
    let key = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .expect("key");
    let response = call(g.model_router(), "POST", "/v1/responses", key.key.expose(), json!({"store":false,"stream":true,"input":[{"type":"additional_tools","tools":[{"type":"image_generation"}]}]})).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let mut tx = g.store.lock(&u).await.expect("lock");
    tx.record.keys.get_mut(&key.id).expect("key").expires_at = now() - 1;
    tx.save().expect("save");
    drop(tx);
    assert_eq!(
        call(
            g.model_router(),
            "GET",
            "/v1/models",
            key.key.expose(),
            json!({})
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(up.received_requests().await.expect("requests").is_empty());
    g.shutdown().await;
}

#[tokio::test]
async fn models_revalidate_per_payer_cache_and_strip_sensitive_headers() {
    let (_d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 3600)).await;
    let key = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .expect("key");
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"models":[{"slug":"fake-model"}]}))
                .insert_header("x-models-etag", "test-etag")
                .insert_header("set-cookie", "secret")
                .insert_header("cf-ray", "private")
                .insert_header("x-codex-turn-state", "next"),
        )
        .up_to_n_times(1)
        .expect(1)
        .mount(&up)
        .await;
    let response = call(
        g.model_router(),
        "GET",
        "/v1/models?client_version=0.171.0",
        key.key.expose(),
        json!({}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key("set-cookie"));
    assert!(!response.headers().contains_key("cf-ray"));
    assert_eq!(response.headers()["x-codex-turn-state"], "next");
    let expected = collect(response).await;
    up.reset().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .and(header("if-none-match", "test-etag"))
        .respond_with(ResponseTemplate::new(304))
        .expect(1)
        .mount(&up)
        .await;
    let response = call(
        g.model_router(),
        "GET",
        "/v1/models",
        key.key.expose(),
        json!({}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(collect(response).await, expected);
    up.reset().await;
    Mock::given(path("/models"))
        .respond_with(ResponseTemplate::new(503).set_body_string("model catalogue unavailable"))
        .expect(1)
        .mount(&up)
        .await;
    assert_eq!(
        call(
            g.model_router(),
            "GET",
            "/v1/models",
            key.key.expose(),
            json!({})
        )
        .await
        .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    g.shutdown().await;
}

fn completed(id: &str) -> String {
    format!(
        "data: {}\r\n\r\n",
        json!({"type":"response.completed","response":{"id":id,"usage":{
        "input_tokens":10,"input_tokens_details":{"cached_tokens":4},"output_tokens":2}}})
    )
}

#[tokio::test]
async fn sse_without_content_type_is_forwarded_and_final_id_metered_after_disconnect() {
    let (_d, up, g, u) = fixture().await;
    let mut b = bundle(now() + 3600);
    b.fedramp = true;
    seed(&g, &u, b).await;
    let key = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .expect("key");
    let body = format!(
        "{}{}{}",
        completed("one"),
        completed("two"),
        completed("two")
    );
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer fake-access"))
        .and(header("chatgpt-account-id", "fake-account"))
        .and(header("accept-encoding", "identity"))
        .and(header("x-openai-fedramp", "true"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(body.clone()))
        .expect(2)
        .mount(&up)
        .await;
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        key.key.expose(),
        json!({"store":false,"stream":true}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(collect(response).await.as_ref(), body.as_bytes());
    assert_eq!(
        g.usage(&u, Some(&key.id))
            .await
            .expect("usage")
            .usage
            .input_tokens,
        20
    );
    drop(
        call(
            g.model_router(),
            "POST",
            "/v1/responses",
            key.key.expose(),
            json!({"store":false,"stream":true}),
        )
        .await,
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if g.tasks.lock().await.is_empty() {
                break;
            }
            {
                let mut tasks = g.tasks.lock().await;
                while tasks.try_join_next().is_some() {}
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("drained");
    assert_eq!(
        g.usage(&u, None).await.expect("usage").usage.input_tokens,
        20
    );
    g.shutdown().await;
}

#[tokio::test]
async fn usage_limit_body_and_headers_are_preserved_and_pause_is_stored() {
    usage_limit_response(false).await;
}

#[tokio::test]
async fn quota_on_replacement_first_call_with_existing_key_pauses_the_new_link() {
    usage_limit_response(true).await;
}

async fn usage_limit_response(relink: bool) {
    let (_d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 3600)).await;
    let key = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .expect("key");
    let account = if relink {
        replace_account(&g, &u, "replacement").await;
        "replacement"
    } else {
        "fake-account"
    };
    let reset = now() + 100;
    let body = json!({"error":{"type":"usage_limit_reached","resets_at":reset}});
    Mock::given(path("/responses"))
        .and(header("chatgpt-account-id", account))
        .respond_with(
            ResponseTemplate::new(429)
                .set_body_json(&body)
                .insert_header("x-codex-primary-used-percent", "100")
                .insert_header("x-codex-primary-window-minutes", "300")
                .insert_header("x-codex-primary-reset-at", reset.to_string())
                .insert_header("retry-after", "100"),
        )
        .expect(1)
        .mount(&up)
        .await;
    let before = Timestamp::now();
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        key.key.expose(),
        json!({"store":false,"stream":true}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()["retry-after"], "100");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&collect(response).await).expect("json"),
        body
    );
    assert_eq!(
        g.usage(&u, None)
            .await
            .expect("usage")
            .resets_at
            .expect("reset")
            .as_second(),
        reset
    );
    let status = g.status(&u).await.unwrap();
    assert_eq!(status.telemetry.link_generation, relink.then_some(1));
    assert_eq!(status.paused_until.map(Timestamp::as_second), Some(reset));
    let sample = status.telemetry.primary.unwrap();
    assert_eq!(sample.used_percent, Some(100.0));
    assert_eq!(sample.window_minutes, Some(300));
    assert_eq!(sample.resets_at.map(Timestamp::as_second), Some(reset));
    assert!((before..=Timestamp::now()).contains(&sample.observed_at.unwrap()));
    g.shutdown().await;
}

async fn mock_device_login(up: &MockServer) {
    Mock::given(path("/api/accounts/deviceauth/usercode"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"device_auth_id":"fake-device","user_code":"ABC-FAKE","interval":"1"}),
        ))
        .expect(1)
        .mount(up)
        .await;
    Mock::given(path("/api/accounts/deviceauth/token"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!({"authorization_code":"fake-code","code_verifier":"fake-pkce"}),
            ),
        )
        .expect(1)
        .mount(up)
        .await;
    Mock::given(path("/oauth/token"))
        .and(wiremock::matchers::body_string_contains(
            "grant_type=authorization_code",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(token_json("fake-refresh-1")))
        .expect(1)
        .mount(up)
        .await;
}

#[tokio::test]
async fn staged_device_link_commits_without_refresh_and_keeps_secrets_gateway_only() {
    let (d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 3600)).await;
    {
        let mut tx = g.store.lock(&u).await.unwrap();
        tx.record.last_call = Some(contracts::job::result::LlmCallOutcome {
            at: Timestamp::now(),
            status: contracts::job::result::LlmCallStatus::NotWorking {
                message: "old quota".into(),
                diagnostic: None,
            },
        });
        tx.record.observe_limits(
            [("x-codex-primary-used-percent".into(), "80".into())].into(),
            Timestamp::now(),
        );
        tx.save().unwrap();
    }
    mock_device_login(&up).await;
    let response = call(
        g.admin_router(),
        "POST",
        "/admin/credentials/payer-1/link",
        &"c".repeat(32),
        json!({"mode":"chatgpt_plan"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let code: serde_json::Value = serde_json::from_slice(&collect(response).await).expect("code");
    assert_eq!(code["user_code"], "ABC-FAKE");
    assert_eq!(code.as_object().expect("object").len(), 3);
    let restored = call(
        g.admin_router(),
        "GET",
        "/admin/credentials/payer-1/link",
        &"c".repeat(32),
        json!(null),
    )
    .await;
    let restored: serde_json::Value = serde_json::from_slice(&collect(restored).await).unwrap();
    assert_eq!(restored["challenge"], code);
    assert_eq!(restored["state"], "linking");
    assert!(g.status(&u).await.unwrap().telemetry.linked_at.is_none());
    assert_eq!(
        g.store
            .lock(&u)
            .await
            .expect("old during link")
            .record
            .bundle
            .as_ref()
            .expect("bundle")
            .refresh
            .expose(),
        "fake-refresh-0"
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while g.store.lock(&u).await.expect("read").record.generation == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("linked");
    assert_eq!(
        g.store
            .lock(&u)
            .await
            .expect("linked")
            .record
            .bundle
            .as_ref()
            .expect("bundle")
            .refresh
            .expose(),
        "fake-refresh-1"
    );
    let linked = g.status(&u).await.unwrap();
    assert!(linked.last_call.is_none());
    assert_eq!(linked.telemetry.link_generation, Some(1));
    assert!(linked.telemetry.linked_at.is_some());
    assert!(linked.telemetry.primary.is_none());
    assert!(g.status_view(&u, true).await.unwrap().challenge.is_none());
    let sealed = std::fs::read(g.store.record_path(&u)).expect("sealed");
    assert!(!sealed.windows(12).any(|w| w == b"fake-refresh"));
    assert!(
        std::fs::read_dir(d.path().join("users"))
            .expect("users")
            .all(|p| !p
                .expect("path")
                .file_name()
                .to_string_lossy()
                .contains("payer"))
    );
    g.shutdown().await;
}

#[tokio::test]
async fn unlink_during_device_start_cannot_resurrect_connection() {
    let (_d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 3600)).await;
    Mock::given(path("/api/accounts/deviceauth/usercode"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(100))
                .set_body_json(json!({
            "device_auth_id":"fake-device","user_code":"FAKE","interval":1})),
        )
        .expect(1)
        .mount(&up)
        .await;
    Mock::given(path("/oauth/revoke"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&up)
        .await;
    let task = {
        let g = g.clone();
        let u = u.clone();
        tokio::spawn(async move { g.begin_link(&u).await.is_ok() })
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while up.received_requests().await.expect("requests").is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("request");
    g.unlink(&u, None).await.expect("unlink");
    assert!(!task.await.expect("link task"));
    assert!(g.access(&u, None).await.is_err());
    g.shutdown().await;
}

#[test]
fn claim_validation_rejects_wrong_issuer_audience_scope_and_workspace_shape() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let valid = token_json("fake-refresh-1");
    assert!(auth::parse_bundle(valid.clone()).is_some());
    for field in ["iss", "aud", "exp", "https://api.openai.com/auth"] {
        let mut token = valid.clone();
        let jwt = token["id_token"].as_str().expect("jwt");
        let mut claims: serde_json::Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(jwt.split('.').nth(1).expect("claims"))
                .expect("base64"),
        )
        .expect("json");
        claims[field] = json!("wrong");
        token["id_token"] = json!(format!(
            "e30.{}.fake",
            URL_SAFE_NO_PAD.encode(claims.to_string())
        ));
        assert!(auth::parse_bundle(token).is_none(), "{field}");
    }
    let mut token = valid;
    token["scope"] = json!("openid");
    assert!(auth::parse_bundle(token).is_none());
}

#[tokio::test]
async fn replica_unlink_fences_a_pending_device_link() {
    let (d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 3600)).await;
    Mock::given(path("/api/accounts/deviceauth/usercode"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!({"device_auth_id":"fake-device","user_code":"FAKE","interval":1}),
            ),
        )
        .expect(1)
        .mount(&up)
        .await;
    Mock::given(path("/api/accounts/deviceauth/token"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!({"authorization_code":"fake-code","code_verifier":"fake-pkce"}),
            ),
        )
        .mount(&up)
        .await;
    Mock::given(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(token_json("fake-refresh-1")))
        .mount(&up)
        .await;
    Mock::given(path("/oauth/revoke"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&up)
        .await;
    g.begin_link(&u).await.expect("start");
    let other = Gateway::for_test(d.path(), &up.uri()).expect("replica");
    other.unlink(&u, None).await.expect("unlink");
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(g.access(&u, None).await.is_err());
    g.shutdown().await;
    other.shutdown().await;
}

#[tokio::test]
async fn refresh_401_without_json_is_terminal() {
    let (_d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 1)).await;
    Mock::given(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
        .expect(1)
        .mount(&up)
        .await;
    assert!(g.access(&u, None).await.is_err());
    assert_eq!(
        g.status(&u).await.expect("status").relink_reason,
        Some(RelinkReason::Terminal)
    );
    g.shutdown().await;
}

#[test]
fn sse_tap_handles_all_chunk_boundaries() {
    let event = completed("final");
    for split in 0..=event.len() {
        let mut tap = proxy::Tap::default();
        let mut events = tap.push(&event.as_bytes()[..split]).expect("part 1");
        events.extend(tap.push(&event.as_bytes()[split..]).expect("part 2"));
        assert_eq!(events.len(), 1, "split {split}");
    }
}

#[test]
fn hop_headers_and_malformed_usage_cannot_cross_the_boundary() {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "connection",
        "x-codex-turn-state, x-models-etag".parse().expect("header"),
    );
    headers.insert("x-codex-turn-state", "hop".parse().expect("header"));
    headers.insert("x-models-etag", "hop".parse().expect("header"));
    headers.insert("x-oai-request-id", "request".parse().expect("header"));
    let forwarded = proxy::response_headers(&headers);
    assert_eq!(forwarded.len(), 1);
    assert!(forwarded.contains_key("x-oai-request-id"));
    assert!(proxy::completion(&json!({"type":"response.completed","response":{"usage":{"input_tokens":10,"output_tokens":1}}})).is_err());
    assert!(proxy::completion(&json!({"type":"response.completed","response":{"id":"id","usage":{"input_tokens":10,"output_tokens":1,"input_tokens_details":{"cached_tokens":11}}}})).is_err());
}

#[tokio::test]
async fn first_sse_chunk_arrives_before_upstream_finishes() {
    let d = tempfile::tempdir().expect("temp");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).expect("private");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let address = listener.local_addr().expect("address");
    let fake = axum::Router::new().route(
        "/responses",
        axum::routing::post(|| async {
            let stream = futures::stream::unfold(0, |step| async move {
                match step {
                    0 => Some((
                        Ok::<_, std::io::Error>(axum::body::Bytes::from_static(
                            b"data: {\"type\":\"response.in_progress\"}\n\n",
                        )),
                        1,
                    )),
                    1 => {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        Some((Ok(axum::body::Bytes::from(completed("late-final"))), 2))
                    }
                    _ => None,
                }
            });
            Body::from_stream(stream)
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, fake).await });
    let g = Arc::new(Gateway::for_test(d.path(), &format!("http://{address}")).expect("gateway"));
    let u = UserId("stream-payer".into());
    seed(&g, &u, bundle(now() + 3600)).await;
    let key = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .expect("key");
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        key.key.expose(),
        json!({"store":false,"stream":true}),
    )
    .await;
    let mut body = response.into_body();
    let first = tokio::time::timeout(Duration::from_millis(150), body.frame())
        .await
        .expect("streaming, not buffering")
        .expect("frame")
        .expect("chunk");
    assert!(first.into_data().expect("data").starts_with(b"data:"));
    body.collect().await.expect("rest");
    assert_eq!(
        g.usage(&u, Some(&key.id))
            .await
            .expect("usage")
            .usage
            .input_tokens,
        10
    );
    g.shutdown().await;
    server.abort();
    assert!(matches!(server.await, Err(error) if error.is_cancelled()));
}

#[tokio::test]
async fn crash_after_replacement_commit_resolves_the_old_marker() {
    let (d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 1)).await;
    let mut tx = g.store.lock(&u).await.expect("lock");
    tx.begin_refresh().expect("marker");
    tx.record.bundle = Some(bundle(now() + 3600));
    tx.record.generation = 1;
    tx.record.inflight = false;
    tx.save().expect("replacement committed, marker unresolved");
    drop(tx);
    let other = Gateway::for_test(d.path(), &up.uri()).expect("restart");
    assert!(other.access(&u, None).await.is_ok());
    assert_eq!(other.status(&u).await.expect("status").relink_reason, None);
    assert!(up.received_requests().await.expect("requests").is_empty());
    g.shutdown().await;
    other.shutdown().await;
}

#[tokio::test]
async fn retryable_midstream_slowdown_does_not_pause_the_payer() {
    let (_d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 3600)).await;
    let key = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .expect("key");
    let failed = format!(
        "data: {}\n\n",
        json!({"type":"response.failed","response":{"error":{"code":"slow_down","message":"private-remote-detail"}}})
    ).repeat(2);
    let logs = crate::test_support::logs::LogCapture::start();
    Mock::given(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(failed.clone()))
        .expect(1)
        .mount(&up)
        .await;
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        key.key.expose(),
        json!({"store":false,"stream":true}),
    )
    .await;
    assert_eq!(collect(response).await.as_ref(), failed.as_bytes());
    let captured = logs.text();
    assert_eq!(
        captured.matches("gateway model request rejected").count(),
        1,
        "{captured}"
    );
    assert!(captured.contains("upstream_failed_event"));
    assert!(!captured.contains("private-remote-detail"));
    assert_eq!(g.usage(&u, None).await.expect("usage").resets_at, None);
    g.shutdown().await;
}

#[test]
fn body_policy_rejects_unknown_fields_and_hosted_tool_selection() {
    for field in [
        "prompt",
        "conversation",
        "background",
        "unknown",
        "previous_response_id",
    ] {
        let mut body = json!({"store":false,"stream":true});
        body[field] = json!("untrusted");
        assert!(validate_body(&body).is_err(), "{field}");
    }
    for choice in [
        json!({"type":"web_search"}),
        json!("web_search"),
        json!(null),
    ] {
        assert!(validate_body(&json!({"store":false,"stream":true,"tool_choice":choice})).is_err());
    }
    for choice in ["auto", "none", "required"] {
        assert!(validate_body(&json!({"store":false,"stream":true,"tool_choice":choice})).is_ok());
    }
}

#[tokio::test]
async fn refresh_accepts_r6_shape_and_keeps_optional_tokens() {
    for omit_refresh in [false, true] {
        for omit_id in [false, true] {
            let (_d, up, g, u) = fixture().await;
            seed(&g, &u, bundle(now() + 1)).await;
            let mut reply = token_json("fake-refresh-1");
            let object = reply.as_object_mut().expect("object");
            object.remove("scope");
            object.remove("token_type");
            if omit_refresh {
                object.remove("refresh_token");
            }
            if omit_id {
                object.remove("id_token");
            }
            Mock::given(path("/oauth/token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(reply))
                .expect(1)
                .mount(&up)
                .await;
            assert!(
                g.access(&u, None).await.is_ok(),
                "refresh={omit_refresh}, id={omit_id}"
            );
            let tx = g.store.lock(&u).await.expect("record");
            assert_eq!(tx.record.generation, 1);
            assert_eq!(tx.record.reason, None);
            assert!(!tx.record.inflight);
            drop(tx);
            g.shutdown().await;
        }
    }
}

#[tokio::test]
async fn transient_model_401_retries_same_token_without_poisoning_credential() {
    let (_d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 864000)).await;
    let key = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .expect("key");
    Mock::given(path("/responses"))
        .and(header("authorization", "Bearer fake-access"))
        .respond_with(ResponseTemplate::new(401))
        .up_to_n_times(1)
        .with_priority(1)
        .expect(1)
        .mount(&up)
        .await;
    Mock::given(path("/responses"))
        .and(header("authorization", "Bearer fake-access"))
        .respond_with(ResponseTemplate::new(200).set_body_string(completed("confirmed")))
        .expect(1)
        .mount(&up)
        .await;
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        key.key.expose(),
        json!({"store":false,"stream":true}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    collect(response).await;
    assert_eq!(
        g.status(&u).await.expect("status").state,
        CredentialState::Linked
    );
    assert_eq!(up.received_requests().await.expect("requests").len(), 2);
    g.shutdown().await;
}

#[tokio::test]
async fn expired_key_retention_prunes_keys_and_their_index_files() {
    let (_d, _up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 3600)).await;
    let container = ContainerId::Judge { payer: u.clone() };
    let key = g.mint(&container).await.expect("key");
    let mut tx = g.store.lock(&u).await.expect("record");
    tx.record.keys.get_mut(&key.id).expect("key").expires_at = now() - 8 * 86400;
    tx.save().expect("expire");
    drop(tx);
    g.mint(&container).await.expect("prune and mint");
    assert!(
        !g.store
            .lock(&u)
            .await
            .expect("read")
            .record
            .keys
            .contains_key(&key.id)
    );
    assert!(g.store.key_user(&key.id).is_err());
    g.shutdown().await;
}

#[tokio::test]
async fn refresh_outcome_persists_only_redacted_upstream_evidence() {
    let (_d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 1)).await;
    Mock::given(path("/oauth/token"))
        .respond_with(ResponseTemplate::new(400)
            .insert_header("x-request-id", "fake-secret-in-request-id")
            .set_body_json(json!({"error":{"code":"refresh_token_reused","message":"fake-secret-in-body"}})))
        .expect(1).mount(&up).await;
    assert!(g.access(&u, None).await.is_err());
    let tx = g.store.lock(&u).await.expect("record");
    let stored = serde_json::to_value(&tx.record).expect("json");
    assert_eq!(stored["last_auth"]["status"], 400);
    assert_eq!(stored["last_auth"]["code"], "refresh_token_reused");
    assert_eq!(stored["last_auth"]["outcome"], "terminal");
    let evidence = stored["last_auth"].to_string();
    assert!(!evidence.contains("fake-secret"));
    assert!(
        stored["last_auth"]["request_id"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    drop(tx);
    g.shutdown().await;
}

#[tokio::test]
async fn one_key_cannot_exhaust_global_model_capacity() {
    let (_d, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 3600)).await;
    let key = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .expect("key");
    Mock::given(path("/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(800))
                .set_body_string(completed("capacity")),
        )
        .mount(&up)
        .await;
    let mut pending = Vec::new();
    for _ in 0..2 {
        let router = g.model_router();
        let token = key.key.clone();
        pending.push(tokio::spawn(async move {
            collect(
                call(
                    router,
                    "POST",
                    "/v1/responses",
                    token.expose(),
                    json!({"store":false,"stream":true}),
                )
                .await,
            )
            .await
        }));
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while up.received_requests().await.expect("requests").len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("active requests");
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        key.key.expose(),
        json!({"store":false,"stream":true}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    for task in pending {
        task.await.expect("request");
    }
    g.shutdown().await;
}

#[tokio::test]
async fn pruning_response_ids_keeps_lifetime_totals_and_retained_key_totals() {
    let (_d, _up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 3600)).await;
    let key = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .expect("key");
    let usage = Usage {
        input_tokens: 7,
        requests: Some(1),
        ..Usage::default()
    };
    g.store
        .meter(&u, &key.id, "old-response", usage, 0)
        .await
        .expect("meter");
    let mut tx = g.store.lock(&u).await.expect("record");
    tx.record
        .responses
        .get_mut("old-response")
        .expect("meter")
        .recorded_at = now() - 8 * 86400;
    tx.save().expect("age");
    drop(tx);
    assert_eq!(
        g.usage(&u, None)
            .await
            .expect("payer totals")
            .usage
            .input_tokens,
        7
    );
    assert_eq!(
        g.usage(&u, Some(&key.id))
            .await
            .expect("key totals")
            .usage
            .input_tokens,
        7
    );
    assert!(
        g.store
            .lock(&u)
            .await
            .expect("record")
            .record
            .responses
            .is_empty()
    );
    g.store
        .meter(&u, &key.id, "new-response", usage, 0)
        .await
        .expect("meter");
    assert_eq!(
        g.usage(&u, None)
            .await
            .expect("payer totals")
            .usage
            .input_tokens,
        14
    );
    g.shutdown().await;
}

#[tokio::test]
async fn commit_journal_recovers_every_record_witness_rename_window() {
    for boundary in 0..3 {
        let (d, up, g, u) = fixture().await;
        seed(&g, &u, bundle(now() + 3600)).await;
        let record = g.store.record_path(&u);
        let witness = record.with_extension("witness");
        let old_record = std::fs::read(&record).expect("old record");
        let old_witness = std::fs::read(&witness).expect("old witness");
        let mut tx = g.store.lock(&u).await.expect("record");
        tx.record.generation = 1;
        tx.save().expect("commit");
        let revision = tx.record.revision;
        drop(tx);
        let committed = std::fs::read(&record).expect("committed");
        let mut journal = revision.to_be_bytes().to_vec();
        journal.extend_from_slice(&committed);
        std::fs::write(record.with_extension("commit"), journal).expect("crash journal");
        if boundary < 2 {
            std::fs::write(&witness, &old_witness).expect("old witness");
        }
        if boundary == 0 {
            std::fs::write(&record, &old_record).expect("old record");
        }
        let other = Gateway::for_test(d.path(), &up.uri()).expect("restart");
        assert!(other.access(&u, None).await.is_ok(), "boundary {boundary}");
        assert_eq!(
            other.store.lock(&u).await.expect("read").record.generation,
            1
        );
        assert!(!record.with_extension("commit").exists());
        assert!(up.received_requests().await.expect("requests").is_empty());
        g.shutdown().await;
        other.shutdown().await;
    }
}

#[tokio::test]
async fn proven_connect_failure_preserves_the_unsubmitted_generation() {
    let (d, up, _g, u) = fixture().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let addr = listener.local_addr().expect("address");
    drop(listener);
    let g = Gateway::for_test(d.path(), &format!("http://{addr}")).expect("gateway");
    seed(&g, &u, bundle(now() + 1)).await;
    assert!(matches!(g.access(&u, None).await, Err(Error::Http(error)) if error.is_connect()));
    let tx = g.store.lock(&u).await.expect("record");
    assert_eq!(tx.record.generation, 0);
    assert_eq!(tx.record.reason, None);
    assert!(!tx.record.inflight);
    drop(tx);
    assert!(up.received_requests().await.expect("requests").is_empty());
    g.shutdown().await;
}

#[test]
fn secret_tokens_redact_debug_and_support_ids_preserve_only_canonical_shapes() {
    let b = bundle(now() + 3600);
    for token in [b.access, b.refresh, b.id_token] {
        assert!(!format!("{token:?}").contains("fake"));
    }
    let mut headers = axum::http::HeaderMap::new();
    for id in [
        "req_0123456789abcdef0123456789abcdef",
        "12345678-1234-1234-1234-123456789abc",
    ] {
        headers.insert("x-request-id", id.parse().expect("header"));
        assert_eq!(auth::request_id(&headers).as_deref(), Some(id));
    }
    headers.insert("x-request-id", "fake-access-token".parse().expect("header"));
    let id = auth::request_id(&headers).expect("digest");
    assert!(id.starts_with("sha256:"));
    assert!(!id.contains("fake-access"));
}

#[tokio::test]
async fn r6_reply_rejects_account_switch_and_invalid_optional_fields() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    for bad in ["account", "scope", "token_type"] {
        let (_d, up, g, u) = fixture().await;
        seed(&g, &u, bundle(now() + 1)).await;
        let mut reply = token_json("fake-refresh-0");
        if bad == "account" {
            let jwt = reply["id_token"].as_str().expect("jwt");
            let mut claims: serde_json::Value = serde_json::from_slice(
                &URL_SAFE_NO_PAD
                    .decode(jwt.split('.').nth(1).expect("claims"))
                    .expect("decode"),
            )
            .expect("json");
            claims["https://api.openai.com/auth"]["chatgpt_account_id"] = json!("another-account");
            reply["id_token"] = json!(format!(
                "e30.{}.fake",
                URL_SAFE_NO_PAD.encode(claims.to_string())
            ));
        } else {
            reply[bad] = json!("invalid");
        }
        Mock::given(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(reply))
            .expect(1)
            .mount(&up)
            .await;
        assert!(g.access(&u, None).await.is_err(), "{bad}");
        assert_eq!(
            g.status(&u).await.expect("status").relink_reason,
            Some(RelinkReason::Quarantined)
        );
        g.shutdown().await;
    }
}

#[tokio::test]
async fn streaming_deltas_do_not_take_the_record_lock_and_disconnect_releases_permits() {
    let dir = tempfile::tempdir().expect("temp");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).expect("private");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let addr = listener.local_addr().expect("address");
    let fake = axum::Router::new().route(
        "/responses",
        axum::routing::post(|| async {
            Body::from_stream(futures::stream::unfold(0, |step| async move {
                let bytes = match step {
                    0 => Bytes::from_static(b"data: {\"type\":\"response.in_progress\"}\n\n"),
                    1 => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        Bytes::from_static(
                            b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\n\n",
                        )
                    }
                    2 => {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        Bytes::from(completed("after-abandon"))
                    }
                    _ => return None,
                };
                Some((Ok::<_, std::io::Error>(bytes), step + 1))
            }))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, fake).await });
    let g = Arc::new(Gateway::for_test(dir.path(), &format!("http://{addr}")).expect("gateway"));
    let u = UserId("stream-payer".into());
    seed(&g, &u, bundle(now() + 3600)).await;
    let key = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .expect("key");
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        key.key.expose(),
        json!({"store":false,"stream":true}),
    )
    .await;
    let mut body = response.into_body();
    body.frame()
        .await
        .expect("first frame")
        .expect("first chunk");
    let tx = g.store.lock(&u).await.expect("hold credential lock");
    tokio::time::timeout(Duration::from_millis(200), body.frame())
        .await
        .expect("delta forwarding cannot wait for credential lock")
        .expect("frame")
        .expect("chunk");
    drop(tx);
    drop(body);
    tokio::time::timeout(Duration::from_millis(200), async {
        while g.streams.available_permits() != 64 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("prompt permit release before upstream completion");
    tokio::time::timeout(Duration::from_secs(3), async {
        while g
            .usage(&u, Some(&key.id))
            .await
            .expect("usage")
            .usage
            .input_tokens
            != 10
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("bounded drain captures final usage");
    g.shutdown().await;
    server.abort();
    assert!(matches!(server.await, Err(error) if error.is_cancelled()));
}

#[tokio::test]
async fn retired_key_usage_stays_addressable_for_worker_reconciliation() {
    let (_d, _up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 3600)).await;
    let container = ContainerId::Judge { payer: u.clone() };
    let key = g.mint(&container).await.expect("key");
    g.store
        .meter(
            &u,
            &key.id,
            "late-id",
            Usage {
                input_tokens: 12,
                ..Usage::default()
            },
            0,
        )
        .await
        .expect("meter");
    g.mint(&container).await.expect("rotate");
    assert!(g.authenticate(key.key.expose()).await.is_err());
    let response = call(
        g.admin_router(),
        "GET",
        &format!("/admin/keys/{}/usage", key.id),
        &"k".repeat(32),
        json!({}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(&collect(response).await).expect("usage");
    assert_eq!(body["usage"]["input_tokens"], 12);
    g.shutdown().await;
}

#[tokio::test]
async fn refresh_accepts_optional_expiry_and_identity_claim_combinations() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let mut rejected = Vec::new();
    for expires_in in [false, true] {
        for email in [false, true] {
            for plan in [false, true] {
                for id_token in [false, true] {
                    let (_d, up, g, u) = fixture().await;
                    let mut old = bundle(now() + 1);
                    old.label = "stored@example.invalid".into();
                    old.plan = "stored-plan".into();
                    seed(&g, &u, old).await;
                    let exp = now() + 3600;
                    let mut reply = token_json("fake-refresh-1");
                    reply["access_token"] = json!(format!(
                        "e30.{}.fake",
                        URL_SAFE_NO_PAD.encode(json!({"exp":exp}).to_string())
                    ));
                    if !expires_in {
                        reply.as_object_mut().expect("object").remove("expires_in");
                    }
                    if id_token {
                        let mut claims = json!({"iss":"https://auth.openai.com","aud":auth::CLIENT_ID,"exp":exp,
                            "https://api.openai.com/auth":{"chatgpt_account_id":"fake-account"}});
                        if email {
                            claims["email"] = json!("updated@example.invalid");
                        }
                        if plan {
                            claims["https://api.openai.com/auth"]["chatgpt_plan_type"] =
                                json!("updated-plan");
                        }
                        reply["id_token"] = json!(format!(
                            "e30.{}.fake",
                            URL_SAFE_NO_PAD.encode(claims.to_string())
                        ));
                    } else {
                        reply.as_object_mut().expect("object").remove("id_token");
                    }
                    Mock::given(path("/oauth/token"))
                        .respond_with(ResponseTemplate::new(200).set_body_json(reply))
                        .expect(1)
                        .mount(&up)
                        .await;
                    if g.access(&u, None).await.is_err() {
                        rejected.push(format!(
                            "expires_in={expires_in} email={email} plan={plan} id_token={id_token}"
                        ));
                        g.shutdown().await;
                        continue;
                    }
                    let tx = g.store.lock(&u).await.expect("record");
                    let b = tx.record.bundle.as_ref().expect("bundle");
                    assert_eq!(b.expires_at, exp);
                    assert_eq!(
                        b.label,
                        if id_token && email {
                            "updated@example.invalid"
                        } else {
                            "stored@example.invalid"
                        }
                    );
                    assert_eq!(
                        b.plan,
                        if id_token && plan {
                            "updated-plan"
                        } else {
                            "stored-plan"
                        }
                    );
                    assert_eq!(tx.record.generation, 1);
                    assert_eq!(tx.record.reason, None);
                    drop(tx);
                    g.shutdown().await;
                }
            }
        }
    }
    assert!(
        rejected.is_empty(),
        "valid refresh combinations rejected: {rejected:?}"
    );
}

#[tokio::test]
async fn refresh_keeps_expiry_and_account_validation_with_partial_claims() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    for bad in [
        "missing_account",
        "different_account",
        "expired_access",
        "missing_expiry",
    ] {
        let (_d, up, g, u) = fixture().await;
        seed(&g, &u, bundle(now() + 1)).await;
        let mut reply = token_json("fake-refresh-1");
        if bad.ends_with("account") {
            let mut claims = json!({"iss":"https://auth.openai.com","aud":auth::CLIENT_ID,"exp":now()+3600,
                "https://api.openai.com/auth":{}});
            if bad == "different_account" {
                claims["https://api.openai.com/auth"]["chatgpt_account_id"] =
                    json!("other-account");
            }
            reply["id_token"] = json!(format!(
                "e30.{}.fake",
                URL_SAFE_NO_PAD.encode(claims.to_string())
            ));
        } else {
            reply.as_object_mut().expect("reply").remove("expires_in");
            if bad == "expired_access" {
                reply["access_token"] = json!(format!(
                    "e30.{}.fake",
                    URL_SAFE_NO_PAD.encode(json!({"exp":now()-1}).to_string())
                ));
            }
        }
        Mock::given(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(reply))
            .expect(1)
            .mount(&up)
            .await;
        assert!(g.access(&u, None).await.is_err(), "{bad}");
        assert_eq!(
            g.status(&u).await.expect("status").relink_reason,
            Some(RelinkReason::Quarantined)
        );
        g.shutdown().await;
    }
}

#[tokio::test]
async fn meter_capacity_folds_oldest_response_without_rejecting_completion() {
    let (_d, _up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 3600)).await;
    let key = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .expect("key");
    let usage = Usage {
        input_tokens: 7,
        requests: Some(1),
        ..Usage::default()
    };
    let mut tx = g.store.lock(&u).await.expect("lock");
    for i in 0..65536 {
        tx.record.responses.insert(
            format!("response-{i:05}"),
            store::Meter {
                key: key.id.clone(),
                usage,
                recorded_at: now() - if i == 42 { 100 } else { 0 },
            },
        );
    }
    tx.save().expect("seed meters");
    drop(tx);
    g.store
        .meter(&u, &key.id, "new-response", usage, 0)
        .await
        .expect("fold at capacity");
    g.store
        .meter(&u, &key.id, "new-response", usage, 0)
        .await
        .expect("deduplicate");
    let tx = g.store.lock(&u).await.expect("record");
    assert_eq!(tx.record.responses.len(), 65536);
    assert!(!tx.record.responses.contains_key("response-00042"));
    assert_eq!(tx.record.archived_usage.input_tokens, 7);
    assert_eq!(tx.record.keys[&key.id].archived_usage.input_tokens, 7);
    drop(tx);
    assert_eq!(
        g.usage(&u, None)
            .await
            .expect("payer usage")
            .usage
            .input_tokens,
        65537 * 7
    );
    assert_eq!(
        g.usage(&u, Some(&key.id))
            .await
            .expect("key usage")
            .usage
            .input_tokens,
        65537 * 7
    );
    g.shutdown().await;
}

#[tokio::test]
async fn key_capacity_evicts_oldest_expired_key_and_preserves_live_key_and_usage() {
    let (_d, _up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 3600)).await;
    let container = ContainerId::Judge { payer: u.clone() };
    let live = g.mint(&container).await.expect("live key");
    let mut tx = g.store.lock(&u).await.expect("lock");
    for i in 0..4095 {
        tx.record.keys.insert(
            format!("{i:064x}"),
            store::Key {
                container: container.clone(),
                expires_at: now() - if i == 42 { 100 } else { 1 },
                revoked: false,
                archived_usage: Usage::default(),
            },
        );
    }
    let oldest = format!("{:064x}", 42);
    tx.record.responses.insert(
        "old-key-response".into(),
        store::Meter {
            key: oldest.clone(),
            usage: Usage {
                input_tokens: 9,
                ..Usage::default()
            },
            recorded_at: now(),
        },
    );
    tx.save().expect("seed keys");
    drop(tx);
    g.store.index_key(&oldest, &u).expect("index");
    g.store.retire_key(&oldest).expect("retired marker");
    let next = g
        .mint(&ContainerId::Pr {
            pull_request_id: 1,
            payer: u.clone(),
        })
        .await
        .expect("evict expired key");
    let tx = g.store.lock(&u).await.expect("record");
    assert_eq!(tx.record.keys.len(), 4096);
    assert!(!tx.record.keys.contains_key(&oldest));
    assert!(tx.record.keys.contains_key(&live.id));
    assert!(tx.record.keys.contains_key(&next.id));
    drop(tx);
    assert!(g.store.key_user(&oldest).is_err());
    assert!(!g.store.key_live(&oldest));
    assert!(g.authenticate(live.key.expose()).await.is_ok());
    assert_eq!(
        g.usage(&u, None)
            .await
            .expect("payer total")
            .usage
            .input_tokens,
        9
    );
    g.shutdown().await;
}

#[tokio::test]
async fn abandoned_streams_hold_key_permits_until_delayed_usage_is_drained() {
    let dir = tempfile::tempdir().expect("temp");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).expect("private");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let addr = listener.local_addr().expect("address");
    let sequence = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fake = axum::Router::new().route(
        "/responses",
        axum::routing::post(move || {
            let id = sequence.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                Body::from_stream(futures::stream::unfold(0, move |step| async move {
                    let bytes = match step {
                        0 => Bytes::from_static(b"data: {\"type\":\"response.in_progress\"}\n\n"),
                        1 => {
                            tokio::time::sleep(Duration::from_secs(6)).await;
                            let event = completed(&format!("abandoned-{id}"));
                            Bytes::from(format!("{event}{event}"))
                        }
                        _ => return None,
                    };
                    Some((Ok::<_, std::io::Error>(bytes), step + 1))
                }))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, fake).await });
    let g = Arc::new(Gateway::for_test(dir.path(), &format!("http://{addr}")).expect("gateway"));
    let u = UserId("drain-payer".into());
    seed(&g, &u, bundle(now() + 3600)).await;
    let key = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .expect("key");
    for _ in 0..2 {
        let response = call(
            g.model_router(),
            "POST",
            "/v1/responses",
            key.key.expose(),
            json!({"store":false,"stream":true}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        body.frame().await.expect("frame").expect("chunk");
        drop(body);
        tokio::time::timeout(Duration::from_millis(300), async {
            while g.streams.available_permits() != 64 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("live permits released");
    }
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        key.key.expose(),
        json!({"store":false,"stream":true}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let drained = tokio::time::timeout(Duration::from_secs(9), async {
        loop {
            let usage = g.usage(&u, Some(&key.id)).await.expect("usage").usage;
            if usage.input_tokens == 20 {
                assert_eq!(usage.requests, Some(2));
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await;
    drained.expect("all delayed response IDs metered once");
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        key.key.expose(),
        json!({"store":false,"stream":true}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);
    g.shutdown().await;
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn device_link_failures_record_step_status_and_redacted_request_id() {
    #[derive(Clone)]
    struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log").extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let log = Log(Default::default());
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let mut evidence_by_step = Vec::new();
    for step in ["start", "poll", "exchange"] {
        let (_d, up, g, u) = fixture().await;
        seed(&g, &u, bundle(now() + 3600)).await;
        let failure = ResponseTemplate::new(500)
            .insert_header("x-request-id", "fake-device-code-secret")
            .set_body_json(json!({"error":"fake-token-secret"}));
        Mock::given(path("/api/accounts/deviceauth/usercode"))
            .respond_with(if step=="start" { failure.clone() } else { ResponseTemplate::new(200).set_body_json(json!({"device_auth_id":"fake-device-secret","user_code":"FAKE-CODE","interval":1})) })
            .expect(1).mount(&up).await;
        if step != "start" {
            Mock::given(path("/api/accounts/deviceauth/token"))
                .respond_with(if step == "poll" {
                    failure.clone()
                } else {
                    ResponseTemplate::new(200).set_body_json(
                        json!({"authorization_code":"fake-code","code_verifier":"fake-verifier"}),
                    )
                })
                .expect(1)
                .mount(&up)
                .await;
        }
        if step == "exchange" {
            Mock::given(path("/oauth/token"))
                .respond_with(failure)
                .expect(1)
                .mount(&up)
                .await;
        }
        let result = g.begin_link(&u).await;
        assert_eq!(result.is_err(), step == "start");
        let evidence = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let tx = g.store.lock(&u).await.expect("record");
                if tx.record.link_attempt.is_none() {
                    break serde_json::to_value(&tx.record).expect("json")["last_auth"].clone();
                }
                drop(tx);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("link settled");
        g.shutdown().await;
        assert!(
            g.status_view(&u, true).await.unwrap().challenge.is_none(),
            "{step}"
        );
        assert!(
            g.store.lock(&u).await.unwrap().record.challenge.is_none(),
            "{step}"
        );
        assert_eq!(
            g.status(&u).await.expect("stored credential").state,
            CredentialState::Linked
        );
        evidence_by_step.push((step, evidence));
    }
    for (step, evidence) in evidence_by_step {
        assert_eq!(evidence["operation"], "link", "{step}");
        assert_eq!(evidence["outcome"], format!("{step}_failed"));
        assert_eq!(evidence["status"], 500);
        assert_eq!(
            evidence["request_id"],
            format!("sha256:{}", store::digest(b"fake-device-code-secret"))
        );
        assert!(!evidence.to_string().contains("fake-"));
    }
    let logs = String::from_utf8(log.0.lock().expect("log").clone()).expect("utf8");
    for step in ["start", "poll", "exchange"] {
        assert!(
            logs.lines().any(|line| line.contains("WARN")
                && line.contains(&format!("{step}_failed"))
                && line.contains("500")
                && line.contains("sha256:")),
            "missing warning for {step}: {logs}"
        );
    }
    for secret in [
        "fake-device",
        "FAKE-CODE",
        "fake-token",
        "fake-refresh",
        "fake-access",
        "fake-verifier",
    ] {
        assert!(!logs.contains(secret), "secret in lifecycle log");
    }
}

#[tokio::test]
async fn status_telemetry_uses_only_observed_plan_headers_and_persisted_link_time() {
    let (_dir, _up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 86400)).await;
    let before = g.status(&u).await.unwrap();
    assert!(before.telemetry.primary.is_none());
    assert!(before.telemetry.linked_at.is_none());
    let mut tx = g.store.lock(&u).await.unwrap();
    tx.record.linked_at = Some(1_790_000_000);
    tx.record
        .limits
        .insert("x-codex-primary-used-percent".into(), "12.5".into());
    tx.record
        .limits
        .insert("x-codex-primary-reset-at".into(), "1790003600".into());
    tx.record
        .limits
        .insert("x-codex-secondary-used-percent".into(), "NaN".into());
    tx.save().unwrap();
    drop(tx);
    let status = g.status(&u).await.unwrap();
    let primary = status.telemetry.primary.as_ref().unwrap();
    assert_eq!(primary.used_percent, Some(12.5));
    assert_eq!(primary.resets_at.unwrap().as_second(), 1_790_003_600);
    assert!(primary.observed_at.is_none());
    assert!(status.telemetry.secondary.is_none());
    assert!(status.telemetry.tokens_today.is_none());
    assert!(status.telemetry.live_containers.is_none());
    let json = serde_json::to_string(&status).unwrap();
    for secret in ["fake-access", "fake-refresh", "fake-id", "fake-account"] {
        assert!(!json.contains(secret));
    }
}

#[tokio::test]
async fn plan_samples_keep_each_windows_fields_and_observation_time_together() {
    let (_dir, _up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 86400)).await;
    let first = Timestamp::from_second(1_790_000_000).unwrap();
    let second = Timestamp::from_second(1_790_000_100).unwrap();
    let mut tx = g.store.lock(&u).await.unwrap();
    tx.record
        .limits
        .insert("x-codex-secondary-used-percent".into(), "10".into());
    tx.record.observe_limits(
        [
            ("x-codex-primary-used-percent".into(), "50".into()),
            ("x-codex-primary-window-minutes".into(), "300".into()),
        ]
        .into(),
        first,
    );
    tx.save().unwrap();
    drop(tx);
    let status = g.status(&u).await.unwrap();
    let primary = status.telemetry.primary.unwrap();
    assert_eq!(primary.observed_at, Some(first));
    let legacy = status.telemetry.secondary.unwrap();
    assert_eq!(legacy.used_percent, Some(10.0));
    assert_eq!(legacy.observed_at, None);

    let mut tx = g.store.lock(&u).await.unwrap();
    tx.record.observe_limits(
        [
            ("x-codex-secondary-used-percent".into(), "25".into()),
            ("x-codex-secondary-window-minutes".into(), "10080".into()),
        ]
        .into(),
        second,
    );
    tx.save().unwrap();
    drop(tx);
    let status = g.status(&u).await.unwrap();
    assert_eq!(status.telemetry.primary, Some(primary));
    let secondary = status.telemetry.secondary.unwrap();
    assert_eq!(secondary.observed_at, Some(second));
    assert_eq!(secondary.window_minutes, Some(10080));

    let mut tx = g.store.lock(&u).await.unwrap();
    tx.record.observe_limits(
        [("x-codex-primary-used-percent".into(), "70".into())].into(),
        second,
    );
    tx.save().unwrap();
    drop(tx);
    let sample = g.status(&u).await.unwrap().telemetry.primary.unwrap();
    assert_eq!(sample.used_percent, Some(70.0));
    assert_eq!(sample.observed_at, Some(second));
    assert_eq!(sample.window_minutes, None);
}

#[tokio::test]
async fn expired_device_challenges_are_not_returned_by_staged_status() {
    let (_dir, _up, g, u) = fixture().await;
    for linked in [false, true] {
        let mut tx = g.store.lock(&u).await.unwrap();
        tx.record.bundle = linked.then(|| bundle(now() + 3600));
        tx.record.link_attempt = Some((uuid::Uuid::new_v4(), now() - 1));
        tx.record.challenge = Some(contracts::gateway::DeviceLink {
            user_code: "EXPIRED-FAKE".into(),
            verification_url: "https://example.invalid/device".into(),
            expires_at: contracts::time::Timestamp::from_second(now() - 1).unwrap(),
        });
        tx.save().unwrap();
        drop(tx);
        let status = g.status_view(&u, true).await.unwrap();
        assert_ne!(status.state, CredentialState::Linking);
        assert!(status.challenge.is_none());
    }
    g.shutdown().await;
}

#[test]
fn startup_errors_name_invalid_scope_settings_without_secret_contents() {
    let dir = tempfile::tempdir().unwrap();
    let key = SecretBox::new(Box::new([0_u8; 32]));
    for (credentials, keys, setting) in [
        (
            "CANARY-short".to_owned(),
            "k".repeat(32),
            "SR_GATEWAY_CREDENTIALS_TOKEN_FILE",
        ),
        (
            "c".repeat(32),
            "CANARY-short".to_owned(),
            "SR_GATEWAY_KEYS_TOKEN_FILE",
        ),
        (
            "CANARY-identical-scope-token-00000".to_owned(),
            "CANARY-identical-scope-token-00000".to_owned(),
            "SR_GATEWAY_CREDENTIALS_TOKEN_FILE",
        ),
    ] {
        let error = Gateway::open(
            dir.path(),
            &key,
            Secret::new(credentials.clone()),
            Secret::new(keys.clone()),
            Duration::from_secs(5400),
        )
        .err()
        .expect("invalid scopes must fail before any upstream access");
        for message in [error.to_string(), format!("{error:?}")] {
            assert!(message.contains(setting), "{message}");
            assert!(!message.contains(&credentials));
            assert!(!message.contains(&keys));
            assert!(!message.contains("CANARY"));
        }
    }
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
}

async fn replace_account(g: &Gateway, user: &UserId, account: &str) {
    let mut tx = g.store.lock(user).await.unwrap();
    tx.record.generation += 1;
    tx.record.replace_link().unwrap();
    tx.record.bundle = Some(auth::Bundle {
        account: account.into(),
        ..bundle(now() + 86400)
    });
    tx.save().unwrap();
}

#[derive(Clone, Copy)]
enum Change {
    Refresh,
    Replace,
    Return,
    Unlink,
}

#[tokio::test]
async fn late_quota_responses_cannot_pause_a_relinked_account_and_still_meter_usage() {
    for change in [Change::Replace, Change::Return] {
        late_quota(change).await;
    }
}

#[tokio::test]
async fn late_quota_ignored_after_unlink() {
    late_quota(Change::Unlink).await;
}

#[tokio::test]
async fn late_quota_and_health_survive_a_token_refresh() {
    late_quota(Change::Refresh).await;
}

async fn late_quota(change: Change) {
    for (status, code) in [
        (429, "usage_limit_reached"),
        (200, "usage_limit_reached"),
        (200, "quota_exceeded"),
    ] {
        let (_dir, upstream, g, user) = fixture().await;
        seed(&g, &user, bundle(now() + 86400)).await;
        let key = g
            .mint(&ContainerId::Judge {
                payer: user.clone(),
            })
            .await
            .unwrap();
        let reset = now() + 900;
        let quota = json!({"code":code,"resets_at":reset});
        let response = if status == 429 {
            ResponseTemplate::new(status).set_body_json(json!({"error":quota}))
        } else {
            let failed = json!({"type":"response.failed","response":{"error":quota}});
            ResponseTemplate::new(status)
                .set_body_bytes(format!("{}data: {failed}\n\n", completed("old-call")))
        };
        let observed = Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(
                response
                    .insert_header("x-codex-primary-used-percent", "100")
                    .set_delay(Duration::from_millis(500)),
            )
            .expect(1)
            .mount_as_scoped(&upstream)
            .await;
        let router = g.model_router();
        let request = tokio::spawn(async move {
            let response = call(
                router,
                "POST",
                "/v1/responses",
                key.key.expose(),
                json!({"store":false,"stream":true}),
            )
            .await;
            let status = response.status();
            collect(response).await;
            status
        });
        tokio::time::timeout(Duration::from_secs(3), observed.wait_until_satisfied())
            .await
            .unwrap();
        let generation = match change {
            Change::Refresh => {
                Mock::given(method("POST"))
                    .and(path("/oauth/token"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(token_json("rotated")))
                    .expect(1)
                    .mount(&upstream)
                    .await;
                seed(&g, &user, bundle(now() + 5)).await;
                assert_eq!(g.access(&user, None).await.unwrap().generation, 1);
                0
            }
            Change::Replace | Change::Return => {
                replace_account(&g, &user, "replacement").await;
                if matches!(change, Change::Return) {
                    replace_account(&g, &user, "fake-account").await;
                    2
                } else {
                    1
                }
            }
            Change::Unlink => {
                Mock::given(path("/oauth/revoke"))
                    .respond_with(ResponseTemplate::new(200))
                    .expect(1)
                    .mount(&upstream)
                    .await;
                g.unlink(&user, None).await.unwrap();
                1
            }
        };
        assert_eq!(request.await.unwrap().as_u16(), status);
        // Unlink can end delivery before the stream finishes metering.
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut tasks = g.tasks.lock().await;
            while let Some(task) = tasks.join_next().await {
                task.unwrap();
            }
        })
        .await
        .expect("drain the response");
        let current = g.status(&user).await.unwrap();
        assert_eq!(current.telemetry.link_generation.unwrap_or(0), generation);
        assert_eq!(
            current.paused_until.map(Timestamp::as_second),
            (generation == 0).then_some(reset)
        );
        assert_eq!(current.last_call.is_some(), generation == 0);
        assert_eq!(current.telemetry.primary.is_some(), generation == 0);
        assert_eq!(
            g.usage(&user, None).await.unwrap().usage.input_tokens,
            if status == 200 { 10 } else { 0 }
        );
        g.shutdown().await;
    }
}

#[tokio::test]
async fn same_link_quota_never_shortens_an_existing_pause() {
    let (_dir, upstream, g, user) = fixture().await;
    seed(&g, &user, bundle(now() + 86400)).await;
    let key = g
        .mint(&ContainerId::Judge {
            payer: user.clone(),
        })
        .await
        .unwrap();
    let reset = now() + 900;
    let mut tx = g.store.lock(&user).await.unwrap();
    tx.record.resets_at = Some(reset);
    tx.save().unwrap();
    drop(tx);
    Mock::given(path("/responses"))
        .respond_with(
            ResponseTemplate::new(429).set_body_json(
                json!({"error":{"type":"usage_limit_reached","resets_at":reset-300}}),
            ),
        )
        .mount(&upstream)
        .await;
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        key.key.expose(),
        json!({"store":false,"stream":true}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        g.status(&user)
            .await
            .unwrap()
            .paused_until
            .map(Timestamp::as_second),
        Some(reset)
    );
    g.shutdown().await;
}

#[tokio::test]
async fn sub2api_validates_before_replacing_and_isolates_the_payer() {
    use wiremock::matchers::header;
    let (dir, plan, _, u) = fixture().await;
    let up = MockServer::start().await;
    let gateway = || {
        let mut gateway = Gateway::for_test(dir.path(), &plan.uri()).unwrap();
        gateway.upstream.sub2api = up.uri();
        gateway
            .upstream
            .manual_endpoints
            .push(gateway.upstream.sub2api.clone());
        Arc::new(gateway)
    };
    let g = gateway();
    seed(&g, &u, bundle(now() + 3600)).await;
    let container = ContainerId::Judge { payer: u.clone() };
    let old = g.mint(&container).await.unwrap();
    let route = "/admin/credentials/payer-1/sub2api";
    for (name, template, expected) in [
        (
            "sk-rejected",
            ResponseTemplate::new(401),
            StatusCode::BAD_REQUEST,
        ),
        (
            "sk-malformed",
            ResponseTemplate::new(200).set_body_json(json!({"data":[null]})),
            StatusCode::BAD_GATEWAY,
        ),
        (
            "sk-oversize",
            ResponseTemplate::new(200).set_body_bytes(vec![0; 4 * 1024 * 1024 + 1]),
            StatusCode::BAD_GATEWAY,
        ),
    ] {
        Mock::given(path("/models"))
            .and(header("authorization", format!("Bearer {name}")))
            .respond_with(template)
            .expect(1)
            .mount(&up)
            .await;
        assert_eq!(
            call(
                g.admin_router(),
                "PUT",
                route,
                &"c".repeat(32),
                json!({"api_key":name,"link_generation":0})
            )
            .await
            .status(),
            expected
        );
        assert!(g.authenticate(old.key.expose()).await.is_ok());
    }
    let key = json!({"api_key":"sk-test-only","link_generation":0});
    assert_eq!(
        call(g.admin_router(), "PUT", route, &"k".repeat(32), key.clone())
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    Mock::given(path("/models"))
        .and(method("GET"))
        .and(header("authorization", "Bearer sk-test-only"))
        .and(header(
            "x-openai-actor-authorization",
            "local-image-extension",
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"data":[{"id":"gpt-6.1-sol"}]})),
        )
        .expect(3)
        .mount(&up)
        .await;
    assert!(
        !call(
            g.admin_router(),
            "PUT",
            route,
            &"c".repeat(32),
            json!({"api_key":"sk-invalid","link_generation":0})
        )
        .await
        .status()
        .is_success()
    );
    assert!(g.authenticate(old.key.expose()).await.is_ok());
    assert_eq!(
        call(g.admin_router(), "PUT", route, &"c".repeat(32), key)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert!(g.authenticate(old.key.expose()).await.is_err());
    let status = serde_json::to_value(g.status(&u).await.unwrap()).unwrap();
    assert_eq!(status["mode"], "sub2api");
    assert_eq!(status["state"], "linked");
    assert!(!status.to_string().contains("sk-test-only"));
    let sealed = std::fs::read(g.store.record_path(&u)).unwrap();
    assert!(!String::from_utf8_lossy(&sealed).contains("sk-test-only"));
    drop(g);
    let g = gateway();
    assert!(
        g.mint(&ContainerId::Judge {
            payer: UserId("other".into())
        })
        .await
        .is_err()
    );
    let minted = g.mint(&container).await.unwrap();
    let token = minted.key.expose();
    let response = call(g.model_router(), "GET", "/v1/models", token, json!({})).await;
    assert_eq!(response.status(), StatusCode::OK);
    let generation = g.status(&u).await.unwrap().telemetry.link_generation;
    assert_eq!(
        call(
            g.admin_router(),
            "PUT",
            route,
            &"c".repeat(32),
            json!({"api_key":"sk-stale","link_generation":0})
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(
            g.admin_router(),
            "PUT",
            route,
            &"c".repeat(32),
            json!({"api_key":"sk-test-only","link_generation":1})
        )
        .await
        .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        g.status(&u).await.unwrap().telemetry.link_generation,
        generation
    );
    let body = completed("sub2api-1");
    Mock::given(path("/responses"))
        .and(method("POST"))
        .and(header("authorization", "Bearer sk-test-only"))
        .and(header(
            "x-openai-actor-authorization",
            "local-image-extension",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(body.clone()))
        .expect(1)
        .mount(&up)
        .await;
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        token,
        json!({"model":"gpt-6.1-sol","store":false,"stream":true}),
    )
    .await;
    assert_eq!(collect(response).await.as_ref(), body.as_bytes());
    assert_eq!(
        g.usage(&u, Some(&minted.id))
            .await
            .unwrap()
            .usage
            .input_tokens,
        10
    );
    assert!(matches!(
        g.unlink(&u, Some(0)).await,
        Err(Error::LinkChanged)
    ));
    assert!(g.authenticate(token).await.is_ok());
    Mock::given(path("/models"))
        .and(header("authorization", "Bearer sk-replacement"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"models":[{"slug":"gpt-6.1-sol"}]})),
        )
        .expect(1)
        .mount(&up)
        .await;
    assert_eq!(
        call(
            g.admin_router(),
            "PUT",
            route,
            &"c".repeat(32),
            json!({"api_key":"sk-replacement","link_generation":generation})
        )
        .await
        .status(),
        StatusCode::NO_CONTENT
    );
    assert!(g.authenticate(token).await.is_err());
    let replacement = g.mint(&container).await.unwrap();
    assert!(g.authenticate(replacement.key.expose()).await.is_ok());
    assert!(plan.received_requests().await.unwrap().is_empty());
    mock_device_login(&plan).await;
    g.begin_link(&u).await.unwrap();
    assert!(g.authenticate(replacement.key.expose()).await.is_ok());
    tokio::time::timeout(Duration::from_secs(5), async {
        while g.status(&u).await.unwrap().mode == contracts::gateway::CredentialMode::Sub2api {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("switch to plan");
    assert!(g.authenticate(replacement.key.expose()).await.is_err());
    Mock::given(path("/responses"))
        .and(header("authorization", "Bearer fake-access-1"))
        .and(header("chatgpt-account-id", "fake-account"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(completed("plan-after-personal")))
        .expect(1)
        .mount(&plan)
        .await;
    let plan_key = g.mint(&container).await.unwrap();
    let result = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        plan_key.key.expose(),
        json!({"store":false,"stream":true}),
    )
    .await;
    assert_eq!(result.status(), StatusCode::OK);
    let _ = collect(result).await;
    assert!(matches!(
        g.unlink(&u, generation).await,
        Err(Error::LinkChanged)
    ));
    assert!(g.authenticate(plan_key.key.expose()).await.is_ok());
    assert!(g.authenticate(token).await.is_err());
    for req in up.received_requests().await.unwrap() {
        assert!(!req.headers.contains_key("chatgpt-account-id"));
        assert!(!req.url.path().contains("oauth"));
    }
}

#[tokio::test]
async fn sub2api_removal_is_local_and_requires_the_observed_generation() {
    let (_dir, up, g, u) = fixture().await;
    let mut tx = g.store.lock(&u).await.unwrap();
    tx.record.sub2api = Some("sk-fake-only".into());
    tx.commit_link(Some(200), None).unwrap();
    drop(tx);
    let key = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .unwrap();
    assert!(matches!(g.unlink(&u, None).await, Err(Error::LinkChanged)));
    assert!(g.authenticate(key.key.expose()).await.is_ok());
    g.unlink(&u, Some(1)).await.unwrap();
    assert!(g.authenticate(key.key.expose()).await.is_err());
    assert_eq!(
        g.status(&u).await.unwrap().state,
        CredentialState::RelinkNeeded
    );
    assert!(up.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn manual_endpoint_is_payer_scoped_and_rechecked_after_restart() {
    let (dir, up, g, u) = fixture().await;
    let url = "https://provider.example/v1";
    let route = "/admin/credentials/payer-1/sub2api";
    let command = json!({"base_url":url,"headers":[],"api_key":"fake-only","link_generation":0});
    assert_eq!(
        call(g.admin_router(), "PUT", route, &"c".repeat(32), command)
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert!(up.received_requests().await.unwrap().is_empty());
    let mut tx = g.store.lock(&u).await.unwrap();
    tx.record.sub2api = Some("fake-only".into());
    tx.record.manual_endpoint = Some(super::sub2api::Endpoint {
        base_url: url.into(),
        headers: vec![contracts::gateway::ProviderHeader {
            name: "X-Test".into(),
            value: contracts::job::access::Secret::new("private-header"),
        }],
    });
    tx.commit_link(Some(200), None).unwrap();
    drop(tx);
    let mut allowed = Gateway::for_test(dir.path(), &up.uri()).unwrap();
    allowed.upstream.manual_endpoints.push(url.into());
    let status = allowed.status(&u).await.unwrap();
    assert_eq!(status.label.as_deref(), Some(url));
    assert_eq!(status.telemetry.provider_header_count, Some(1));
    assert!(
        !serde_json::to_string(&status)
            .unwrap()
            .contains("private-header")
    );
    let endpoint = allowed.access(&u, None).await.unwrap().endpoint.unwrap();
    assert_eq!(endpoint.base_url, url);
    let request = endpoint
        .apply(allowed.upstream.client.get(url))
        .build()
        .unwrap();
    assert_eq!(request.headers()["x-test"], "private-header");
    assert!(
        !request
            .headers()
            .contains_key("x-openai-actor-authorization")
    );
    assert!(matches!(g.access(&u, None).await, Err(Error::Unlinked)));
    assert_eq!(
        g.status(&u).await.unwrap().state,
        CredentialState::RelinkNeeded
    );
    assert!(matches!(
        g.mint(&ContainerId::Judge { payer: u }).await,
        Err(Error::Unlinked)
    ));
}

#[test]
fn manual_provider_roots_are_checked_at_startup() {
    assert!(super::Upstream::parse_endpoints("").unwrap().is_empty());
    assert_eq!(
        super::Upstream::parse_endpoints("https://a.example, https://b.example/v1")
            .unwrap()
            .len(),
        2
    );
    for value in [
        "https://",
        "https://a.example/v1/",
        "http://a.example",
        "https://a.example,,https://b.example",
    ] {
        assert!(super::Upstream::parse_endpoints(value).is_err());
    }
}

#[tokio::test]
async fn manual_headers_reach_catalog_and_inference_after_restart() {
    use wiremock::matchers::header;
    let (dir, plan, _, u) = fixture().await;
    let up = MockServer::start().await;
    let gateway = || {
        let mut g = Gateway::for_test(dir.path(), &plan.uri()).unwrap();
        g.upstream.manual_endpoints.push(up.uri());
        Arc::new(g)
    };
    let body = completed("personal-1");
    for (route, response) in [
        (
            "/models",
            ResponseTemplate::new(200).set_body_json(json!({"data":[{"id":"gpt-6.1-sol"}]})),
        ),
        (
            "/responses",
            ResponseTemplate::new(200).set_body_bytes(body.clone()),
        ),
    ] {
        Mock::given(path(route))
            .and(header("authorization", "Bearer fake-only"))
            .and(header("x-one", "first"))
            .and(header("x-two", "second"))
            .respond_with(response)
            .expect(1)
            .mount(&up)
            .await;
    }
    // Wiremock listens over HTTP. Exercise the validated command handler after the HTTPS check.
    let command = serde_json::from_value(
        json!({"base_url":up.uri(),"api_key":"fake-only","link_generation":0,
        "headers":[{"name":"X-One","value":"first"},{"name":"X-Two","value":"second"}]}),
    )
    .unwrap();
    assert_eq!(
        super::sub2api::connect_validated(gateway(), u.clone(), command)
            .await
            .unwrap(),
        StatusCode::NO_CONTENT
    );
    let g = gateway();
    let minted = g.mint(&ContainerId::Judge { payer: u }).await.unwrap();
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        minted.key.expose(),
        json!({"model":"gpt-6.1-sol","store":false,"stream":true}),
    )
    .await;
    assert_eq!(collect(response).await.as_ref(), body.as_bytes());
    assert!(plan.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn proxy_records_allowlisted_upstream_diagnostics_on_http_and_sse_errors() {
    use contracts::job::result::{
        LlmCallDiagnostic, LlmCallStatus, LlmErrorCode, UpstreamErrorCode,
    };

    let (_dir, up, g, u) = fixture().await;
    seed(&g, &u, bundle(now() + 3600)).await;
    let key = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .unwrap();

    // 1. HTTP 400 model_unavailable when a catalog model is unavailable for the account.
    Mock::given(path("/responses"))
        .and(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {
                "code": "model_unavailable",
                "message": "The model gpt-6.2-sol is unavailable at https://internal.invalid/v1 with sk-canary"
            }
        })))
        .expect(1)
        .mount(&up)
        .await;
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        key.key.expose(),
        json!({"model":"gpt-6.2-sol","store":false,"stream":true}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let _ = collect(response).await;
    let last = g.status(&u).await.unwrap().last_call.unwrap();
    let expected = LlmCallDiagnostic {
        code: LlmErrorCode::ModelUnavailable,
        http_status: Some(400),
        upstream_code: Some(UpstreamErrorCode::ModelUnavailable),
    };
    assert_eq!(last.status, LlmCallStatus::from_diagnostic(expected));
    let serialized = serde_json::to_string(&last).unwrap();
    assert!(!serialized.contains("internal.invalid"));
    assert!(!serialized.contains("sk-canary"));
    up.reset().await;

    // 2. HTTP 400 with unknown/untrusted code drops the raw code and keeps only HTTP status.
    Mock::given(path("/responses"))
        .and(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"code": "sk-secret-raw-code", "message": "raw"}
        })))
        .expect(1)
        .mount(&up)
        .await;
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        key.key.expose(),
        json!({"model":"gpt-6.2-sol","store":false,"stream":true}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let _ = collect(response).await;
    let last = g.status(&u).await.unwrap().last_call.unwrap();
    assert_eq!(
        last.status,
        LlmCallStatus::from_diagnostic(LlmCallDiagnostic {
            code: LlmErrorCode::InvalidRequest,
            http_status: Some(400),
            upstream_code: None,
        })
    );
    assert!(!serde_json::to_string(&last).unwrap().contains("sk-secret"));
    up.reset().await;

    // 3. SSE response.failed with quota code records typed diagnostic and reset deadline.
    let reset = now() + 1800;
    let sse_failed = format!(
        "data: {}\r\n\r\n",
        json!({"type":"response.failed","response":{"error":{"code":"usage_limit_reached","resets_at":reset,"message":"raw quota text"}}})
    );
    Mock::given(path("/responses"))
        .and(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(sse_failed))
        .expect(1)
        .mount(&up)
        .await;
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        key.key.expose(),
        json!({"model":"gpt-6.1-sol","store":false,"stream":true}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let _ = collect(response).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut tasks = g.tasks.lock().await;
        while let Some(task) = tasks.join_next().await {
            task.unwrap();
        }
    })
    .await
    .unwrap();
    let status = g.status(&u).await.unwrap();
    assert_eq!(status.paused_until.map(Timestamp::as_second), Some(reset));
    assert_eq!(
        status.last_call.unwrap().status,
        LlmCallStatus::from_diagnostic(LlmCallDiagnostic {
            code: LlmErrorCode::QuotaExceeded,
            http_status: None,
            upstream_code: Some(UpstreamErrorCode::UsageLimitReached),
        })
    );
    up.reset().await;

    // 4. SSE top-level error event with model_unavailable records typed diagnostic.
    let sse_error = format!(
        "data: {}\r\n\r\n",
        json!({"type":"error","error":{"code":"model_unavailable","message":"raw sse text"}})
    );
    Mock::given(path("/responses"))
        .and(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(sse_error))
        .expect(1)
        .mount(&up)
        .await;
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        key.key.expose(),
        json!({"model":"gpt-6.2-sol","store":false,"stream":true}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let _ = collect(response).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut tasks = g.tasks.lock().await;
        while let Some(task) = tasks.join_next().await {
            task.unwrap();
        }
    })
    .await
    .unwrap();
    let last = g.status(&u).await.unwrap().last_call.unwrap();
    assert_eq!(
        last.status,
        LlmCallStatus::from_diagnostic(LlmCallDiagnostic {
            code: LlmErrorCode::ModelUnavailable,
            http_status: None,
            upstream_code: Some(UpstreamErrorCode::ModelUnavailable),
        })
    );
    assert!(
        !serde_json::to_string(&last)
            .unwrap()
            .contains("raw sse text")
    );
    g.shutdown().await;
}

#[tokio::test]
async fn test_llm_runs_bounded_synthetic_generation_across_modes_and_enforces_guards() {
    use contracts::gateway::{CredentialMode, LlmTestResult};
    use contracts::job::result::{
        LlmCallDiagnostic, LlmCallStatus, LlmErrorCode, UpstreamErrorCode,
    };
    use wiremock::matchers::header;

    let (dir, plan, _, u) = fixture().await;
    let manual = MockServer::start().await;
    let mut g = Gateway::for_test(dir.path(), &plan.uri()).unwrap();
    g.upstream.manual_endpoints.push(manual.uri());
    g.test_timeout = Duration::from_millis(250);
    let g = Arc::new(g);
    let route = "/admin/credentials/payer-1/test";

    // Unlinked payer is rejected with 403 and makes no upstream call.
    assert_eq!(
        call(
            g.admin_router(),
            "POST",
            route,
            &"c".repeat(32),
            json!({"model":"gpt-6.1-sol"})
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    // Keys scope cannot invoke the test route.
    assert_eq!(
        call(
            g.admin_router(),
            "POST",
            route,
            &"k".repeat(32),
            json!({"model":"gpt-6.1-sol"})
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert!(plan.received_requests().await.unwrap().is_empty());

    // 1. ChatGPT plan mode: synthetic generation succeeds, meters usage, captures plan headers.
    seed(&g, &u, bundle(now() + 3600)).await;
    Mock::given(path("/responses"))
        .and(method("POST"))
        .and(header("authorization", "Bearer fake-access"))
        .and(header("chatgpt-account-id", "fake-account"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-codex-primary-used-percent", "12")
                .set_body_bytes(completed("test-plan-1")),
        )
        .expect(1)
        .mount(&plan)
        .await;
    let response = call(
        g.admin_router(),
        "POST",
        route,
        &"c".repeat(32),
        json!({"model":"gpt-6.2-sol"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let result: LlmTestResult = serde_json::from_slice(&collect(response).await).unwrap();
    assert_eq!(result.mode, CredentialMode::ChatgptPlan);
    assert_eq!(result.model, "gpt-6.2-sol");
    assert_eq!(result.status, LlmCallStatus::Working);
    let reqs = plan.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    let sent: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert_eq!(sent["model"], "gpt-6.2-sol");
    assert_eq!(sent["store"], false);
    assert_eq!(sent["stream"], true);
    assert_eq!(sent["tools"], json!([]));
    assert_eq!(sent["tool_choice"], "none");
    assert!(validate_body(&sent).is_ok());
    assert_eq!(g.usage(&u, None).await.unwrap().usage.input_tokens, 10);
    assert_eq!(
        g.status(&u)
            .await
            .unwrap()
            .telemetry
            .primary
            .unwrap()
            .used_percent,
        Some(12.0)
    );
    plan.reset().await;

    // 2. HTTP 200 HTML / non-completion body is rejected as failure, not success.
    Mock::given(path("/responses"))
        .and(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<html>proxy error</html>"))
        .expect(1)
        .mount(&plan)
        .await;
    let response = call(
        g.admin_router(),
        "POST",
        route,
        &"c".repeat(32),
        json!({"model":"gpt-6.1-sol"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let result: LlmTestResult = serde_json::from_slice(&collect(response).await).unwrap();
    assert_eq!(
        result.status,
        LlmCallStatus::from_diagnostic(LlmCallDiagnostic::of(LlmErrorCode::UpstreamUnavailable))
    );
    plan.reset().await;

    // 3. Concurrent duplicate test is rejected with 409 and upstream times out cleanly within test_timeout.
    Mock::given(path("/responses"))
        .and(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(600))
                .set_body_bytes(completed("slow")),
        )
        .expect(1)
        .mount(&plan)
        .await;
    let g1 = g.clone();
    let first = tokio::spawn(async move {
        call(
            g1.admin_router(),
            "POST",
            route,
            &"c".repeat(32),
            json!({"model":"gpt-6.1-sol"}),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    let duplicate = call(
        g.admin_router(),
        "POST",
        route,
        &"c".repeat(32),
        json!({"model":"gpt-6.1-sol"}),
    )
    .await;
    assert_eq!(duplicate.status(), StatusCode::CONFLICT);
    let first_resp = first.await.unwrap();
    assert_eq!(first_resp.status(), StatusCode::OK);
    let timeout_res: LlmTestResult = serde_json::from_slice(&collect(first_resp).await).unwrap();
    assert_eq!(
        timeout_res.status,
        LlmCallStatus::from_diagnostic(LlmCallDiagnostic::of(LlmErrorCode::Timeout))
    );
    assert_eq!(plan.received_requests().await.unwrap().len(), 1);
    plan.reset().await;

    // 4. Manual/Sub2API mode: uses saved endpoint & headers, handles 400 model_unavailable and 401 without duplicate retry.
    Mock::given(path("/models"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"data":[{"id":"gpt-6.2-sol"}]})),
        )
        .expect(1)
        .mount(&manual)
        .await;
    let connect_cmd = serde_json::from_value(json!({
        "base_url": manual.uri(),
        "api_key": "sk-manual-test",
        "link_generation": 0,
        "headers": [{"name":"X-Custom","value":"secret-hdr"}]
    }))
    .unwrap();
    super::sub2api::connect_validated(g.clone(), u.clone(), connect_cmd)
        .await
        .unwrap();

    Mock::given(path("/responses"))
        .and(method("POST"))
        .and(header("authorization", "Bearer sk-manual-test"))
        .and(header("x-custom", "secret-hdr"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"code": "model_unavailable", "message": "raw manual message sk-manual-test"}
        })))
        .expect(1)
        .mount(&manual)
        .await;
    let response = call(
        g.admin_router(),
        "POST",
        route,
        &"c".repeat(32),
        json!({"model":"gpt-6.2-sol"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let result: LlmTestResult = serde_json::from_slice(&collect(response).await).unwrap();
    assert_eq!(result.mode, CredentialMode::Sub2api);
    assert_eq!(
        result.status,
        LlmCallStatus::from_diagnostic(LlmCallDiagnostic {
            code: LlmErrorCode::ModelUnavailable,
            http_status: Some(400),
            upstream_code: Some(UpstreamErrorCode::ModelUnavailable),
        })
    );
    assert!(
        !serde_json::to_string(&result)
            .unwrap()
            .contains("sk-manual-test")
    );
    assert!(
        !serde_json::to_string(&result)
            .unwrap()
            .contains("secret-hdr")
    );
    manual.reset().await;

    // 5. Manual 401 marks terminal once without retrying the static key.
    Mock::given(path("/responses"))
        .and(method("POST"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": {"code": "invalid_api_key", "message": "bad key"}
        })))
        .expect(1)
        .mount(&manual)
        .await;
    let response = call(
        g.admin_router(),
        "POST",
        route,
        &"c".repeat(32),
        json!({"model":"gpt-6.1-sol"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let result: LlmTestResult = serde_json::from_slice(&collect(response).await).unwrap();
    assert_eq!(
        result.status,
        LlmCallStatus::from_diagnostic(LlmCallDiagnostic {
            code: LlmErrorCode::AuthFailed,
            http_status: Some(401),
            upstream_code: Some(UpstreamErrorCode::InvalidCredentials),
        })
    );
    assert_eq!(
        g.status(&u).await.unwrap().state,
        CredentialState::RelinkNeeded
    );
    assert_eq!(manual.received_requests().await.unwrap().len(), 1);
    g.shutdown().await;
}

#[tokio::test]
async fn test_llm_bounds_total_deadline_across_refresh_and_stalled_sse_body() {
    use contracts::gateway::LlmTestResult;
    use contracts::job::result::{LlmCallDiagnostic, LlmCallStatus, LlmErrorCode};

    let (dir, up, _, u) = fixture().await;
    let route = "/admin/credentials/payer-1/test";

    // 1. Slow proactive refresh exceeding test_timeout returns Timeout without calling /responses,
    //    while the independent refresh task still finishes and commits the rotated token.
    let mut g = Gateway::for_test(dir.path(), &up.uri()).unwrap();
    g.test_timeout = Duration::from_millis(150);
    let g = Arc::new(g);
    seed(&g, &u, bundle(now() + 5)).await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(350))
                .set_body_json(token_json("fake-refresh-rotated")),
        )
        .expect(1)
        .mount(&up)
        .await;
    let started = std::time::Instant::now();
    let response = call(
        g.admin_router(),
        "POST",
        route,
        &"c".repeat(32),
        json!({"model":"gpt-6.1-sol"}),
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_millis(300),
        "test_llm waited for full refresh: {:?}",
        started.elapsed()
    );
    assert_eq!(response.status(), StatusCode::OK);
    let result: LlmTestResult = serde_json::from_slice(&collect(response).await).unwrap();
    assert_eq!(
        result.status,
        LlmCallStatus::from_diagnostic(LlmCallDiagnostic::of(LlmErrorCode::Timeout))
    );
    // Wait for the independent refresh task to finish and verify no /responses request was sent.
    let tx = g.store.lock(&u).await.unwrap();
    assert_eq!(tx.record.generation, 1);
    assert_eq!(
        tx.record.bundle.as_ref().unwrap().refresh.expose(),
        "fake-refresh-rotated"
    );
    drop(tx);
    assert!(
        up.received_requests()
            .await
            .unwrap()
            .iter()
            .all(|req| req.url.path() != "/responses")
    );
    up.reset().await;

    // 2. Refresh consumes part of the shared budget; generation only receives the remainder.
    let mut g2 = Gateway::for_test(dir.path(), &up.uri()).unwrap();
    g2.test_timeout = Duration::from_millis(240);
    let g2 = Arc::new(g2);
    seed(&g2, &u, bundle(now() + 5)).await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(120))
                .set_body_json(token_json("fake-refresh-shared")),
        )
        .expect(1)
        .mount(&up)
        .await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(200))
                .set_body_bytes(completed("too-late")),
        )
        .expect(1)
        .mount(&up)
        .await;
    let response = call(
        g2.admin_router(),
        "POST",
        route,
        &"c".repeat(32),
        json!({"model":"gpt-6.1-sol"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let result: LlmTestResult = serde_json::from_slice(&collect(response).await).unwrap();
    assert_eq!(
        result.status,
        LlmCallStatus::from_diagnostic(LlmCallDiagnostic::of(LlmErrorCode::Timeout))
    );
    up.reset().await;

    // 3a. Fresh token on 401 reuses the token without OAuth refresh and bounds the confirmation retry.
    seed(&g2, &u, bundle(now() + 3600)).await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(401))
        .up_to_n_times(1)
        .with_priority(1)
        .expect(1)
        .mount(&up)
        .await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(401).set_delay(Duration::from_millis(450)))
        .expect(1)
        .mount(&up)
        .await;
    let response = call(
        g2.admin_router(),
        "POST",
        route,
        &"c".repeat(32),
        json!({"model":"gpt-6.1-sol"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let result: LlmTestResult = serde_json::from_slice(&collect(response).await).unwrap();
    assert_eq!(
        result.status,
        LlmCallStatus::from_diagnostic(LlmCallDiagnostic::of(LlmErrorCode::Timeout))
    );
    assert_eq!(g2.status(&u).await.unwrap().state, CredentialState::Linked);
    let received = up.received_requests().await.unwrap();
    assert_eq!(
        received
            .iter()
            .filter(|req| req.url.path() == "/oauth/token")
            .count(),
        0
    );
    assert_eq!(
        received
            .iter()
            .filter(|req| req.url.path() == "/responses")
            .count(),
        2
    );
    up.reset().await;

    // 3b. When the token enters its refresh window before 401 recovery, the slow refresh is bounded
    //     by the remaining deadline without sending a second /responses call.
    {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir_refresh = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir_refresh.path(), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut g_refresh =
            Gateway::for_test(dir_refresh.path(), &format!("http://{address}")).unwrap();
        g_refresh.test_timeout = Duration::from_millis(240);
        let g_refresh = Arc::new(g_refresh);
        seed(&g_refresh, &u, bundle(now() + 3600)).await;

        let responses_calls = Arc::new(AtomicUsize::new(0));
        let token_calls = Arc::new(AtomicUsize::new(0));
        let refresh_reason = Arc::new(std::sync::Mutex::new(None::<String>));

        let g_route = g_refresh.clone();
        let u_route = u.clone();
        let responses_route = responses_calls.clone();
        let token_route = token_calls.clone();
        let reason_route = refresh_reason.clone();
        let app = axum::Router::new()
            .route(
                "/responses",
                axum::routing::post(move || {
                    let g_route = g_route.clone();
                    let u_route = u_route.clone();
                    let responses_route = responses_route.clone();
                    async move {
                        responses_route.fetch_add(1, Ordering::SeqCst);
                        seed(&g_route, &u_route, bundle(now() + 5)).await;
                        StatusCode::UNAUTHORIZED
                    }
                }),
            )
            .route(
                "/oauth/token",
                axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let token_route = token_route.clone();
                    let reason_route = reason_route.clone();
                    async move {
                        token_route.fetch_add(1, Ordering::SeqCst);
                        *reason_route.lock().unwrap() = body
                            .get("refresh_reason")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned);
                        tokio::time::sleep(Duration::from_millis(450)).await;
                        axum::Json(token_json("fake-refresh-401"))
                    }
                }),
            );
        let server_refresh = tokio::spawn(async move { axum::serve(listener, app).await });
        let response = call(
            g_refresh.admin_router(),
            "POST",
            route,
            &"c".repeat(32),
            json!({"model":"gpt-6.1-sol"}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let result: LlmTestResult = serde_json::from_slice(&collect(response).await).unwrap();
        assert_eq!(
            result.status,
            LlmCallStatus::from_diagnostic(LlmCallDiagnostic::of(LlmErrorCode::Timeout))
        );
        let tx = g_refresh.store.lock(&u).await.unwrap();
        assert_eq!(tx.record.generation, 1);
        assert_eq!(
            tx.record.bundle.as_ref().unwrap().refresh.expose(),
            "fake-refresh-401"
        );
        drop(tx);
        assert_eq!(responses_calls.load(Ordering::SeqCst), 1);
        assert_eq!(token_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            refresh_reason.lock().unwrap().as_deref(),
            Some("unauthorized_recovery")
        );
        server_refresh.abort();
        g_refresh.shutdown().await;
    }
    g.shutdown().await;
    g2.shutdown().await;

    // 4. Stalled SSE body (headers + first chunk sent immediately, body hangs) maps to Timeout.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let stalled = axum::Router::new().route(
        "/responses",
        axum::routing::post(|| async {
            let stream = futures::stream::unfold(0u8, |step| async move {
                match step {
                    0 => Some((
                        Ok::<_, std::io::Error>(axum::body::Bytes::from_static(
                            b"data: {\"type\":\"response.in_progress\"}\n\n",
                        )),
                        1,
                    )),
                    1 => {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        None
                    }
                    _ => None,
                }
            });
            Body::from_stream(stream)
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, stalled).await });
    let mut g3 = Gateway::for_test(dir.path(), &format!("http://{address}")).unwrap();
    g3.test_timeout = Duration::from_millis(180);
    let g3 = Arc::new(g3);
    seed(&g3, &u, bundle(now() + 3600)).await;
    let response = call(
        g3.admin_router(),
        "POST",
        route,
        &"c".repeat(32),
        json!({"model":"gpt-6.1-sol"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let result: LlmTestResult = serde_json::from_slice(&collect(response).await).unwrap();
    assert_eq!(
        result.status,
        LlmCallStatus::from_diagnostic(LlmCallDiagnostic::of(LlmErrorCode::Timeout))
    );
    server.abort();
    g3.shutdown().await;
}

fn truncated_body(first_chunk: Bytes, reason: &'static str) -> Body {
    // Suspend after the first chunk so Hyper flushes headers and partial data before aborting.
    Body::from_stream(futures::stream::unfold(
        (0u8, Some(first_chunk)),
        move |(step, chunk)| async move {
            match step {
                0 => Some((Ok::<_, std::io::Error>(chunk?), (1, None))),
                1 => {
                    tokio::task::yield_now().await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Some((
                        Err(std::io::Error::new(
                            std::io::ErrorKind::ConnectionReset,
                            reason,
                        )),
                        (2, None),
                    ))
                }
                _ => None,
            }
        },
    ))
}

#[tokio::test]
async fn proxy_preserves_http_status_on_unreadable_body_and_tracks_sse_terminal_outcomes() {
    use contracts::job::result::{
        LlmCallDiagnostic, LlmCallOutcome, LlmCallStatus, LlmErrorCode, UpstreamErrorCode,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    let d = tempfile::tempdir().unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();

    let mode = Arc::new(AtomicUsize::new(0));
    let mode_for_route = mode.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fake = axum::Router::new().route(
        "/responses",
        axum::routing::post(move || {
            let mode = mode_for_route.load(Ordering::SeqCst);
            async move {
                match mode {
                    // 0: HTTP 400 with truncated/broken stream body
                    0 => (
                        StatusCode::BAD_REQUEST,
                        truncated_body(Bytes::from_static(b"{\"error\":"), "truncated"),
                    )
                        .into_response(),
                    // 1: HTTP 200 SSE ending in EOF without terminal event
                    1 => Body::from("data: {\"type\":\"response.in_progress\"}\n\n").into_response(),
                    // 2: HTTP 200 SSE emitting response.incomplete
                    2 => Body::from("data: {\"type\":\"response.incomplete\"}\n\n").into_response(),
                    // 3: HTTP 200 SSE emitting response.completed with malformed usage
                    3 => Body::from(
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"bad-u\",\"usage\":{\"input_tokens\":10,\"input_tokens_details\":{\"cached_tokens\":99},\"output_tokens\":1}}}\n\n",
                    )
                    .into_response(),
                    // 4: HTTP 200 SSE emitting response.failed followed by connection drop
                    _ => {
                        let failed = format!(
                            "data: {}\n\n",
                            json!({"type":"response.failed","response":{"error":{"code":"model_unavailable","message":"raw"}}})
                        );
                        truncated_body(Bytes::from(failed), "drop after failed").into_response()
                    }
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, fake).await });
    let g = Arc::new(Gateway::for_test(d.path(), &format!("http://{address}")).unwrap());
    let u = UserId("proxy-diag-payer".into());
    seed(&g, &u, bundle(now() + 3600)).await;
    let key = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .unwrap();

    let reset_to_working = || async {
        let mut tx = g.store.lock(&u).await.unwrap();
        tx.record.last_call = Some(LlmCallOutcome {
            at: Timestamp::now(),
            status: LlmCallStatus::Working,
        });
        tx.save().unwrap();
    };
    let drain_tasks = || async {
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut tasks = g.tasks.lock().await;
            while let Some(task) = tasks.join_next().await {
                task.unwrap();
            }
        })
        .await
        .unwrap();
    };

    // Case 0: Truncated 400 body still records HTTP 400 (does not leave prior Working).
    reset_to_working().await;
    mode.store(0, Ordering::SeqCst);
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        key.key.expose(),
        json!({"model":"gpt-6.2-sol","store":false,"stream":true}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let rejection = response
        .extensions()
        .get::<super::http::ModelRejection>()
        .copied()
        .expect("upstream rejection metadata");
    assert_eq!(rejection.reason, "upstream_rejected");
    assert_eq!(rejection.upstream_status, Some(StatusCode::BAD_REQUEST));
    let _ = collect(response).await;
    assert_eq!(
        g.status(&u).await.unwrap().last_call.unwrap().status,
        LlmCallStatus::from_diagnostic(LlmCallDiagnostic {
            code: LlmErrorCode::InvalidRequest,
            http_status: Some(400),
            upstream_code: None,
        })
    );

    // Cases 1..=3: EOF without terminal, response.incomplete, malformed usage -> all record UpstreamUnavailable.
    for case in [1usize, 2, 3] {
        reset_to_working().await;
        mode.store(case, Ordering::SeqCst);
        let response = call(
            g.model_router(),
            "POST",
            "/v1/responses",
            key.key.expose(),
            json!({"model":"gpt-6.2-sol","store":false,"stream":true}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(response.into_body(), 1024 * 1024).await;
        drain_tasks().await;
        assert_eq!(
            g.status(&u).await.unwrap().last_call.unwrap().status,
            LlmCallStatus::from_diagnostic(LlmCallDiagnostic::of(
                LlmErrorCode::UpstreamUnavailable
            )),
            "case {case} must not leave prior Working"
        );
    }

    // Case 4: response.failed followed by connection drop preserves model_unavailable.
    reset_to_working().await;
    mode.store(4, Ordering::SeqCst);
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        key.key.expose(),
        json!({"model":"gpt-6.2-sol","store":false,"stream":true}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .is_err(),
        "case 4 must abort the client stream after the upstream drop"
    );
    drain_tasks().await;
    assert_eq!(
        g.status(&u).await.unwrap().last_call.unwrap().status,
        LlmCallStatus::from_diagnostic(LlmCallDiagnostic {
            code: LlmErrorCode::ModelUnavailable,
            http_status: None,
            upstream_code: Some(UpstreamErrorCode::ModelUnavailable),
        })
    );

    server.abort();
    g.shutdown().await;
}

#[tokio::test]
async fn test_llm_observes_late_sse_failures_preserves_metering_and_bounds_tail_wait() {
    use contracts::gateway::LlmTestResult;
    use contracts::job::result::{
        LlmCallDiagnostic, LlmCallStatus, LlmErrorCode, UpstreamErrorCode,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    let d = tempfile::tempdir().unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();

    let reset_same_chunk = now() + 900;
    let reset_split_chunk = now() + 1800;
    let reset_after_unknown = now() + 2700;
    let mode = Arc::new(AtomicUsize::new(0));
    let mode_for_route = mode.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fake = axum::Router::new().route(
        "/responses",
        axum::routing::post(move || {
            let mode = mode_for_route.load(Ordering::SeqCst);
            async move {
                match mode {
                    // 0: completed + response.failed quota error in one chunk (mirrors normal-job fixture).
                    0 => {
                        let failed = json!({
                            "type": "response.failed",
                            "response": {
                                "error": {
                                    "code": "usage_limit_reached",
                                    "resets_at": reset_same_chunk,
                                    "message": "raw secret https://internal.invalid sk-secret-tail"
                                }
                            }
                        });
                        Body::from(format!(
                            "{}data: {failed}\n\n",
                            completed("test-late-quota-1")
                        ))
                        .into_response()
                    }
                    // 1: duplicated completed ID in chunk 0, followed by response.failed in chunk 1.
                    1 => {
                        let dup = format!(
                            "{}{}",
                            completed("test-dup-quota"),
                            completed("test-dup-quota")
                        );
                        let failed = format!(
                            "data: {}\n\n",
                            json!({
                                "type": "response.failed",
                                "response": {
                                    "error": {
                                        "code": "quota_exceeded",
                                        "resets_at": reset_split_chunk,
                                        "message": "raw split secret"
                                    }
                                }
                            })
                        );
                        let stream = futures::stream::unfold(0u8, move |step| {
                            let dup = dup.clone();
                            let failed = failed.clone();
                            async move {
                                match step {
                                    0 => Some((Ok::<_, std::io::Error>(Bytes::from(dup)), 1)),
                                    1 => {
                                        tokio::time::sleep(Duration::from_millis(30)).await;
                                        Some((Ok::<_, std::io::Error>(Bytes::from(failed)), 2))
                                    }
                                    _ => None,
                                }
                            }
                        });
                        Body::from_stream(stream).into_response()
                    }
                    // 2: valid completed event followed by an idle open SSE stream.
                    2 => {
                        let done = completed("test-lingering-1");
                        let stream = futures::stream::unfold(0u8, move |step| {
                            let done = done.clone();
                            async move {
                                match step {
                                    0 => Some((Ok::<_, std::io::Error>(Bytes::from(done)), 1)),
                                    1 => {
                                        tokio::time::sleep(Duration::from_secs(5)).await;
                                        None
                                    }
                                    _ => None,
                                }
                            }
                        });
                        Body::from_stream(stream).into_response()
                    }
                    // 3: completed + response.failed with an unrecognized upstream error code.
                    3 => {
                        let failed = json!({
                            "type": "response.failed",
                            "response": {
                                "error": {
                                    "code": "mystery_internal_failure",
                                    "resets_at": reset_after_unknown,
                                    "message": "raw unknown secret https://internal.invalid sk-secret-unknown"
                                }
                            }
                        });
                        Body::from(format!(
                            "{}data: {failed}\n\n",
                            completed("test-late-unknown-1")
                        ))
                        .into_response()
                    }
                    // 4: unrecognized response.failed followed by an allowlisted quota error in chunk 1.
                    _ => {
                        let unknown = format!(
                            "data: {}\n\n",
                            json!({
                                "type": "response.failed",
                                "response": {
                                    "error": {
                                        "code": "mystery_transient_code",
                                        "message": "raw transient secret"
                                    }
                                }
                            })
                        );
                        let quota = format!(
                            "data: {}\n\n",
                            json!({
                                "type": "response.failed",
                                "response": {
                                    "error": {
                                        "code": "quota_exceeded",
                                        "resets_at": reset_after_unknown,
                                        "message": "raw late quota secret"
                                    }
                                }
                            })
                        );
                        let stream = futures::stream::unfold(0u8, move |step| {
                            let unknown = unknown.clone();
                            let quota = quota.clone();
                            async move {
                                match step {
                                    0 => Some((Ok::<_, std::io::Error>(Bytes::from(unknown)), 1)),
                                    1 => {
                                        tokio::time::sleep(Duration::from_millis(30)).await;
                                        Some((Ok::<_, std::io::Error>(Bytes::from(quota)), 2))
                                    }
                                    _ => None,
                                }
                            }
                        });
                        Body::from_stream(stream).into_response()
                    }
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, fake).await });
    let mut g = Gateway::for_test(d.path(), &format!("http://{address}")).unwrap();
    g.test_timeout = Duration::from_secs(2);
    let g = Arc::new(g);
    let u = UserId("payer-1".into());
    seed(&g, &u, bundle(now() + 3600)).await;
    let route = "/admin/credentials/payer-1/test";

    // Case 0: Same-chunk completed + response.failed reports QuotaExceeded, pauses, and meters once.
    mode.store(0, Ordering::SeqCst);
    let response = call(
        g.admin_router(),
        "POST",
        route,
        &"c".repeat(32),
        json!({"model":"gpt-6.1-sol"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let result: LlmTestResult = serde_json::from_slice(&collect(response).await).unwrap();
    let expected = LlmCallStatus::from_diagnostic(LlmCallDiagnostic {
        code: LlmErrorCode::QuotaExceeded,
        http_status: None,
        upstream_code: Some(UpstreamErrorCode::UsageLimitReached),
    });
    assert_eq!(result.status, expected);
    let status = g.status(&u).await.unwrap();
    let last_call = status.last_call.as_ref().unwrap();
    assert_eq!(last_call.status, expected);
    assert_eq!(last_call.at.get().subsec_nanosecond() % 1_000, 0);
    assert_eq!(
        status.paused_until.map(Timestamp::as_second),
        Some(reset_same_chunk)
    );
    let usage = g.usage(&u, None).await.unwrap().usage;
    assert_eq!(usage.input_tokens, 10);
    assert_eq!(usage.requests, Some(1));
    let serialized = format!(
        "{}{}",
        serde_json::to_string(&result).unwrap(),
        serde_json::to_string(&status).unwrap()
    );
    for secret in ["raw secret", "internal.invalid", "sk-secret-tail"] {
        assert!(
            !serialized.contains(secret),
            "same-chunk quota failure exposed raw provider data"
        );
    }

    // Case 1: Split-chunk duplicate completed + late response.failed deduplicates usage and records failure.
    mode.store(1, Ordering::SeqCst);
    let response = call(
        g.admin_router(),
        "POST",
        route,
        &"c".repeat(32),
        json!({"model":"gpt-6.1-sol"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let result: LlmTestResult = serde_json::from_slice(&collect(response).await).unwrap();
    let expected = LlmCallStatus::from_diagnostic(LlmCallDiagnostic {
        code: LlmErrorCode::QuotaExceeded,
        http_status: None,
        upstream_code: Some(UpstreamErrorCode::QuotaExceeded),
    });
    assert_eq!(result.status, expected);
    let status = g.status(&u).await.unwrap();
    assert_eq!(status.last_call.as_ref().unwrap().status, expected);
    assert_eq!(
        status.paused_until.map(Timestamp::as_second),
        Some(reset_split_chunk)
    );
    let usage = g.usage(&u, None).await.unwrap().usage;
    assert_eq!(usage.input_tokens, 20);
    assert_eq!(usage.requests, Some(2));
    assert!(
        !serde_json::to_string(&result)
            .unwrap()
            .contains("raw split secret")
    );

    // Case 2: Open idle stream after response.completed returns Working within bounded post-completion drain.
    mode.store(2, Ordering::SeqCst);
    let started = std::time::Instant::now();
    let response = call(
        g.admin_router(),
        "POST",
        route,
        &"c".repeat(32),
        json!({"model":"gpt-6.1-sol"}),
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_millis(1200),
        "post-completion wait exceeded bounded tail drain: {:?}",
        started.elapsed()
    );
    assert_eq!(response.status(), StatusCode::OK);
    let result: LlmTestResult = serde_json::from_slice(&collect(response).await).unwrap();
    assert_eq!(result.status, LlmCallStatus::Working);
    let status = g.status(&u).await.unwrap();
    let last_call = status.last_call.unwrap();
    assert_eq!(last_call.status, LlmCallStatus::Working);
    assert_eq!(last_call.at.get().subsec_nanosecond() % 1_000, 0);
    let usage = g.usage(&u, None).await.unwrap().usage;
    assert_eq!(usage.input_tokens, 30);
    assert_eq!(usage.requests, Some(3));

    let u_unknown = UserId("payer-unknown".into());
    seed(&g, &u_unknown, bundle(now() + 3600)).await;
    let route_unknown = "/admin/credentials/payer-unknown/test";

    // Case 3: Completed + unrecognized response.failed records Unknown without pausing or leaking raw text.
    mode.store(3, Ordering::SeqCst);
    let response = call(
        g.admin_router(),
        "POST",
        route_unknown,
        &"c".repeat(32),
        json!({"model":"gpt-6.1-sol"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let result: LlmTestResult = serde_json::from_slice(&collect(response).await).unwrap();
    let expected = LlmCallStatus::from_diagnostic(LlmCallDiagnostic::of(LlmErrorCode::Unknown));
    assert_eq!(result.status, expected);
    assert_eq!(
        result.status,
        LlmCallStatus::NotWorking {
            message: "The LLM provider reported an unrecognized error.".to_owned(),
            diagnostic: Some(LlmCallDiagnostic {
                code: LlmErrorCode::Unknown,
                http_status: None,
                upstream_code: None,
            }),
        }
    );
    let status = g.status(&u_unknown).await.unwrap();
    assert_eq!(status.last_call.as_ref().unwrap().status, expected);
    assert_eq!(status.paused_until, None);
    let usage = g.usage(&u_unknown, None).await.unwrap().usage;
    assert_eq!(usage.input_tokens, 10);
    assert_eq!(usage.requests, Some(1));
    let serialized = format!(
        "{}{}",
        serde_json::to_string(&result).unwrap(),
        serde_json::to_string(&status).unwrap()
    );
    for secret in [
        "mystery_internal_failure",
        "raw unknown secret",
        "internal.invalid",
        "sk-secret-unknown",
        "server log",
    ] {
        assert!(
            !serialized.contains(secret),
            "unknown failure exposed raw provider data"
        );
    }

    // Case 4: Unrecognized response.failed deferred in the tail window lets a later quota error win and pause.
    mode.store(4, Ordering::SeqCst);
    let response = call(
        g.admin_router(),
        "POST",
        route_unknown,
        &"c".repeat(32),
        json!({"model":"gpt-6.1-sol"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let result: LlmTestResult = serde_json::from_slice(&collect(response).await).unwrap();
    let expected = LlmCallStatus::from_diagnostic(LlmCallDiagnostic {
        code: LlmErrorCode::QuotaExceeded,
        http_status: None,
        upstream_code: Some(UpstreamErrorCode::QuotaExceeded),
    });
    assert_eq!(result.status, expected);
    let status = g.status(&u_unknown).await.unwrap();
    assert_eq!(status.last_call.as_ref().unwrap().status, expected);
    assert_eq!(
        status.paused_until.map(Timestamp::as_second),
        Some(reset_after_unknown)
    );
    let usage = g.usage(&u_unknown, None).await.unwrap().usage;
    assert_eq!(usage.input_tokens, 10);
    assert_eq!(usage.requests, Some(1));
    let serialized = format!(
        "{}{}",
        serde_json::to_string(&result).unwrap(),
        serde_json::to_string(&status).unwrap()
    );
    for secret in [
        "mystery_transient_code",
        "raw transient secret",
        "raw late quota secret",
    ] {
        assert!(
            !serialized.contains(secret),
            "late quota failure exposed raw provider data"
        );
    }

    server.abort();
    g.shutdown().await;
}

#[tokio::test]
async fn proxy_confirmed_401_commits_relink_when_error_body_stalls() {
    use contracts::job::result::{LlmCallDiagnostic, LlmCallStatus, LlmErrorCode};

    let d = tempfile::tempdir().unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let stalled_401 = axum::Router::new().route(
        "/responses",
        axum::routing::post(|| async {
            let stream = futures::stream::unfold(0u8, |step| async move {
                match step {
                    0 => Some((
                        Ok::<_, std::io::Error>(Bytes::from_static(b"{\"error\":")),
                        1,
                    )),
                    1 => {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        None
                    }
                    _ => None,
                }
            });
            (StatusCode::UNAUTHORIZED, Body::from_stream(stream)).into_response()
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, stalled_401).await });
    let mut g = Gateway::for_test(d.path(), &format!("http://{address}")).unwrap();
    g.confirmed_401_body_timeout = Duration::from_millis(100);
    let g = Arc::new(g);
    let u = UserId("stalled-401-payer".into());
    seed(&g, &u, bundle(now() + 3600)).await;
    let key = g
        .mint(&ContainerId::Judge { payer: u.clone() })
        .await
        .unwrap();

    let started = std::time::Instant::now();
    let response = call(
        g.model_router(),
        "POST",
        "/v1/responses",
        key.key.expose(),
        json!({"model":"gpt-6.2-sol","store":false,"stream":true}),
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "confirmed 401 stalled on optional body: {:?}",
        started.elapsed()
    );
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let status = g.status(&u).await.unwrap();
    assert_eq!(status.relink_reason, Some(RelinkReason::Terminal));
    assert_eq!(
        status.last_call.unwrap().status,
        LlmCallStatus::from_diagnostic(LlmCallDiagnostic {
            code: LlmErrorCode::AuthFailed,
            http_status: Some(401),
            upstream_code: None,
        })
    );

    server.abort();
    g.shutdown().await;
}

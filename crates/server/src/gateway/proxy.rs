//! Model boundary, streaming SSE tap and response-ID accounting.

use super::{Error, Gateway, auth::Access, http::upstream_rejection};
use axum::{
    Json,
    body::{Body, Bytes},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use contracts::{
    gateway::{CredentialMode, LlmTestResult, TestLlmRequest},
    ids::UserId,
    job::result::{
        LlmCallDiagnostic, LlmCallOutcome, LlmCallStatus, LlmErrorCode, UpstreamErrorCode, Usage,
    },
    time::Timestamp,
};
use futures::StreamExt;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

const TEST_MAX_STREAM_BYTES: usize = 512 * 1024;
const TEST_MAX_ERROR_BYTES: usize = 256 * 1024;
const TEST_POST_COMPLETION_DRAIN: Duration = Duration::from_millis(250);
const ADMIN_TEST_KEY: &str = "admin_test";

struct TestGuard<'a> {
    set: &'a std::sync::Mutex<std::collections::HashSet<UserId>>,
    user: UserId,
}

impl Drop for TestGuard<'_> {
    fn drop(&mut self) {
        self.set
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.user);
    }
}

pub(super) fn extract_upstream_code(value: &Value) -> Option<&str> {
    [
        value.pointer("/error/code"),
        value.pointer("/error/type"),
        value.pointer("/detail/code"),
        value.pointer("/detail/error/code"),
        value.get("code"),
        value.get("error"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .find(|raw| UpstreamErrorCode::parse_allowlisted(raw).is_some())
}

pub(super) fn extract_sse_error(event: &Value) -> Option<(LlmCallDiagnostic, Option<i64>)> {
    match event.get("type").and_then(Value::as_str) {
        Some("response.failed") => {
            let error = event.pointer("/response/error").unwrap_or(&Value::Null);
            let raw_code = [error.get("code"), error.get("type")]
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .find(|raw| UpstreamErrorCode::parse_allowlisted(raw).is_some());
            let diagnostic = LlmCallDiagnostic::from_upstream(None, raw_code);
            let resets_at = error.get("resets_at").and_then(Value::as_i64);
            Some((diagnostic, resets_at))
        }
        Some("error") => {
            let nested = event.get("error").unwrap_or(&Value::Null);
            let raw_code = [
                nested.get("code"),
                nested.get("type"),
                event.get("code"),
                event.get("error"),
            ]
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .find(|raw| UpstreamErrorCode::parse_allowlisted(raw).is_some());
            let diagnostic = LlmCallDiagnostic::from_upstream(None, raw_code);
            let resets_at = nested
                .get("resets_at")
                .or_else(|| event.get("resets_at"))
                .and_then(Value::as_i64);
            Some((diagnostic, resets_at))
        }
        _ => None,
    }
}

fn transport_diagnostic(error: &reqwest::Error) -> LlmCallDiagnostic {
    LlmCallDiagnostic::of(if error.is_timeout() {
        LlmErrorCode::Timeout
    } else {
        LlmErrorCode::UpstreamUnavailable
    })
}

fn diagnostic_outcome(diagnostic: LlmCallDiagnostic) -> LlmCallOutcome {
    LlmCallOutcome {
        at: super::now_micros(),
        status: LlmCallStatus::from_diagnostic(diagnostic),
    }
}

fn valid_test_completion(event: &Value) -> Result<Option<(String, Usage)>, Error> {
    let Some((id, usage)) = completion(event)? else {
        return Ok(None);
    };
    let response = event.get("response").ok_or(Error::Usage)?;
    if response
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|status| status != "completed")
    {
        return Err(Error::Body);
    }
    if response.get("error").is_some_and(|err| !err.is_null()) {
        return Err(Error::Body);
    }
    if usage.output_tokens == 0 {
        return Err(Error::Body);
    }
    Ok(Some((id, usage)))
}

pub(super) struct Models {
    etag: String,
    body: Bytes,
    headers: HeaderMap,
    generation: u64,
}

pub(super) fn validate_body(value: &Value) -> Result<(), Error> {
    const FIELDS: &[&str] = &[
        "model",
        "stream",
        "service_tier",
        "input",
        "tools",
        "tool_choice",
        "parallel_tool_calls",
        "reasoning",
        "store",
        "stream_options",
        "include",
        "prompt_cache_key",
        "prompt_cache_options",
        "text",
        "client_metadata",
        "access_programs",
        "request_country",
    ];
    for field in value
        .as_object()
        .ok_or(Error::ModelPolicy("body_must_be_object"))?
        .keys()
    {
        if !FIELDS.contains(&field.as_str()) {
            return Err(Error::ModelPolicy(match field.as_str() {
                "previous_response_id" => "previous_response_id_unsupported",
                _ => "unsupported_field",
            }));
        }
    }
    if value
        .get("tool_choice")
        .is_some_and(|choice| !matches!(choice.as_str(), Some("auto" | "none" | "required")))
    {
        return Err(Error::ModelPolicy("unsupported_tool_choice"));
    }
    if value.get("store") != Some(&Value::Bool(false)) {
        return Err(Error::ModelPolicy("store_must_be_false"));
    }
    if value.get("stream") != Some(&Value::Bool(true)) {
        return Err(Error::ModelPolicy("stream_must_be_true"));
    }
    if let Some(tools) = value.get("tools") {
        validate_tools(tools, 0)?;
    }
    if let Some(input) = value.get("input") {
        for item in input
            .as_array()
            .ok_or(Error::ModelPolicy("input_must_be_array"))?
        {
            if item.get("type").and_then(Value::as_str) == Some("additional_tools") {
                validate_tools(
                    item.get("tools")
                        .ok_or(Error::ModelPolicy("missing_tools"))?,
                    0,
                )?;
            }
        }
    }
    Ok(())
}

fn validate_tools(value: &Value, depth: usize) -> Result<(), Error> {
    if depth > 16 {
        return Err(Error::ModelPolicy("tool_nesting_limit"));
    }
    for tool in value
        .as_array()
        .ok_or(Error::ModelPolicy("tools_must_be_array"))?
    {
        match tool.get("type").and_then(Value::as_str) {
            Some("function" | "custom") => (),
            Some("namespace") => validate_tools(
                tool.get("tools")
                    .ok_or(Error::ModelPolicy("missing_tools"))?,
                depth + 1,
            )?,
            Some("web_search" | "web_search_preview") => {
                return Err(Error::ModelPolicy("hosted_web_search_unsupported"));
            }
            _ => return Err(Error::ModelPolicy("unsupported_tool")),
        }
    }
    Ok(())
}

fn connection_header(headers: &HeaderMap, name: &str) -> bool {
    headers
        .get_all("connection")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|v| v.trim().eq_ignore_ascii_case(name))
}
fn forward_request(name: &str) -> bool {
    matches!(
        name,
        "originator"
            | "user-agent"
            | "session-id"
            | "thread-id"
            | "x-client-request-id"
            | "x-openai-internal-codex-responses-lite"
            | "accept"
    ) || name.starts_with("x-codex-")
}
fn forward_response(name: &str) -> bool {
    matches!(name, "x-models-etag" | "x-oai-request-id" | "retry-after")
        || name.starts_with("x-codex-")
}
pub(super) fn response_headers(headers: &HeaderMap) -> HeaderMap {
    headers
        .iter()
        .filter(|(name, _)| {
            forward_response(name.as_str()) && !connection_header(headers, name.as_str())
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

#[derive(Default)]
struct ModelRequestOptions<'a> {
    query: Option<&'a str>,
    etag: Option<&'a str>,
    timeout: Option<Duration>,
}

impl Gateway {
    async fn send_model(
        &self,
        route: &str,
        body: Option<&Value>,
        headers: &HeaderMap,
        access: &Access,
        options: ModelRequestOptions<'_>,
    ) -> Result<reqwest::Response, Error> {
        let backend = match (&access.account, &access.endpoint) {
            (Some(_), None) => &self.upstream.backend,
            (None, Some(endpoint)) => &endpoint.base_url,
            _ => return Err(Error::Configuration),
        };
        let mut url =
            reqwest::Url::parse(&format!("{backend}/{route}")).map_err(|_| Error::Configuration)?;
        if let Some(version) = options.query {
            url.query_pairs_mut().append_pair("client_version", version);
        }
        let mut request = if body.is_some() {
            self.upstream.model_client.post(url)
        } else {
            self.upstream.model_client.get(url)
        };
        if let Some(timeout) = options.timeout {
            request = request.timeout(timeout);
        }
        for (name, value) in headers
            .iter()
            .filter(|(n, _)| forward_request(n.as_str()) && !connection_header(headers, n.as_str()))
        {
            request = request.header(name, value);
        }
        request = request
            .bearer_auth(access.token.expose())
            .header("accept-encoding", "identity");
        request = match &access.account {
            Some(account) => request.header("chatgpt-account-id", account),
            None => access
                .endpoint
                .as_ref()
                .ok_or(Error::Configuration)?
                .apply(request),
        };
        if access.fedramp {
            request = request.header("X-OpenAI-Fedramp", "true");
        }
        if let Some(etag) = options.etag {
            request = request.header("if-none-match", etag);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        Ok(request.send().await?)
    }

    async fn record_failure(
        &self,
        user: &UserId,
        link_generation: u32,
        diagnostic: LlmCallDiagnostic,
        resets_at: Option<Option<i64>>,
    ) -> Result<LlmCallOutcome, Error> {
        let outcome = diagnostic_outcome(diagnostic);
        let mut tx = self.store.lock(user).await?;
        if tx.record.active_link(link_generation) {
            tx.record.last_call = Some(outcome.clone());
            if let Some(reset) = resets_at {
                tx.record.observe_reset(reset);
            }
            tx.save()?;
        }
        Ok(outcome)
    }

    /// Runs one bounded synthetic Responses generation using the payer's active provider.
    pub(super) async fn test_llm(
        &self,
        user: &UserId,
        command: &TestLlmRequest,
    ) -> Result<LlmTestResult, Error> {
        if !command.valid() {
            return Err(Error::Body);
        }
        let _guard = {
            let mut active = self
                .testing
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !active.insert(user.clone()) {
                return Err(Error::TestInProgress);
            }
            TestGuard {
                set: &self.testing,
                user: user.clone(),
            }
        };
        let _permit = self
            .streams
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Busy)?;
        let started = Instant::now();
        let deadline = started + self.test_timeout;
        let duration_ms = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let remaining = || deadline.saturating_duration_since(Instant::now());
        let tx = tokio::time::timeout(remaining(), self.store.lock(user))
            .await
            .map_err(|_| Error::Busy)??;
        let mode = if tx.record.sub2api.is_some() {
            CredentialMode::Sub2api
        } else {
            CredentialMode::ChatgptPlan
        };
        let result_with = |at, status| LlmTestResult {
            at,
            mode,
            model: command.model.clone(),
            duration_ms: duration_ms(),
            status,
        };
        let access =
            match tokio::time::timeout(remaining(), self.access_locked(user, tx, None)).await {
                Ok(result) => result?,
                Err(_) => {
                    // An independent refresh task retains lock ownership; return Timeout without starting a paid call.
                    let outcome = diagnostic_outcome(LlmCallDiagnostic::of(LlmErrorCode::Timeout));
                    return Ok(result_with(outcome.at, outcome.status));
                }
            };
        let payload = json!({
            "model": command.model,
            "store": false,
            "stream": true,
            "tools": [],
            "tool_choice": "none",
            "reasoning": { "effort": "low" },
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "Reply with OK."
                }]
            }]
        });
        validate_body(&payload)?;
        let mut headers = HeaderMap::new();
        headers.insert("accept", HeaderValue::from_static("text/event-stream"));
        let budget = remaining();
        if budget.is_zero() {
            let outcome = self
                .record_failure(
                    user,
                    access.link_generation,
                    LlmCallDiagnostic::of(LlmErrorCode::Timeout),
                    None,
                )
                .await?;
            return Ok(result_with(outcome.at, outcome.status));
        }
        let mut response = match self
            .send_model(
                "responses",
                Some(&payload),
                &headers,
                &access,
                ModelRequestOptions {
                    timeout: Some(budget),
                    ..Default::default()
                },
            )
            .await
        {
            Ok(response) => response,
            Err(Error::Http(error)) => {
                let outcome = self
                    .record_failure(
                        user,
                        access.link_generation,
                        transport_diagnostic(&error),
                        None,
                    )
                    .await?;
                return Ok(result_with(outcome.at, outcome.status));
            }
            Err(error) => return Err(error),
        };
        let (generation, link_generation) = if response.status() == StatusCode::UNAUTHORIZED {
            let confirmed = if access.account.is_some() {
                let budget = remaining();
                if budget.is_zero() {
                    let outcome = self
                        .record_failure(
                            user,
                            access.link_generation,
                            LlmCallDiagnostic::of(LlmErrorCode::Timeout),
                            None,
                        )
                        .await?;
                    return Ok(result_with(outcome.at, outcome.status));
                }
                tokio::time::sleep(Duration::from_millis(50).min(budget)).await;
                let previous_link = access.link_generation;
                let budget = remaining();
                if budget.is_zero() {
                    let outcome = self
                        .record_failure(
                            user,
                            previous_link,
                            LlmCallDiagnostic::of(LlmErrorCode::Timeout),
                            None,
                        )
                        .await?;
                    return Ok(result_with(outcome.at, outcome.status));
                }
                let refreshed =
                    match tokio::time::timeout(budget, self.access(user, Some(access.generation)))
                        .await
                    {
                        Ok(Ok(refreshed)) => refreshed,
                        Ok(Err(Error::Unlinked)) => {
                            let diagnostic = LlmCallDiagnostic::from_upstream(Some(401), None);
                            let outcome = self
                                .record_failure(user, previous_link, diagnostic, None)
                                .await?;
                            return Ok(result_with(outcome.at, outcome.status));
                        }
                        Ok(Err(error)) => return Err(error),
                        Err(_) => {
                            let outcome =
                                diagnostic_outcome(LlmCallDiagnostic::of(LlmErrorCode::Timeout));
                            return Ok(result_with(outcome.at, outcome.status));
                        }
                    };
                if previous_link != refreshed.link_generation {
                    return Err(Error::LinkChanged);
                }
                let budget = remaining();
                if budget.is_zero() {
                    let outcome = self
                        .record_failure(
                            user,
                            refreshed.link_generation,
                            LlmCallDiagnostic::of(LlmErrorCode::Timeout),
                            None,
                        )
                        .await?;
                    return Ok(result_with(outcome.at, outcome.status));
                }
                response = match self
                    .send_model(
                        "responses",
                        Some(&payload),
                        &headers,
                        &refreshed,
                        ModelRequestOptions {
                            timeout: Some(budget),
                            ..Default::default()
                        },
                    )
                    .await
                {
                    Ok(response) => response,
                    Err(Error::Http(error)) => {
                        let outcome = self
                            .record_failure(
                                user,
                                refreshed.link_generation,
                                transport_diagnostic(&error),
                                None,
                            )
                            .await?;
                        return Ok(result_with(outcome.at, outcome.status));
                    }
                    Err(error) => return Err(error),
                };
                (
                    response.status() == StatusCode::UNAUTHORIZED,
                    refreshed.generation,
                    refreshed.link_generation,
                )
            } else {
                (true, access.generation, access.link_generation)
            };
            if confirmed.0 {
                let req_id = super::auth::request_id(response.headers());
                let body = tokio::time::timeout(
                    remaining(),
                    bounded_bytes(response, TEST_MAX_ERROR_BYTES),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .unwrap_or(Value::Null);
                let diagnostic =
                    LlmCallDiagnostic::from_upstream(Some(401), extract_upstream_code(&body));
                let outcome = diagnostic_outcome(diagnostic);
                let mut tx = self.store.lock(user).await?;
                if tx.record.active_generation(confirmed.1) {
                    tx.record.reason = Some(contracts::gateway::RelinkReason::Terminal);
                    tx.record.last_call = Some(outcome.clone());
                    tx.outcome(
                        "test",
                        "terminal",
                        Some(401),
                        Some("confirmed_unauthorized"),
                        req_id,
                    );
                    tx.save()?;
                }
                return Ok(result_with(outcome.at, outcome.status));
            }
            (confirmed.1, confirmed.2)
        } else {
            (access.generation, access.link_generation)
        };
        let _ = generation;
        let status = response.status();
        self.capture_limits(user, link_generation, response.headers())
            .await?;
        if !status.is_success() {
            let bytes = match tokio::time::timeout(
                remaining(),
                bounded_bytes(response, TEST_MAX_ERROR_BYTES),
            )
            .await
            {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(_)) | Err(_) => Bytes::new(),
            };
            let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let diagnostic = LlmCallDiagnostic::from_upstream(
                Some(status.as_u16()),
                extract_upstream_code(&value),
            );
            let reset = (status == StatusCode::TOO_MANY_REQUESTS
                || diagnostic.code == LlmErrorCode::QuotaExceeded)
                .then(|| value.pointer("/error/resets_at").and_then(Value::as_i64));
            let outcome = self
                .record_failure(user, link_generation, diagnostic, reset)
                .await?;
            return Ok(result_with(outcome.at, outcome.status));
        }

        let mut stream = response.bytes_stream();
        let mut tap = Tap::default();
        let mut total_bytes = 0usize;
        let mut metered = std::collections::BTreeSet::new();
        let mut completed_at: Option<Timestamp> = None;
        let mut tail_deadline: Option<Instant> = None;
        let mut unknown_failure: Option<LlmCallDiagnostic> = None;
        let fallback_diagnostic = loop {
            let budget = tail_deadline
                .unwrap_or(deadline)
                .saturating_duration_since(Instant::now());
            if budget.is_zero() {
                break LlmCallDiagnostic::of(LlmErrorCode::Timeout);
            }
            let chunk = match tokio::time::timeout(budget, stream.next()).await {
                Ok(Some(Ok(bytes))) => bytes,
                Ok(Some(Err(error))) => break transport_diagnostic(&error),
                Ok(None) => break LlmCallDiagnostic::of(LlmErrorCode::UpstreamUnavailable),
                Err(_) => break LlmCallDiagnostic::of(LlmErrorCode::Timeout),
            };
            total_bytes = total_bytes.saturating_add(chunk.len());
            if total_bytes > TEST_MAX_STREAM_BYTES {
                let diagnostic = unknown_failure
                    .unwrap_or_else(|| LlmCallDiagnostic::of(LlmErrorCode::UpstreamUnavailable));
                let outcome = self
                    .record_failure(user, link_generation, diagnostic, None)
                    .await?;
                return Ok(result_with(outcome.at, outcome.status));
            }
            let Ok(events) = tap.push(&chunk) else {
                let diagnostic = unknown_failure
                    .unwrap_or_else(|| LlmCallDiagnostic::of(LlmErrorCode::UpstreamUnavailable));
                let outcome = self
                    .record_failure(user, link_generation, diagnostic, None)
                    .await?;
                return Ok(result_with(outcome.at, outcome.status));
            };
            for event in events {
                if let Some((diagnostic, resets_at)) = extract_sse_error(&event) {
                    if diagnostic.code == LlmErrorCode::Unknown {
                        unknown_failure.get_or_insert(diagnostic);
                        tail_deadline.get_or_insert_with(|| {
                            deadline.min(Instant::now() + TEST_POST_COMPLETION_DRAIN)
                        });
                        continue;
                    }
                    let reset =
                        (diagnostic.code == LlmErrorCode::QuotaExceeded).then_some(resets_at);
                    let outcome = self
                        .record_failure(user, link_generation, diagnostic, reset)
                        .await?;
                    return Ok(result_with(outcome.at, outcome.status));
                }
                if event.get("type").and_then(Value::as_str) == Some("response.incomplete") {
                    let diagnostic = unknown_failure.unwrap_or_else(|| {
                        LlmCallDiagnostic::of(LlmErrorCode::UpstreamUnavailable)
                    });
                    let outcome = self
                        .record_failure(user, link_generation, diagnostic, None)
                        .await?;
                    return Ok(result_with(outcome.at, outcome.status));
                }
                match valid_test_completion(&event) {
                    Ok(Some((id, usage))) => {
                        if !metered.contains(&id) {
                            if metered.len() >= 256 {
                                let diagnostic = unknown_failure.unwrap_or_else(|| {
                                    LlmCallDiagnostic::of(LlmErrorCode::UpstreamUnavailable)
                                });
                                let outcome = self
                                    .record_failure(user, link_generation, diagnostic, None)
                                    .await?;
                                return Ok(result_with(outcome.at, outcome.status));
                            }
                            self.store
                                .meter(user, ADMIN_TEST_KEY, &id, usage, link_generation)
                                .await?;
                            metered.insert(id);
                        }
                        if completed_at.is_none() {
                            completed_at = Some(super::now_micros());
                            tail_deadline.get_or_insert_with(|| {
                                deadline.min(Instant::now() + TEST_POST_COMPLETION_DRAIN)
                            });
                        }
                    }
                    Ok(None) => {}
                    Err(_) => {
                        let diagnostic = unknown_failure.unwrap_or_else(|| {
                            LlmCallDiagnostic::of(LlmErrorCode::UpstreamUnavailable)
                        });
                        let outcome = self
                            .record_failure(user, link_generation, diagnostic, None)
                            .await?;
                        return Ok(result_with(outcome.at, outcome.status));
                    }
                }
            }
        };
        if let Some(diagnostic) = unknown_failure {
            let outcome = self
                .record_failure(user, link_generation, diagnostic, None)
                .await?;
            return Ok(result_with(outcome.at, outcome.status));
        }
        if let Some(at) = completed_at {
            return Ok(result_with(at, LlmCallStatus::Working));
        }
        let outcome = self
            .record_failure(user, link_generation, fallback_diagnostic, None)
            .await?;
        Ok(result_with(outcome.at, outcome.status))
    }

    pub(super) async fn proxy(
        self: &Arc<Self>,
        headers: HeaderMap,
        query: Option<String>,
        body: Option<Bytes>,
    ) -> Result<Response, Error> {
        let bearer = super::http::bearer(&headers).ok_or(Error::Key)?;
        let key = super::store::digest(bearer.as_bytes());
        if !self.store.key_live(&key) {
            return Err(Error::Key);
        }
        let key_semaphore = {
            let mut keys = self.key_streams.lock().await;
            keys.retain(|_, semaphore| semaphore.strong_count() > 0);
            if let Some(semaphore) = keys.get(&key).and_then(std::sync::Weak::upgrade) {
                semaphore
            } else {
                let semaphore = Arc::new(tokio::sync::Semaphore::new(2));
                keys.insert(key.clone(), Arc::downgrade(&semaphore));
                semaphore
            }
        };
        let permits = tokio::time::timeout(std::time::Duration::from_millis(100), async {
            let key_permit = key_semaphore
                .acquire_owned()
                .await
                .map_err(|_| Error::Busy)?;
            let global = self
                .streams
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| Error::Busy)?;
            Ok::<_, Error>((key_permit, global))
        })
        .await
        .map_err(|_| Error::Busy)??;
        let (user, key, tx) = self.authenticate(bearer).await?;
        // The listener bounds the buffer. Parse it only after authenticating and acquiring the request permits.
        let body = body
            .map(|bytes| {
                let Json(value) = Json::<Value>::from_bytes(&bytes)
                    .map_err(|_| Error::ModelPolicy("invalid_json"))?;
                validate_body(&value)?;
                Ok::<_, Error>(value)
            })
            .transpose()?;
        let expires_at = tx.record.keys.get(&key).ok_or(Error::Key)?.expires_at;
        let access = self.access_locked(&user, tx, None).await?;
        let models = body.is_none();
        let etag = if models {
            self.models
                .lock()
                .await
                .get(&user)
                .filter(|m| m.generation == access.generation)
                .map(|m| m.etag.clone())
        } else {
            None
        };
        let route = if models { "models" } else { "responses" };
        let mut response = match self
            .send_model(
                route,
                body.as_ref(),
                &headers,
                &access,
                ModelRequestOptions {
                    query: query.as_deref(),
                    etag: etag.as_deref(),
                    ..Default::default()
                },
            )
            .await
        {
            Ok(response) => response,
            Err(Error::Http(error)) => {
                if !models {
                    let _ = self
                        .record_failure(
                            &user,
                            access.link_generation,
                            transport_diagnostic(&error),
                            None,
                        )
                        .await;
                }
                return Err(Error::Http(error));
            }
            Err(error) => return Err(error),
        };
        let (generation, link_generation) = if response.status() == StatusCode::UNAUTHORIZED {
            let (confirmed, access) = if access.account.is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let previous_link = access.link_generation;
                let access = self.access(&user, Some(access.generation)).await?;
                if previous_link != access.link_generation {
                    return Err(Error::Key);
                }
                response = match self
                    .send_model(
                        route,
                        body.as_ref(),
                        &headers,
                        &access,
                        ModelRequestOptions {
                            query: query.as_deref(),
                            ..Default::default()
                        },
                    )
                    .await
                {
                    Ok(response) => response,
                    Err(Error::Http(error)) => {
                        if !models {
                            let _ = self
                                .record_failure(
                                    &user,
                                    access.link_generation,
                                    transport_diagnostic(&error),
                                    None,
                                )
                                .await;
                        }
                        return Err(Error::Http(error));
                    }
                    Err(error) => return Err(error),
                };
                (response.status() == StatusCode::UNAUTHORIZED, access)
            } else {
                (true, access)
            };
            if confirmed {
                let result = async {
                    let req_id = super::auth::request_id(response.headers());
                    let body = tokio::time::timeout(
                        self.confirmed_401_body_timeout,
                        bounded_bytes(response, 64 * 1024),
                    )
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    .unwrap_or(Value::Null);
                    let diagnostic =
                        LlmCallDiagnostic::from_upstream(Some(401), extract_upstream_code(&body));
                    let mut tx = self.store.lock(&user).await?;
                    // A rejection of an older generation must not poison a newer link/refresh.
                    if tx.record.active_generation(access.generation) {
                        tx.record.reason = Some(contracts::gateway::RelinkReason::Terminal);
                        if !models {
                            tx.record.last_call = Some(diagnostic_outcome(diagnostic));
                        }
                        tx.outcome(
                            "model",
                            "terminal",
                            Some(401),
                            Some("confirmed_unauthorized"),
                            req_id,
                        );
                        tx.save()?;
                    }
                    Ok::<_, Error>(Error::Unlinked.into_response())
                }
                .await;
                return Ok(upstream_rejection(
                    result.unwrap_or_else(Error::into_response),
                    StatusCode::UNAUTHORIZED,
                ));
            }
            (access.generation, access.link_generation)
        } else {
            (access.generation, access.link_generation)
        };
        let status = response.status();
        let output_headers = response_headers(response.headers());
        if let Err(error) = self
            .capture_limits(&user, link_generation, response.headers())
            .await
        {
            if status.is_success() || status == StatusCode::NOT_MODIFIED {
                return Err(error);
            }
            return Ok(upstream_rejection(error.into_response(), status));
        }
        if models {
            if status == StatusCode::NOT_MODIFIED {
                let cache = self.models.lock().await;
                if let Some(model) = cache.get(&user).filter(|m| m.generation == generation) {
                    let mut headers = model.headers.clone();
                    headers.extend(output_headers);
                    return Ok((StatusCode::OK, headers, model.body.clone()).into_response());
                }
                return Err(Error::Body);
            }
            let bytes = match bounded_bytes(response, 4 * 1024 * 1024).await {
                Ok(bytes) => bytes,
                Err(error) if status.is_success() => return Err(error),
                Err(error) => return Ok(upstream_rejection(error.into_response(), status)),
            };
            if status.is_success()
                && let Some(etag) = output_headers
                    .get("x-models-etag")
                    .and_then(|v| v.to_str().ok())
            {
                self.models.lock().await.insert(
                    user,
                    Models {
                        etag: etag.into(),
                        body: bytes.clone(),
                        headers: output_headers.clone(),
                        generation,
                    },
                );
            }
            let reply = (status, output_headers, bytes).into_response();
            return Ok(if status.is_success() {
                reply
            } else {
                upstream_rejection(reply, status)
            });
        }
        if !status.is_success() {
            let result = async {
                match bounded_bytes(response, 4 * 1024 * 1024).await {
                    Ok(bytes) => {
                        let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                        let diagnostic = LlmCallDiagnostic::from_upstream(
                            Some(status.as_u16()),
                            extract_upstream_code(&value),
                        );
                        let reset = (status == StatusCode::TOO_MANY_REQUESTS
                            || diagnostic.code == LlmErrorCode::QuotaExceeded)
                            .then(|| value.pointer("/error/resets_at").and_then(Value::as_i64));
                        self.record_failure(&user, link_generation, diagnostic, reset)
                            .await?;
                        Ok::<_, Error>((status, output_headers, bytes).into_response())
                    }
                    Err(error) => {
                        // Preserve the observed HTTP status even when the error body is truncated or oversized.
                        let diagnostic =
                            LlmCallDiagnostic::from_upstream(Some(status.as_u16()), None);
                        let reset = (status == StatusCode::TOO_MANY_REQUESTS).then_some(None);
                        let _ = self
                            .record_failure(&user, link_generation, diagnostic, reset)
                            .await;
                        Err(error)
                    }
                }
            }
            .await;
            return Ok(upstream_rejection(
                result.unwrap_or_else(Error::into_response),
                status,
            ));
        }
        let store = self.store.clone();
        let (sender, receiver) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(8);
        let mut tasks = self.tasks.lock().await;
        while tasks.try_join_next().is_some() {}
        tasks.spawn(async move {
            // Drains retain the key permit so disconnects cannot bypass its concurrency cap.
            let (_key_permit, global_permit) = permits;
            let mut global_permit = Some(global_permit);
            // The model client's 45-minute total timeout also bounds abandoned streams.
            let mut liveness = tokio::time::interval(std::time::Duration::from_secs(1));
            liveness.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut stream = response.bytes_stream();
            let mut tap = Tap::default();
            let mut metered = std::collections::BTreeSet::new();
            let mut terminal_seen = false;
            let mut failure_event_seen = false;
            let mut failure_event_unknown = false;
            let mut rejection_logged = false;
            let mut log_rejection = |reason: &'static str| {
                if !rejection_logged {
                    tracing::warn!(
                        target: super::MODEL_REJECTION_TARGET,
                        route = "responses",
                        reason,
                        status = status.as_u16(),
                        "gateway model request rejected"
                    );
                    rejection_logged = true;
                }
            };
            let mut sender = Some(sender);
            loop {
                let chunk = tokio::select! {
                    biased;
                    _ = async { if let Some(sender) = &sender { sender.closed().await } else { std::future::pending::<()>().await } } => {
                        sender = None;
                        global_permit.take();
                        continue;
                    }
                    _ = liveness.tick() => {
                        if sender.is_some() && (expires_at <= super::now() || !store.key_live(&key)) {
                            sender = None;
                            global_permit.take();
                        }
                        continue;
                    }
                    chunk = stream.next() => chunk,
                };
                let Some(chunk) = chunk else { break; };
                let bytes = match chunk {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        log_rejection("upstream_stream_interrupted");
                        if !terminal_seen {
                            let _ = record_stream_failure(
                                &store,
                                &user,
                                link_generation,
                                transport_diagnostic(&error),
                                None,
                            )
                            .await;
                            terminal_seen = true;
                        }
                        if let Some(sender) = sender.take() {
                            let _ = sender
                                .send(Err(std::io::Error::other("model stream interrupted")))
                                .await;
                        }
                        break;
                    }
                };
                let events = match tap.push(&bytes) {
                    Ok(events) => events,
                    Err(_) => {
                        log_rejection("upstream_event_too_large");
                        if !terminal_seen {
                            let _ = record_stream_failure(
                                &store,
                                &user,
                                link_generation,
                                LlmCallDiagnostic::of(LlmErrorCode::UpstreamUnavailable),
                                None,
                            )
                            .await;
                            terminal_seen = true;
                        }
                        if let Some(sender) = sender.take() {
                            let _ = sender
                                .send(Err(std::io::Error::other(
                                    "model event exceeds gateway bounds",
                                )))
                                .await;
                        }
                        break;
                    }
                };
                for event in events {
                    let sse_error = extract_sse_error(&event);
                    if sse_error.is_some() {
                        log_rejection("upstream_failed_event");
                    }
                    let incomplete = event.get("type").and_then(Value::as_str)
                        == Some("response.incomplete");
                    if incomplete {
                        log_rejection("upstream_incomplete_event");
                    }
                    let completed = completion(&event);
                    if completed.is_err() {
                        log_rejection("upstream_usage_malformed");
                        if !terminal_seen {
                            let _ = record_stream_failure(
                                &store,
                                &user,
                                link_generation,
                                LlmCallDiagnostic::of(LlmErrorCode::UpstreamUnavailable),
                                None,
                            )
                            .await;
                        }
                        if let Some(sender) = sender.take() {
                            let _ = sender
                                .send(Err(std::io::Error::other("model usage event is malformed")))
                                .await;
                        }
                        return;
                    }
                    if let Some((diagnostic, resets_at)) = sse_error
                        && (!failure_event_seen
                            || (failure_event_unknown && diagnostic.code != LlmErrorCode::Unknown))
                    {
                        let reset = (diagnostic.code == LlmErrorCode::QuotaExceeded)
                            .then_some(resets_at);
                        if !record_stream_failure(
                            &store,
                            &user,
                            link_generation,
                            diagnostic,
                            reset,
                        )
                        .await
                        {
                            return;
                        }
                        terminal_seen = true;
                        failure_event_seen = true;
                        failure_event_unknown = diagnostic.code == LlmErrorCode::Unknown;
                    }
                    if incomplete && !failure_event_seen {
                        if !record_stream_failure(
                            &store,
                            &user,
                            link_generation,
                            LlmCallDiagnostic::of(LlmErrorCode::UpstreamUnavailable),
                            None,
                        )
                        .await
                        {
                            return;
                        }
                        terminal_seen = true;
                    }
                    if let Ok(Some((id, usage))) = completed
                        && !metered.contains(&id)
                    {
                        if metered.len() >= 256 || store.meter(&user, &key, &id, usage, link_generation).await.is_err() {
                            log_rejection("usage_accounting_failed");
                            if let Some(sender) = sender.take() {
                                let _ = sender.send(Err(std::io::Error::other("model usage persistence failed"))).await;
                            }
                            return;
                        }
                        metered.insert(id);
                        terminal_seen = true;
                    }
                }
                if let Some(channel) = sender.as_ref() {
                    tokio::select! {
                        _ = channel.send(Ok(bytes)) => {}
                        _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {
                            sender = None;
                            global_permit.take();
                        }
                    }
                }
            }
            if !terminal_seen {
                log_rejection("upstream_stream_without_terminal");
                let _ = record_stream_failure(
                    &store,
                    &user,
                    link_generation,
                    LlmCallDiagnostic::of(LlmErrorCode::UpstreamUnavailable),
                    None,
                )
                .await;
            }
        });
        let stream = futures::stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|item| (item, receiver))
        });
        let mut response = (status, output_headers, Body::from_stream(stream)).into_response();
        response.headers_mut().insert(
            "content-type",
            HeaderValue::from_static("text/event-stream"),
        );
        Ok(response)
    }

    async fn capture_limits(
        &self,
        user: &UserId,
        link_generation: u32,
        headers: &HeaderMap,
    ) -> Result<(), Error> {
        let observed_at = contracts::time::Timestamp::now();
        let limits: BTreeMap<String, String> = headers
            .iter()
            .filter(|(n, _)| {
                n.as_str().starts_with("x-codex-primary-")
                    || n.as_str().starts_with("x-codex-secondary-")
            })
            .filter_map(|(n, v)| v.to_str().ok().map(|v| (n.to_string(), v.to_owned())))
            .collect();
        if !limits.is_empty() {
            let mut tx = self.store.lock(user).await?;
            if !tx.record.active_link(link_generation) {
                return Ok(());
            }
            tx.record.observe_limits(limits, observed_at);
            tx.save()?;
        }
        Ok(())
    }
}

async fn record_stream_failure(
    store: &Arc<super::store::Store>,
    user: &UserId,
    link_generation: u32,
    diagnostic: LlmCallDiagnostic,
    resets_at: Option<Option<i64>>,
) -> bool {
    let Ok(mut tx) = store.lock(user).await else {
        return false;
    };
    if !tx.record.active_link(link_generation) {
        return true;
    }
    tx.record.last_call = Some(diagnostic_outcome(diagnostic));
    if let Some(reset) = resets_at {
        tx.record.observe_reset(reset);
    }
    tx.save().is_ok()
}

pub(super) async fn bounded_bytes(
    response: reqwest::Response,
    bound: usize,
) -> Result<Bytes, Error> {
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if bytes.len().saturating_add(chunk.len()) > bound {
            return Err(Error::Body);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(bytes))
}

#[derive(Default)]
pub(super) struct Tap {
    line: Vec<u8>,
    data: Vec<u8>,
}
impl Tap {
    pub(super) fn push(&mut self, bytes: &[u8]) -> Result<Vec<Value>, Error> {
        let mut events = Vec::new();
        for byte in bytes {
            if *byte != b'\n' {
                self.line.push(*byte);
            } else {
                if self.line.last() == Some(&b'\r') {
                    self.line.pop();
                }
                if self.line.is_empty() {
                    if !self.data.is_empty() {
                        if let Ok(value) = serde_json::from_slice(&self.data) {
                            events.push(value);
                        }
                        self.data.clear();
                    }
                } else if let Some(data) = self.line.strip_prefix(b"data:") {
                    if !self.data.is_empty() {
                        self.data.push(b'\n');
                    }
                    self.data
                        .extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
                }
                self.line.clear();
            }
            if self.line.len().saturating_add(self.data.len()) > 4 * 1024 * 1024 {
                return Err(Error::Body);
            }
        }
        Ok(events)
    }
}

pub(super) fn completion(event: &Value) -> Result<Option<(String, Usage)>, Error> {
    if event.get("type").and_then(Value::as_str) != Some("response.completed") {
        return Ok(None);
    }
    let response = event.get("response").ok_or(Error::Usage)?;
    let id = response
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= 256)
        .ok_or(Error::Usage)?;
    let usage = response.get("usage").ok_or(Error::Usage)?;
    let usage = Usage {
        input_tokens: usage
            .get("input_tokens")
            .and_then(Value::as_u64)
            .ok_or(Error::Usage)?,
        cached_input_tokens: match usage.pointer("/input_tokens_details/cached_tokens") {
            None => 0,
            Some(value) => value.as_u64().ok_or(Error::Usage)?,
        },
        output_tokens: usage
            .get("output_tokens")
            .and_then(Value::as_u64)
            .ok_or(Error::Usage)?,
        requests: Some(1),
    };
    usage
        .checked_add(Usage::default())
        .map_err(|_| Error::Usage)?;
    Ok(Some((id.into(), usage)))
}

//! A personal key replaces the active link only after a bounded catalog check.

use super::{Error, Gateway, now, proxy::bounded_bytes};
use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
};
use contracts::{gateway::Sub2ApiKey, ids::UserId};
use serde_json::Value;
use std::{sync::Arc, time::Duration};

pub(super) fn actor(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    request.header("x-openai-actor-authorization", "local-image-extension")
}

pub(super) async fn connect(
    State(g): State<Arc<Gateway>>,
    Path(user): Path<String>,
    body: Result<Json<Sub2ApiKey>, JsonRejection>,
) -> Result<StatusCode, Error> {
    let Json(command) = body.map_err(|_| Error::Body)?;
    if !command.valid() {
        return Err(Error::Body);
    }
    let user = UserId(user);
    let initial = g.store.lock(&user).await?.record.link_generation;
    let key = command.api_key.expose();
    let request = g
        .upstream
        .client
        .get(format!("{}/models", g.upstream.sub2api))
        .bearer_auth(key)
        .timeout(Duration::from_secs(10));
    let response = actor(request).send().await?;
    if matches!(
        response.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ) {
        return Err(Error::Body);
    }
    if !response.status().is_success() {
        return Err(Error::Link);
    }
    let catalog: Value = serde_json::from_slice(&bounded_bytes(response, 4 * 1024 * 1024).await?)
        .map_err(|_| Error::Link)?;
    if !["data", "models"].iter().any(|name| {
        catalog[*name]
            .as_array()
            .is_some_and(|models| !models.is_empty())
    }) {
        return Err(Error::Link);
    }
    let mut tx = g.store.lock(&user).await?;
    if tx.record.link_generation != initial {
        return Err(Error::Busy);
    }
    if tx.record.reason.is_none()
        && tx.record.link_attempt.is_none()
        && tx
            .record
            .sub2api
            .as_ref()
            .is_some_and(|saved| crate::secrets::secrets_equal(saved.expose(), key))
    {
        return Ok(StatusCode::NO_CONTENT);
    }
    if let Some(attempt) = g.links.lock().await.remove(&user)
        && let Some(task) = attempt.task
    {
        task.abort();
    }
    g.store.retire_active_keys(&mut tx.record)?;
    tx.record.replace_link()?;
    tx.record.generation = tx.record.generation.checked_add(1).ok_or(Error::Usage)?;
    tx.record.bundle = None;
    tx.record.sub2api = Some(key.into());
    tx.record.link_attempt = None;
    tx.record.challenge = None;
    tx.record.reason = None;
    tx.record.inflight = false;
    tx.record.linked_at = Some(now());
    tx.outcome("link", "committed", Some(200), None, None);
    tx.save()?;
    tx.finish_refresh()?;
    Ok(StatusCode::NO_CONTENT)
}

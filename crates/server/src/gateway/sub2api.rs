//! A personal key replaces the active link only after a bounded catalog check.

use super::{Error, Gateway, proxy::bounded_bytes};
use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
};
use contracts::{gateway::Sub2ApiKey, ids::UserId};
use serde_json::Value;
use std::{sync::Arc, time::Duration};

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Endpoint {
    pub base_url: String,
    pub headers: Vec<contracts::gateway::ProviderHeader>,
}

impl Endpoint {
    pub fn apply(&self, mut request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        for header in &self.headers {
            request = request.header(&header.name, header.value.expose());
        }
        request
    }
}

impl super::Upstream {
    // Recheck stored destinations on every call so policy changes take effect after restart.
    pub(super) fn endpoint(&self, saved: Option<&Endpoint>) -> Result<Endpoint, Error> {
        let endpoint = saved.cloned().unwrap_or_else(|| Endpoint {
            base_url: self.sub2api.clone(),
            headers: vec![contracts::gateway::ProviderHeader {
                name: "x-openai-actor-authorization".into(),
                value: contracts::job::access::Secret::new("local-image-extension"),
            }],
        });
        if !self.manual_endpoints.contains(&endpoint.base_url) {
            return Err(Error::Body);
        }
        Ok(endpoint)
    }
}

// Compare validated keys directly, including their lengths, without a password digest.
fn same_key(saved: &str, submitted: &str) -> bool {
    use subtle::ConstantTimeEq;
    fn padded(key: &str) -> Option<[u8; 513]> {
        let mut bytes = [0; 513];
        *bytes.get_mut(key.len())? = 1;
        bytes[..key.len()].copy_from_slice(key.as_bytes());
        Some(bytes)
    }
    match (padded(saved), padded(submitted)) {
        (Some(a), Some(b)) => a.ct_eq(&b).into(),
        _ => false,
    }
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
    connect_validated(g, UserId(user), command).await
}

pub(super) async fn connect_validated(
    g: Arc<Gateway>,
    user: UserId,
    command: Sub2ApiKey,
) -> Result<StatusCode, Error> {
    if g.store.lock(&user).await?.record.link_generation != command.link_generation {
        return Err(Error::LinkChanged);
    }
    let selected = command.base_url.map(|base_url| Endpoint {
        base_url,
        headers: command.headers.unwrap_or_default(),
    });
    let endpoint = g.upstream.endpoint(selected.as_ref())?;
    let key = command.api_key.expose();
    let request = g
        .upstream
        .client
        .get(format!("{}/models", endpoint.base_url))
        .bearer_auth(key)
        .timeout(Duration::from_secs(10));
    let response = endpoint.apply(request).send().await?;
    if matches!(
        response.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ) {
        return Err(Error::Body);
    }
    if !response.status().is_success() {
        return Err(Error::Link);
    }
    let catalog: Value = serde_json::from_slice(
        &bounded_bytes(response, 4 * 1024 * 1024)
            .await
            .map_err(|_| Error::Link)?,
    )
    .map_err(|_| Error::Link)?;
    if !["data", "models"].iter().any(|name| {
        catalog[*name].as_array().is_some_and(|models| {
            models.iter().any(|model| {
                ["id", "slug"].iter().any(|field| {
                    model[*field]
                        .as_str()
                        .is_some_and(|id| !id.trim().is_empty())
                })
            })
        })
    }) {
        return Err(Error::Link);
    }
    let mut tx = g.store.lock(&user).await?;
    if tx.record.link_generation != command.link_generation {
        return Err(Error::LinkChanged);
    }
    if tx.record.reason.is_none()
        && tx.record.link_attempt.is_none()
        && tx.record.manual_endpoint == selected
        && tx
            .record
            .sub2api
            .as_ref()
            .is_some_and(|saved| same_key(saved.expose(), key))
    {
        return Ok(StatusCode::NO_CONTENT);
    }
    if let Some(attempt) = g.links.lock().await.remove(&user)
        && let Some(task) = attempt.task
    {
        task.abort();
    }
    g.store.retire_active_keys(&mut tx.record)?;
    tx.record.bundle = None;
    tx.record.manual_endpoint = selected;
    tx.record.sub2api = Some(key.into());
    tx.commit_link(Some(200), None)?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::same_key;

    #[test]
    fn same_key_compares_exact_bytes_within_the_provider_limit() {
        let longest = "x".repeat(512);
        let oversized = "x".repeat(513);
        assert!(same_key(&longest, &longest));
        assert!(!same_key(&oversized, &oversized));
        assert!(!same_key("test", "text"));
        assert!(!same_key("test", "test\0"));
        assert!(!same_key("test\x01", "test"));
    }
}

//! Strict related-work targets, checked with GitHub's issue endpoint (which includes pull requests).

use std::time::Duration;

use contracts::agent::pr_context::{ExternalRelocationLocation, RelatedWork};
use contracts::api::tour::{RelatedWorkLink, RelatedWorkTargetKind};
use contracts::common::{RelatedWorkKind, RepoRef};
use reqwest::{Client, redirect};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;

use super::{oauth::endpoint, rest::is_valid_repo};
use crate::config::GithubConfig;

/// Parses only an entire canonical reference, never prose or an arbitrary URL.
pub fn target(item: &RelatedWork, current: &RepoRef) -> Option<RelatedWorkLink> {
    let reference = item.reference.trim();
    let inferred = if item.kind == RelatedWorkKind::LinkedIssue {
        RelatedWorkTargetKind::Issue
    } else {
        RelatedWorkTargetKind::PullRequest
    };
    let (repo, number, kind) = if let Some(path) = reference.strip_prefix("https://github.com/") {
        let parts: Vec<_> = path.split('/').collect();
        let [owner, name, kind, number] = parts.as_slice() else {
            return None;
        };
        let kind = match *kind {
            "pull" => RelatedWorkTargetKind::PullRequest,
            "issues" => RelatedWorkTargetKind::Issue,
            _ => return None,
        };
        (format!("{owner}/{name}"), *number, kind)
    } else {
        let (repo, number) = reference.split_once('#')?;
        (
            if repo.is_empty() {
                format!("{}/{}", current.owner, current.name)
            } else {
                repo.to_owned()
            },
            number,
            inferred,
        )
    };
    let (owner, name) = repo.split_once('/')?;
    if !is_valid_repo(&RepoRef {
        owner: owner.to_owned(),
        name: name.to_owned(),
    }) || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let number: u64 = number.parse().ok()?;
    if number == 0 || number > 9_007_199_254_740_991 {
        return None;
    }
    Some(RelatedWorkLink {
        reference: item.reference.clone(),
        repo,
        number,
        kind,
        verified: false,
    })
}

#[derive(Deserialize)]
struct Issue {
    number: u64,
    pull_request: Option<serde_json::Value>,
}

/// Checks at most 20 validated targets; unavailable/denied resources remain explicitly unverified.
pub async fn verify(config: &GithubConfig, token: &SecretString, links: &mut [RelatedWorkLink]) {
    let Ok(client) = Client::builder()
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
    else {
        return;
    };
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        for link in links.iter_mut().take(20) {
            let response = client
                .get(endpoint(
                    &config.api_url,
                    &format!("repos/{}/issues/{}", link.repo, link.number),
                ))
                .bearer_auth(token.expose_secret())
                .header("Accept", "application/vnd.github+json")
                .header("User-Agent", "diffpilot")
                .header("X-GitHub-Api-Version", "2022-11-28")
                .send()
                .await;
            let Ok(response) = response else {
                continue;
            };
            if response.status() != reqwest::StatusCode::OK {
                continue;
            }
            let Ok(issue) = response.json::<Issue>().await else {
                continue;
            };
            if issue.number != link.number {
                continue;
            }
            link.kind = if issue.pull_request.is_some() {
                RelatedWorkTargetKind::PullRequest
            } else {
                RelatedWorkTargetKind::Issue
            };
            link.verified = true;
        }
    })
    .await;
}

/// Checks that a public external relocation line exists at a pinned GitHub commit. No credentials or redirects.
pub async fn verify_public_lines(
    config: &GithubConfig,
    locations: Vec<ExternalRelocationLocation>,
) -> std::collections::HashSet<ExternalRelocationLocation> {
    use futures::{StreamExt, stream};

    let Ok(client) = Client::builder()
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
    else {
        return Default::default();
    };
    stream::iter(locations.into_iter().take(12))
        .map(|location| async {
            public_line(&client, config, &location)
                .await
                .then_some(location)
        })
        .buffer_unordered(4)
        .filter_map(std::future::ready)
        .collect()
        .await
}

async fn public_line(
    client: &Client,
    config: &GithubConfig,
    location: &ExternalRelocationLocation,
) -> bool {
    if !is_valid_repo(&location.repo)
        || location.revision.0.len() != 40
        || !location
            .revision
            .0
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
        || location.line == 0
        || location.file.len() > 1024
        || location.file.split('/').any(|part| {
            part.is_empty()
                || matches!(part, "." | "..")
                || part.chars().any(|ch| ch == '\\' || ch.is_control())
        })
    {
        return false;
    }
    let (parent, _) = location
        .file
        .rsplit_once('/')
        .unwrap_or(("", location.file.as_str()));
    // The file endpoint follows in-repository symlinks. Its parent listing identifies the actual entry type.
    let Some(directory) = public_contents(
        client,
        config,
        location,
        parent,
        "application/vnd.github+json",
    )
    .await
    else {
        return false;
    };
    let Some(entries) = bounded_contents(directory)
        .await
        .and_then(|body| serde_json::from_slice::<Vec<ContentsEntry>>(&body).ok())
    else {
        return false;
    };
    if !entries.iter().any(|entry| {
        entry.path == location.file
            && entry.kind == "file"
            && entry.submodule_git_url.is_none()
            && entry
                .html_url
                .as_deref()
                .is_some_and(|url| public_blob_url(url, location))
    }) {
        return false;
    }
    let Some(response) = public_contents(
        client,
        config,
        location,
        &location.file,
        "application/vnd.github.raw+json",
    )
    .await
    else {
        return false;
    };
    let raw = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|kind| {
            kind.starts_with("application/vnd.github.raw")
                || kind.starts_with("application/octet-stream")
                || kind.starts_with("text/plain")
        });
    raw && bounded_contents(response).await.is_some_and(|contents| {
        std::str::from_utf8(&contents).is_ok_and(|text| {
            !text.contains('\0') && text.lines().count() >= location.line as usize
        })
    })
}

fn public_blob_url(raw: &str, location: &ExternalRelocationLocation) -> bool {
    let Some(url) = super::threads::github_web_url(raw) else {
        return false;
    };
    let Some(path) = url.strip_prefix("https://github.com/") else {
        return false;
    };
    let mut parts = path.splitn(5, '/');
    parts
        .next()
        .is_some_and(|owner| owner.eq_ignore_ascii_case(&location.repo.owner))
        && parts
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case(&location.repo.name))
        && parts.next() == Some("blob")
        && parts
            .next()
            .is_some_and(|revision| revision.eq_ignore_ascii_case(&location.revision.0))
        && parts.next().is_some_and(|file| !file.is_empty())
}

#[derive(Deserialize)]
struct ContentsEntry {
    path: String,
    #[serde(rename = "type")]
    kind: String,
    submodule_git_url: Option<String>,
    html_url: Option<String>,
}

async fn public_contents(
    client: &Client,
    config: &GithubConfig,
    location: &ExternalRelocationLocation,
    path: &str,
    accept: &str,
) -> Option<reqwest::Response> {
    let mut url = endpoint(
        &config.api_url,
        &format!(
            "repos/{}/{}/contents",
            location.repo.owner.to_ascii_lowercase(),
            location.repo.name.to_ascii_lowercase()
        ),
    );
    if !path.is_empty() {
        url.path_segments_mut().ok()?.extend(path.split('/'));
    }
    url.query_pairs_mut()
        .append_pair("ref", &location.revision.0.to_ascii_lowercase());
    let response = client
        .get(url)
        .header("Accept", accept)
        .header("User-Agent", "diffpilot")
        .send()
        .await
        .ok()?;
    (response.status() == reqwest::StatusCode::OK).then_some(response)
}

async fn bounded_contents(mut response: reqwest::Response) -> Option<Vec<u8>> {
    const MAX_BYTES: usize = 1024 * 1024;
    let mut contents = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if contents.len().saturating_add(chunk.len()) > MAX_BYTES {
            return None;
        }
        contents.extend_from_slice(&chunk);
    }
    Some(contents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::graphql::tests::github_config;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    fn item(reference: &str) -> RelatedWork {
        RelatedWork {
            reference: reference.to_owned(),
            kind: RelatedWorkKind::StackedPr,
            overlap: String::new(),
        }
    }
    fn repo() -> RepoRef {
        RepoRef {
            owner: "acme".to_owned(),
            name: "node".to_owned(),
        }
    }

    #[test]
    fn links_accept_only_structured_github_references() {
        for reference in [
            "acme/node#42",
            "#42",
            "https://github.com/acme/node/pull/42",
            "https://github.com/acme/node/issues/42",
        ] {
            let parsed = target(&item(reference), &repo()).unwrap();
            assert_eq!(parsed.repo, "acme/node");
            assert_eq!(parsed.number, 42);
            assert!(!parsed.verified);
        }
        for reference in [
            "https://evil.test/acme/node/pull/42",
            "javascript:alert(1)",
            "acme/../node#42",
            "acme/node#0",
            "acme/node#9007199254740992",
            "see acme/node#42",
            "https://github.com/acme/node/pull/42?x=y",
        ] {
            assert!(target(&item(reference), &repo()).is_none(), "{reference}");
        }
    }

    #[tokio::test]
    async fn github_confirms_kind_and_denial_stays_unverified() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/repos/acme/node/issues/42"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"number":42})),
            )
            .mount(&server)
            .await;
        let mut links = [
            target(&item("acme/node#42"), &repo()).unwrap(),
            target(&item("acme/node#43"), &repo()).unwrap(),
        ];
        verify(
            &github_config(&server),
            &SecretString::from("test-token"),
            &mut links,
        )
        .await;
        assert!(links[0].verified);
        assert_eq!(links[0].kind, RelatedWorkTargetKind::Issue);
        assert!(!links[1].verified);
    }
    #[tokio::test]
    async fn verify_public_lines_accepts_only_existing_lines_at_a_full_commit() {
        use contracts::ids::CommitSha;
        use wiremock::matchers::{header, query_param};

        let server = MockServer::start().await;
        let revision = "8".repeat(40);
        Mock::given(method("GET"))
            .and(path("/api/repos/acme/node/contents/src"))
            .and(query_param("ref", revision.as_str()))
            .and(header("accept", "application/vnd.github+json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"path": "src/policy.rs", "type": "file", "html_url": format!("https://github.com/acme/node/blob/{revision}/src/policy.rs")},
                {"path": "src/alias.rs", "type": "symlink"},
                {"path": "src/internal.rs", "type": "file", "html_url": format!("https://git.example.test/acme/node/blob/{revision}/src/internal.rs")},
            ])))
            .expect(4)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/repos/acme/node/contents/src/alias.rs"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("first\nsecond\n", "text/plain"))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/repos/acme/node/contents/src/policy.rs"))
            .and(query_param("ref", revision.as_str()))
            .and(header("accept", "application/vnd.github.raw+json"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("first\nsecond\n", "text/plain"))
            .expect(2)
            .mount(&server)
            .await;
        let valid = ExternalRelocationLocation {
            repo: repo(),
            revision: CommitSha(revision),
            file: "src/policy.rs".to_owned(),
            line: 2,
        };
        let beyond_end = ExternalRelocationLocation {
            line: 3,
            ..valid.clone()
        };
        let traversal = ExternalRelocationLocation {
            file: "../policy.rs".to_owned(),
            ..valid.clone()
        };
        let symlink = ExternalRelocationLocation {
            file: "src/alias.rs".to_owned(),
            ..valid.clone()
        };
        let enterprise = ExternalRelocationLocation {
            file: "src/internal.rs".to_owned(),
            ..valid.clone()
        };
        let unpinned = ExternalRelocationLocation {
            revision: CommitSha("main".to_owned()),
            ..valid.clone()
        };
        let verified = verify_public_lines(
            &github_config(&server),
            vec![
                valid.clone(),
                beyond_end,
                traversal,
                symlink,
                enterprise,
                unpinned,
            ],
        )
        .await;
        assert_eq!(verified, [valid].into_iter().collect());
    }
}

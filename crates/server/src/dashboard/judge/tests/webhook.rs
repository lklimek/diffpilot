mod paid_visibility;

use std::sync::Mutex;

use axum::{Json, Router, extract::State, http::HeaderMap, routing::post};
use db::repo::github::{ChangeKind, Effect, NewDelivery, Repository, WebhookChange};
use tokio::time::Instant;

use super::*;
use crate::auth::{lock_user, store_sign_in_tokens};
use crate::github::oauth::TokenGrant;
use crate::webhooks::dispatch::Dispatcher;

#[derive(Default)]
struct ScanOverlap {
    resume_search: tokio::sync::Notify,
    click_read: tokio::sync::Notify,
    return_click: tokio::sync::Notify,
    next_history_page: tokio::sync::Notify,
}

#[derive(Clone)]
struct Github {
    queries: Arc<Mutex<Vec<String>>>,
    overlap: Arc<ScanOverlap>,
    private_mode: Arc<Mutex<Option<&'static str>>>,
    reviewer: &'static str,
    cost: u32,
    remaining: u32,
    throttle_once: Arc<Mutex<Option<Timestamp>>>,
    review_page_cost: Arc<Mutex<Option<u32>>>,
}

async fn search(
    State(github): State<Github>,
    axum::extract::Query(query): axum::extract::Query<std::collections::BTreeMap<String, String>>,
) -> (StatusCode, Json<Value>) {
    if !matches!(
        *github.private_mode.lock().unwrap(),
        Some("scan_overlap" | "changed_scan" | "first_binding_scan" | "failed_binding_scan")
    ) {
        return (StatusCode::NOT_FOUND, Json(Value::Null));
    }
    let mut items = Vec::new();
    if query["q"].contains("is:pr is:open") && query["q"].contains("author:") {
        if *github.private_mode.lock().unwrap() == Some("first_binding_scan") {
            github.overlap.next_history_page.notify_one();
        }
        github.overlap.resume_search.notified().await;
        for n in [201, 202] {
            items.push(json!({"number":n,"node_id":format!("PR_{n}"),"title":"Fixture","repository_url":"https://api.github.test/repos/acme/wallet-ui",
                "html_url":format!("https://github.test/acme/wallet-ui/pull/{n}"),"created_at":now(),"updated_at":now()}));
        }
    }
    (
        StatusCode::OK,
        Json(json!({"total_count":items.len(),"incomplete_results":false,"items":items})),
    )
}

fn graphql(body: Value) -> (HeaderMap, Json<Value>) {
    (HeaderMap::new(), Json(body))
}

async fn answer(State(github): State<Github>, Json(body): Json<Value>) -> (HeaderMap, Json<Value>) {
    let document = body["query"].as_str().unwrap();
    github.queries.lock().unwrap().push(document.to_owned());
    let mut headers = HeaderMap::new();
    let scenario = *github.private_mode.lock().unwrap();
    if document.contains("reviews(last: 1)") {
        match scenario {
            Some("watch_private") => {
                return graphql(json!({"data":{"a0":{"nameWithOwner":"acme/wallet-ui",
                "fullDatabaseId":99,"databaseId":99,"visibility":"PRIVATE","isPrivate":true,"pullRequest":null}}}));
            }
            Some("watch_denied") => {
                return graphql(
                    json!({"data":{"a0":null},"errors":[{"type":"NOT_FOUND","path":["a0"]}]}),
                );
            }
            _ => {}
        }
    }
    if document.contains("isPrivate issue(number:") && scenario == Some("issue_closed") {
        return graphql(
            json!({"data":{"a0":{"nameWithOwner":"acme/wallet-ui","fullDatabaseId":42,
            "isPrivate":true,"visibility":"PRIVATE","issue":{"id":"I_1","number":1,"state":"CLOSED","author":null}}},
            "errors":[{"type":"INTERNAL","path":["a0","issue","author"]}]}),
        );
    }
    if document.contains("isPrivate issue(number:")
        && matches!(scenario, Some("issue_absent" | "issue_partial"))
    {
        let kind = if scenario == Some("issue_absent") {
            "NOT_FOUND"
        } else {
            "INTERNAL"
        };
        return graphql(
            json!({"data":{"a0":{"nameWithOwner":"acme/wallet-ui","fullDatabaseId":42,
            "isPrivate":true,"visibility":"PRIVATE","issue":null}},
            "errors":[{"type":kind,"path":["a0","issue"]}]}),
        );
    }
    let scenario = if let Some(mode) = scenario.and_then(|m| m.strip_prefix("late_observer_")) {
        github.overlap.click_read.notify_one();
        github.overlap.return_click.notified().await;
        Some(mode)
    } else {
        scenario
    };
    if let Some(mode) = scenario.filter(|s| s.starts_with("history_")) {
        let q16 = document.contains("UPDATED_AT");
        let suspend = q16 && (mode == "history_terminal" || mode.starts_with("history_repo_"));
        if suspend && document.contains("next-history") {
            github.overlap.next_history_page.notify_one();
            std::future::pending::<()>().await;
        }
        let mut pr = json!({"number":202, "state": if q16 {"MERGED"} else {"CLOSED"}, "createdAt":now(), "updatedAt":now(), "closedAt":now(), "mergedAt":q16.then(now), "author":{"login":"alice"}});
        if !q16 && !document.contains("number state") {
            pr.as_object_mut().unwrap().remove("number");
        }
        let mut repository = json!({"nameWithOwner":"acme/wallet-ui", "fullDatabaseId":42, "visibility":"PRIVATE", "isPrivate":true});
        for field in ["nameWithOwner", "fullDatabaseId", "visibility", "isPrivate"] {
            if !document.contains(field) {
                repository.as_object_mut().unwrap().remove(field);
            }
        }
        if mode == "history_partial_internal" {
            repository["id"] = json!("node42");
            repository["fullDatabaseId"] = Value::Null;
            repository["visibility"] = json!("INTERNAL");
            repository["isPrivate"] = json!(false);
            return graphql(json!({"data":{"a0":repository}}));
        }
        if mode == "history_unbound" {
            pr["number"] = json!(201);
        }
        let q2 = document.contains("fragment Pull on PullRequest");
        let mut path = if q16 {
            vec![json!("a0"), json!("pullRequests"), json!("nodes"), json!(0)]
        } else {
            vec![json!("a0"), json!("pullRequest")]
        };
        let errors = match mode {
            "history_partial" | "history_child" => {
                let field = if mode == "history_partial" {
                    "state"
                } else if q16 || q2 {
                    "author"
                } else {
                    "r0"
                };
                if mode == "history_child" {
                    pr[field] = Value::Null;
                }
                path.push(json!(field));
                vec![json!({"type":"FORBIDDEN", "path":path})]
            }
            mode if mode.starts_with("history_repo_") => {
                pr["state"] = json!("OPEN");
                pr["author"] = Value::Null;
                let mut errors = vec![
                    json!({"type":"FORBIDDEN", "path":["a0","pullRequests","nodes",0,"author"]}),
                ];
                match mode {
                    "history_repo_rename" => repository["nameWithOwner"] = json!("acme/new-wallet"),
                    "history_repo_visibility" => {
                        repository["visibility"] = json!("INTERNAL");
                        repository["isPrivate"] = json!(false);
                    }
                    "history_repo_unchanged" => {}
                    _ => repository["fullDatabaseId"] = json!(72),
                }
                if let Some(field) = mode.strip_prefix("history_repo_error_") {
                    errors.push(json!({"type":"FORBIDDEN", "path":["a0",field]}));
                }
                errors
            }
            mode if mode.starts_with("history_missing_") => {
                pr = Value::Null;
                if mode != "history_missing_same" {
                    repository["fullDatabaseId"] = json!(72);
                }
                let mut errors = Vec::new();
                if mode != "history_missing_clean" {
                    errors.push(json!({"type":"NOT_FOUND","path":["a0","pullRequest"]}));
                }
                if mode == "history_missing_parent_error" {
                    repository["fullDatabaseId"] = Value::Null;
                    errors.push(json!({"type":"FORBIDDEN","path":["a0","fullDatabaseId"]}));
                }
                errors
            }
            "history_identity" => {
                let path = if q2 {
                    json!(["a0", "pullRequest", "baseRepository", "fullDatabaseId"])
                } else {
                    json!(["a0", "fullDatabaseId"])
                };
                vec![json!({"type":"FORBIDDEN", "path":path})]
            }
            _ => Vec::new(),
        };
        if q2 {
            pr["number"] = json!(202);
            pr["id"] = json!("PR_202");
            pr["baseRepository"] = repository.clone();
            repository = json!({});
        }
        if q16 {
            repository["pullRequests"] = json!({"nodes":[pr],"pageInfo":{"hasNextPage":suspend,"endCursor":suspend.then_some("next-history")}});
        } else {
            repository["pullRequest"] = pr;
        }
        return graphql(json!({"data":{"a0":repository},"errors":errors}));
    }
    if scenario == Some("changed_scan") && document.contains("pullRequests(states: OPEN") {
        std::future::pending::<()>().await;
    }
    if scenario == Some("failed_binding_scan") && document.contains("pullRequests(states: OPEN") {
        github.overlap.return_click.notified().await;
        return graphql(
            json!({"data":null,"errors":[{"type":"RATE_LIMITED","message":"fixture scan failed"}]}),
        );
    }
    if scenario == Some("owner_rename") {
        if document.contains("repositoryOwner(login:") {
            let owner_row = |name, id, visibility, pulls| {
                let mut row = json!({"nameWithOwner":name,"pushedAt":null,
                    "pullRequests":{"totalCount":pulls},"issues":{"totalCount":0}});
                for (field, value) in [
                    ("fullDatabaseId", json!(id)),
                    ("isPrivate", json!(visibility == "PRIVATE")),
                    ("visibility", json!(visibility)),
                ] {
                    if document.contains(field) {
                        row[field] = value;
                    }
                }
                row
            };
            let mut inactive = owner_row("acme/inactive", 83, "PUBLIC", 0);
            inactive["pushedAt"] = json!("2020-01-01T00:00:00Z");
            return graphql(json!({"data":{"a0":{"repositories":{
                "pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[
                    owner_row("acme/renamed-wallet",42,"PRIVATE",1),owner_row("acme/inconclusive",77,"PRIVATE",0),inactive]}}},
                "errors":[{"type":"FORBIDDEN","path":["a0","repositories","nodes",1,"fullDatabaseId"]}]}));
        }
        return graphql(
            json!({"data":{},"errors":[{"path":["a0"],"message":"temporary failure"}]}),
        );
    }
    if scenario == Some("q16_rename") && document.contains("UPDATED_AT") {
        let mut repository = json!({"nameWithOwner":"acme/renamed-wallet","pullRequests":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}});
        for (field, val) in [
            ("fullDatabaseId", json!(42)),
            ("isPrivate", json!(true)),
            ("visibility", json!("PRIVATE")),
        ] {
            if document.contains(field) {
                repository[field] = val;
            }
        }
        return graphql(json!({"data":{"a0":repository}}));
    }
    if matches!(scenario, Some("split_closed" | "split_material"))
        && document.contains("pullRequest(number: 202)")
    {
        if document.contains("pullRequest(number: 201)") {
            return graphql(json!({"data":null,"errors":[{"message":"fixture split"}]}));
        }
        std::future::pending::<()>().await;
    }

    if let Some(reset) = github.throttle_once.lock().unwrap().take() {
        headers.insert(
            "x-ratelimit-reset",
            reset.as_second().to_string().parse().unwrap(),
        );
        return (
            headers,
            Json(
                json!({"data": null, "errors": [{"type": "RATE_LIMITED", "message": "fixture limit"}]}),
            ),
        );
    }
    if document.contains("entries(first: 100, after:") && scenario == Some("mixed_denied_page") {
        return graphql(
            json!({"data":{"a0":{"pullRequest":null}},"errors":[{"type":"FORBIDDEN","path":["a0","pullRequest"]}]}),
        );
    }
    if document.contains("entries(first: 100, after:") && scenario == Some("mixed_page") {
        return graphql(
            json!({"data":null,"errors":[{"type":"RATE_LIMITED","message":"fixture stack limit"}]}),
        );
    }
    if scenario == Some("later_rate") && document.contains("pullRequest(number: 211)") {
        return graphql(json!({"data":null,"errors":[{"type":"RATE_LIMITED"}]}));
    }
    if !document.contains("a0: repository") {
        let cost = *github.review_page_cost.lock().unwrap();
        if let Some(cost) = cost {
            return (
                headers,
                Json(review_answer(document, &body["variables"], cost)),
            );
        }
        return graphql(json!({"errors": [{"type": "NOT_FOUND", "message": "no review fixture"}]}));
    }
    let mut data = json!({"rateLimit": {
        "cost": github.cost, "remaining": github.remaining, "resetAt": "2099-01-01T00:00:00Z"
    }});
    let fixtures: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../../../fixtures/dashboard/github/pull-requests.json"
    ))
    .unwrap();
    if matches!(scenario, Some("expire" | "expire_child")) {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(12)).await;
        tokio::time::resume();
    }
    let mode = scenario;
    if mode == Some("hold") {
        std::future::pending::<()>().await;
    }
    if mode == Some("split_timeout") {
        if document.contains("pullRequest(number: 201)")
            && document.contains("pullRequest(number: 210)")
        {
            return graphql(json!({"data":null,"errors":[{"message":"fixture split"}]}));
        }
        // The shared deadline expires during the second half, ahead of its own HTTP timeout.
        tokio::time::pause();
        tokio::time::advance(crate::github::work::HTTP_TIMEOUT / 2 + Duration::from_secs(1)).await;
        tokio::time::resume();
        if document.contains("pullRequest(number: 206)") {
            std::future::pending::<()>().await;
        }
    }
    if mode == Some("timeout") {
        tokio::time::pause();
        tokio::time::advance(crate::github::work::HTTP_TIMEOUT + Duration::from_secs(1)).await;
        tokio::time::resume();
        std::future::pending::<()>().await;
    }
    let mut errors = Vec::new();
    for (i, field) in document.split("repository(owner:").skip(1).enumerate() {
        let (lookup, rest) = field.split_once("(number: ").unwrap();
        let number = rest.split_once(')').unwrap().0.parse::<u32>().unwrap();
        let value = if lookup.ends_with("pullRequest") {
            if document.contains("reviewThreads { totalCount }") {
                data[format!("a{i}")] = json!({"pullRequest": {"state": "OPEN", "headRefOid": "a".repeat(40),
                    "updatedAt": "2026-11-18T08:55:00Z", "reviewThreads": {"totalCount": 0},
                    "comments": {"totalCount": 0}, "reviews": {"nodes": []}}});
                continue;
            }
            let mut pr = fixtures[0].clone();
            pr["number"] = json!(number);
            pr["id"] = json!(format!("PR_{number}"));
            pr["baseRepository"] = json!({"nameWithOwner": "acme/wallet-ui", "isPrivate": false, "fullDatabaseId":42, "visibility":"PUBLIC",
                "defaultBranchRef": {"name": "main"}, "viewerPermission": "WRITE"});
            pr["isDraft"] = json!(false);
            pr["isCrossRepository"] = json!(false);
            for field in ["assignees", "reviews", "comments", "reviewThreads"] {
                pr[field] = json!({"nodes": []});
            }
            pr["title"] = json!(format!("Changed pull request {number}"));
            pr["url"] = json!(format!("https://github.com/acme/wallet-ui/pull/{number}"));
            pr["author"] = json!({"__typename": "User", "login": "mira-k"});
            pr["reviewRequests"] = json!({"totalCount": 1, "nodes": [
                {"requestedReviewer": {"__typename": "User", "login": github.reviewer}}
            ]});
            if scenario == Some("public_closed") {
                pr["state"] = json!("CLOSED");
            }
            if let Some(mode) = scenario.filter(|m| *m != "public_closed") {
                if mode == "denied" || mode == "repo_denied" || (mode == "partial" && number == 202)
                {
                    data[format!("a{i}")] = if mode == "repo_denied" {
                        Value::Null
                    } else {
                        json!({"pullRequest":null})
                    };
                    continue;
                }
                if mode == "omitted" || (mode.starts_with("public_terminal_") && number == 202) {
                    continue;
                }
                if matches!(mode, "child" | "expire_child") {
                    errors.push(json!({"type":"FORBIDDEN", "path":[format!("a{i}"), "pullRequest","milestone"]}));
                }
                if mode == "unscoped" && number == 202 {
                    errors.push(json!({"type":"FORBIDDEN"}));
                }
                if mode == "wrong_number" && number == 202 {
                    pr["number"] = json!(999);
                }
                if mode == "partial_field" && number == 202 {
                    errors.push(json!({"type":"FORBIDDEN", "path":[format!("a{i}"), "pullRequest","milestone"]}));
                }
                pr["baseRepository"]["fullDatabaseId"] = json!(42);
                pr["baseRepository"]["visibility"] = json!("PRIVATE");
                pr["baseRepository"]["isPrivate"] = json!(true);
                if mode == "third_identity" {
                    pr["baseRepository"]["fullDatabaseId"] = json!(100);
                }
                if mode.starts_with("public_") || mode == "changed_public_catalogue" {
                    pr["baseRepository"]["visibility"] = json!("PUBLIC");
                    pr["baseRepository"]["isPrivate"] = json!(false);
                    if mode == "public_no_id" {
                        pr["baseRepository"]["fullDatabaseId"] = Value::Null;
                    }
                    if let Some(state) = mode.strip_prefix("public_terminal_") {
                        pr["state"] = json!(state);
                    }
                }
                if matches!(
                    mode,
                    "internal" | "internal_private_flag" | "internal_without_id"
                ) {
                    pr["baseRepository"]["visibility"] = json!("INTERNAL");
                    pr["baseRepository"]["isPrivate"] = json!(mode != "internal");
                    if mode == "internal_without_id" {
                        pr["baseRepository"]["fullDatabaseId"] = Value::Null;
                    }
                }
                if matches!(
                    mode,
                    "signed_internal" | "signed_internal_private_flag" | "signed_rename"
                ) {
                    pr["state"] = json!("CLOSED");
                    pr["baseRepository"]["nameWithOwner"] = json!("acme/renamed-wallet");
                    if mode != "signed_rename" {
                        pr["baseRepository"]["visibility"] = json!("INTERNAL");
                        pr["baseRepository"]["isPrivate"] =
                            json!(mode == "signed_internal_private_flag");
                    }
                }
                pr["author"] = json!({"__typename":"User","login":"alice"});
                pr["milestone"] = if matches!(
                    mode,
                    "catalogue" | "public_catalogue" | "changed_public_catalogue"
                ) {
                    json!({"title":"Spring","number":1,"state":"OPEN"})
                } else {
                    Value::Null
                };
                pr["reviewRequests"] = json!({"totalCount":0,"nodes":[]});
                if mode.starts_with("mixed_") {
                    if number == 203 {
                        data[format!("a{i}")] = json!({"pullRequest":null});
                        continue;
                    }
                    if (number == 201 && mode == "mixed_page")
                        || (number == 202 && mode == "mixed_denied_page")
                    {
                        pr["stackEntry"] = json!({"position":1,"stack":{"id":"stack","baseRefName":"main","size":2,
                            "entries":{"nodes":[],"pageInfo":{"hasNextPage":true,"endCursor":"cursor"}}}});
                    }
                    if number == 202 {
                        match mode {
                            "mixed_closed" => pr["state"] = json!("CLOSED"),
                            "mixed_identity" => pr["baseRepository"]["fullDatabaseId"] = json!(88),
                            "mixed_reuse" => pr["baseRepository"]["fullDatabaseId"] = json!(99),
                            "mixed_title" | "mixed_page" => {
                                pr["title"] = json!("A changed neutral title")
                            }
                            "mixed_partial" => {
                                pr["title"] = json!("Indeterminate alias");
                                errors.push(json!({"type":"FORBIDDEN", "path":[format!("a{i}"),"pullRequest","milestone"]}));
                            }
                            _ => {}
                        }
                    }
                }
                if mode == "renamed_grant" {
                    pr["baseRepository"]["nameWithOwner"] = json!("acme/renamed-wallet");
                }
                if number == 201 {
                    match mode {
                        mode if mode.starts_with("missing_") => {
                            let path = match mode {
                                "missing_body" => "/body",
                                "missing_labels" => "/labels/nodes",
                                "missing_branch" => "/baseRepository/defaultBranchRef",
                                "missing_decision" => "/reviewDecision",
                                "missing_rollup" => "/commits/nodes/0/commit/statusCheckRollup",
                                "missing_conclusion" => {
                                    "/commits/nodes/0/commit/statusCheckRollup/contexts/nodes/0/conclusion"
                                }
                                _ => unreachable!("unknown missing field: {mode}"),
                            };
                            let (parent, field) = path.rsplit_once('/').unwrap();
                            pr.pointer_mut(parent)
                                .unwrap()
                                .as_object_mut()
                                .unwrap()
                                .remove(field);
                        }
                        "empty_body" => pr["body"] = json!(""),
                        "null_decision" => pr["reviewDecision"] = Value::Null,
                        "split_closed" => pr["state"] = json!("CLOSED"),
                        "split_material" => pr["title"] = json!("A freshly observed title"),
                        _ => {}
                    }
                }
                if matches!(
                    mode,
                    "changed" | "changed_scan" | "failed_binding_scan" | "changed_public_catalogue"
                ) && number == 202
                {
                    pr["title"] = json!("Edited on GitHub");
                }
            }
            json!({"pullRequest": pr})
        } else {
            let repository = match scenario {
                Some("issue_missing_repo") => None,
                Some("issue_replaced_repo") => Some(72),
                _ => Some(42),
            };
            let visibility = if scenario == Some("internal") {
                "INTERNAL"
            } else {
                "PRIVATE"
            };
            let node = match scenario {
                Some("issue_missing_node") => None,
                Some("issue_replaced_node") => Some("I_replacement".to_owned()),
                _ => Some(format!("I_{number}")),
            };
            json!({"nameWithOwner":"acme/wallet-ui","fullDatabaseId":repository,"isPrivate":true,"visibility":visibility,
                "issue": {"id":node, "number": number, "state": "OPEN", "title": "Changed issue", "body": "new body",
                "author": {"login":"bob"}, "createdAt": "2026-11-01T00:00:00Z",
                "updatedAt": "2026-11-18T08:55:00Z", "labels": {"nodes": [{"name":"bug"}]},
                "assignees": {"nodes": []}, "comments": {"totalCount": 7},
                "milestone": null, "repository": {"isPrivate": true} }})
        };
        data[format!("a{i}")] = value;
    }
    if scenario == Some("scan_overlap") {
        github.overlap.click_read.notify_one();
        github.overlap.return_click.notified().await;
    }
    (headers, Json(json!({"data": data, "errors": errors})))
}

fn review_answer(document: &str, variables: &Value, cost: u32) -> Value {
    let mut repository = json!({"databaseId": 99, "isPrivate": false});
    let mut rate_cost = cost;
    if document.contains("databaseId isPrivate") {
        rate_cost -= 1;
        repository["pullRequest"] = json!({
            "title": "Watched", "body": "", "url": "https://github.com/acme/wallet-ui/pull/2",
            "state": "OPEN", "isDraft": false, "author": {"login": "bob"},
            "baseRefName": "main", "baseRefOid": "b".repeat(40), "headRefOid": "a".repeat(40),
            "reviewDecision": null,
        });
    } else {
        let name = if document.contains("reviewThreads(first:") {
            "reviewThreads"
        } else if document.contains("reviews(first:") {
            "reviews"
        } else {
            assert!(document.contains("comments(first:"));
            "comments"
        };
        let next = name == "reviewThreads" && variables["after"].is_null();
        repository["pullRequest"][name] = json!({
            "nodes": [], "pageInfo": {"hasNextPage": next, "endCursor": next.then_some("thread-page-2")}
        });
    }
    let mut data = json!({"repository": repository});
    if document.contains("rateLimit") {
        data["rateLimit"] = json!({
            "cost": rate_cost, "remaining": 4000, "resetAt": "2099-01-01T00:00:00Z"
        });
    }
    json!({"data": data})
}

async fn setup(reviewer: &'static str, cost: u32, remaining: u32) -> (Harness, Github) {
    setup_with_db(reviewer, cost, remaining, Db::in_memory().await.unwrap()).await
}

async fn setup_with_db(
    reviewer: &'static str,
    cost: u32,
    remaining: u32,
    db: Db,
) -> (Harness, Github) {
    let github = Github {
        queries: Arc::default(),
        overlap: Arc::default(),
        private_mode: Arc::default(),
        reviewer,
        cost,
        remaining,
        throttle_once: Arc::default(),
        review_page_cost: Arc::default(),
    };
    let app = Router::new()
        .route("/graphql", post(answer))
        .route("/search/issues", axum::routing::get(search))
        .with_state(github.clone());
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", socket.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let h = harness_with_db(&url, db).await;
    h.db()
        .dashboard()
        .save_settings(
            DEFAULT_TENANT,
            "u1",
            &DashboardSettings {
                enumerate_owners: vec!["acme".into()],
                memcan_extra_projects: vec!["wallet-ui".into()],
                ..DashboardSettings::default()
            },
            now(),
        )
        .await
        .unwrap();
    for user in ["u1", "u2"] {
        sign_in(&h, user).await;
    }
    (h, github)
}

pub(super) async fn sign_in(h: &Harness, user: &str) {
    let lock = lock_user(user).await;
    store_sign_in_tokens(
        &h.state,
        &lock,
        DEFAULT_TENANT,
        &TokenGrant {
            access_token: format!("fake-{user}").into(),
            expires_in: 3600,
            refresh_token: format!("fake-refresh-{user}").into(),
            refresh_token_expires_in: 86400,
        },
        Timestamp::now(),
    )
    .await
    .unwrap();
}

// The Watch rate limit is process-wide per user and can outlive the fixture's database.
async fn rate_limited_watcher(h: &Harness) -> String {
    let user = Uuid::new_v4().to_string();
    add_user(h.db(), &user, "watcher", 33).await;
    sign_in(h, &user).await;
    user
}

async fn seed(h: &Harness, user: &str, snapshot: &Snapshot) -> RefreshId {
    let id = h.stored(user, snapshot).await;
    let updated = h
        .db()
        .dashboard()
        .finish_ranking(
            DEFAULT_TENANT,
            user,
            id,
            0,
            RankingState::Finished,
            JudgeCounts::default(),
            now(),
        )
        .await
        .unwrap();
    assert_eq!(updated, RankingUpdate::Applied);
    id
}

async fn read(h: &Harness, user: &str) -> Snapshot {
    h.db()
        .dashboard()
        .latest_snapshot(DEFAULT_TENANT, user)
        .await
        .unwrap()
        .unwrap()
        .1
}

fn signal(kind: ChangeKind, repository: RepoRef, number: Option<u32>) -> WebhookChange {
    WebhookChange {
        kind,
        repository: Repository {
            name: repository,
            id: None,
        },
        head_repository: None,
        head_sha: None,
        synchronize_at: None,
        synchronize_before: None,
        number,
        action: Some("edited".into()),
        installation_id: Some(42),
        candidate_login: None,
        base_repository: None,
    }
}

fn candidate(number: u32) -> WebhookChange {
    let mut change = signal(ChangeKind::PullRequest, repo("wallet-ui"), Some(number));
    change.action = Some("review_requested".into());
    change.candidate_login = Some("alice".into());
    change
}

async fn record(h: &Harness, at: Timestamp, change: &WebhookChange) -> Uuid {
    let id = Uuid::new_v4();
    let hash = id.simple().to_string().repeat(2);
    let github = h.db().github();
    github
        .record(
            &NewDelivery {
                id,
                hash: &hash,
                event: "pull_request",
                action: change.action.as_deref(),
                installation_id: Some(42),
                effect: Effect::Signal(&change.repository, std::slice::from_ref(change), None),
            },
            at,
        )
        .await
        .unwrap();
    id
}

async fn enqueue(h: &Harness, dispatcher: &mut Dispatcher, at: Instant, change: WebhookChange) {
    let wall = Timestamp::now();
    record(h, wall, &change).await;
    let github = h.db().github();
    let delivery = github
        .next_pending_excluding(wall, &dispatcher.in_flight())
        .await
        .unwrap()
        .unwrap();
    dispatcher.enqueue(&h.state, delivery, at).await.unwrap();
}

async fn intake_ready(h: &Harness, d: &mut Dispatcher, at: Instant, wall: Timestamp) -> usize {
    let github = h.db().github();
    let mut count = 0;
    while let Some(delivery) = github
        .next_pending_excluding(wall, &d.in_flight())
        .await
        .unwrap()
    {
        d.enqueue(&h.state, delivery, at).await.unwrap();
        count += 1;
    }
    count
}

async fn flush(h: &Harness, dispatcher: &mut Dispatcher, at: Instant) {
    dispatcher
        .flush(&h.state, at, Timestamp::now())
        .await
        .unwrap();
}

const WINDOW: Duration = Duration::from_secs(10);

#[tokio::test]
async fn pr_event_rereads_only_affected_users() {
    let (h, github) = setup("alice", 1, 4000).await;
    seed(&h, "u1", &snapshot(prs(1), vec![], vec![])).await;
    seed(
        &h,
        "u2",
        &snapshot(vec![pr(2, "Unrelated")], vec![], vec![]),
    )
    .await;
    let mut d = Dispatcher::default();
    let start = Instant::now();
    enqueue(
        &h,
        &mut d,
        start,
        signal(ChangeKind::PullRequest, repo("wallet-ui"), Some(1)),
    )
    .await;
    flush(&h, &mut d, start + WINDOW).await;
    assert_eq!(
        read(&h, "u1").await.pull_requests[0].facts.title,
        "Changed pull request 1"
    );
    assert_eq!(
        read(&h, "u2").await.pull_requests[0].facts.title,
        "Unrelated"
    );
    assert_eq!(github.queries.lock().unwrap().len(), 1);
}

async fn fork_check(owner: &str) -> usize {
    let (h, github) = setup("alice", 1, 4000).await;
    let mut snap = snapshot(prs(1), vec![], vec![]);
    snap.pull_requests[0].head_repository = Some(RepoRef {
        owner: "fork".into(),
        name: "wallet-ui".into(),
    });
    seed(&h, "u1", &snap).await;
    let mut foreign = snap.clone();
    foreign.pull_requests[0].facts.repo.owner = owner.into();
    foreign.pull_requests[0].head_repository = None;
    foreign.pull_requests[0].head_sha = "b".repeat(40);
    seed(&h, "u2", &foreign).await;
    let mut d = Dispatcher::default();
    let start = Instant::now();
    let mut check = signal(
        ChangeKind::Check,
        RepoRef {
            owner: owner.into(),
            name: "wallet-ui".into(),
        },
        None,
    );
    check.head_sha = Some("a".repeat(40));
    enqueue(&h, &mut d, start, check).await;
    flush(&h, &mut d, start + WINDOW).await;
    github.queries.lock().unwrap().len()
}

#[tokio::test]
async fn check_suite_on_fork_maps_by_repository_and_sha() {
    assert_eq!(fork_check("fork").await, 1);
}

#[tokio::test]
async fn same_sha_in_foreign_repo_matches_nothing() {
    assert_eq!(fork_check("unrelated").await, 0);
}

#[tokio::test]
async fn issue_event_rereads_issue() {
    let (h, _) = setup("alice", 1, 4000).await;
    seed(
        &h,
        "u1",
        &snapshot(vec![], vec![issue(1, "Old"), issue(2, "Unchanged")], vec![]),
    )
    .await;
    let mut d = Dispatcher::default();
    let start = Instant::now();
    enqueue(
        &h,
        &mut d,
        start,
        signal(ChangeKind::Issue, repo("wallet-ui"), Some(1)),
    )
    .await;
    flush(&h, &mut d, start + WINDOW).await;
    let stored = read(&h, "u1").await;
    assert_eq!(stored.issues[0].facts.title, "Changed issue");
    assert_eq!(stored.issues[0].comments, 7);
    assert_eq!(stored.issues[0].facts.relations, [Relation::Assigned]);
    assert_eq!(stored.issues[1].facts.title, "Unchanged");
    let fenced = denials(h.db(), "u1").await;
    assert!(fenced.contains("acme~wallet-ui~issue~1"));
    assert!(!fenced.contains("acme~wallet-ui~issue~2"));
}

#[tokio::test]
async fn edited_issue_event_renews_rejudge_without_overriding_concurrent_denials() {
    for marker in [
        None,
        Some("acme~wallet-ui~issue~1"),
        Some("github:42"),
        Some("github:sign-in"),
    ] {
        let (h, github) = setup("alice", 1, 4000).await;
        let snap = snapshot(vec![], vec![issue(1, "Previously judged")], vec![]);
        h.rank_all("u1", &snap).await;
        *github.private_mode.lock().unwrap() = Some("late_observer_granted");
        let mut dispatcher = Dispatcher::default();
        let start = Instant::now();
        enqueue(
            &h,
            &mut dispatcher,
            start,
            signal(ChangeKind::Issue, repo("wallet-ui"), Some(1)),
        )
        .await;
        let receive = flush(&h, &mut dispatcher, start + WINDOW);
        let deny = async {
            github.overlap.click_read.notified().await;
            if let Some(marker) = marker {
                h.db()
                    .queue_source_denials(DEFAULT_TENANT, "u1", [marker.to_owned()].into())
                    .await
                    .unwrap()
                    .unwrap();
            }
            github.overlap.return_click.notify_one();
        };
        tokio::join!(receive, deny);
        let key = ItemKey::parse("acme~wallet-ui~issue~1").unwrap();
        let result = refresh::rejudge(&h.state, &scope("u1"), &key, false).await;
        if marker.is_some() {
            assert!(
                matches!(result, Err(RejudgeError::RefreshIssue)),
                "{marker:?} {result:?}"
            );
        } else {
            result.expect("fresh issue observation");
            let (job, batch) = h.claim_input("u1").await;
            assert_eq!(batch.items[0].facts.title, "Changed issue");
            assert!(job.spec.prompt.contains("new body"));
            h.complete(&job, succeeded(neutral(&batch))).await;
        }
    }
}

async fn reservation(h: &Harness, id: RefreshId) -> JobRecord {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Some(job) = h.jobs(id).await.pop() {
                return job;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

async fn claim_linked_once(h: &Harness, payer: &str, at: Timestamp) -> Option<JobRecord> {
    h.db()
        .jobs()
        .claim_linked(ClaimParams {
            payer_ids: &[payer.to_owned()],
            job_token_hash: b"hash",
            lease_until: at + SignedDuration::from_hours(1),
            now: at,
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn watch_fences_existing_public_import_and_unclaimed_job() {
    for mode in ["watch_private", "watch_denied"] {
        let (h, github) = setup("alice", 1, 4000).await;
        h.link_payer("u2").await;
        let mut snap = snapshot(prs(2), vec![], vec![]);
        for pr in &mut snap.pull_requests {
            pr.repository_id = Some(99);
        }
        h.rank_all("u1", &snap).await;
        let import = h.rank("u2", &snap).await;
        assert_eq!(h.ranked("u2", import).await.reused, 2);
        let mut other = pr(3, "Unassessed");
        other.repository_id = Some(99);
        snap.pull_requests.push(other);
        let run = h.rank("u2", &snap).await;
        let job = reservation(&h, run).await;
        let wall = Timestamp::now();
        watch_pr(&h, 2, &["u2"], wall).await;
        let watch = h
            .db()
            .review_loop()
            .watches("u2")
            .await
            .unwrap()
            .pop()
            .unwrap();
        *github.private_mode.lock().unwrap() = Some(mode);
        crate::review_loop::watch::event_probe(
            &h.state,
            watch.pull_request_id,
            wall,
            false,
            &mut Default::default(),
            Instant::now(),
        )
        .await
        .unwrap();
        assert!(h.judgements("u2", &snap).await.is_empty(), "{mode}");
        let claimed = claim_linked_once(&h, "u2", wall).await;
        assert!(claimed.is_none(), "{mode}");
        assert_eq!(
            h.db().jobs().get(job.id).await.unwrap().state,
            JobState::Cancelled
        );
        assert!(h.judgements("u1", &snap).await.contains_key(&key(1)));
    }
}

#[tokio::test]
async fn first_claim_obeys_public_pull_edit_and_closure() {
    for mode in [None, Some("public_closed")] {
        let (mut h, github) = setup("alice", 1, 4000).await;
        let at = Timestamp::now();
        h.state.dashboard = DashboardHub::testing(
            Clock::starting_at(at),
            SCAN_LIMIT,
            Arc::new(JudgeRanker),
            Duration::ZERO,
        );
        let mut snap = snapshot(vec![pr(1, "Original")], vec![], vec![]);
        snap.scanned_at = at;
        let id = h.rank("u1", &snap).await;
        let job = reservation(&h, id).await;
        *github.private_mode.lock().unwrap() = mode;
        let mut dispatcher = Dispatcher::default();
        let start = Instant::now();
        enqueue(
            &h,
            &mut dispatcher,
            start,
            signal(ChangeKind::PullRequest, repo("wallet-ui"), Some(1)),
        )
        .await;
        flush(&h, &mut dispatcher, start + WINDOW).await;
        let claimed = claim_linked_once(&h, "u1", at).await;
        assert!(claimed.is_none(), "edited public prompt stayed claimable");
        assert_eq!(
            h.db().jobs().get(job.id).await.unwrap().state,
            JobState::Cancelled
        );
        assert_eq!(h.sent_since(at).await, 0);
    }
}

#[tokio::test]
async fn first_claim_obeys_issue_events_and_preserves_a_transient_read() {
    for mode in [
        None,
        Some("issue_absent"),
        Some("issue_closed"),
        Some("issue_replaced_repo"),
        Some("issue_replaced_node"),
        Some("issue_missing_node"),
        Some("issue_partial"),
        Some("issue_missing_repo"),
    ] {
        let (mut h, github) = setup("alice", 1, 4000).await;
        let at = Timestamp::now();
        h.state.dashboard = DashboardHub::testing(
            Clock::starting_at(at),
            SCAN_LIMIT,
            Arc::new(JudgeRanker),
            Duration::ZERO,
        );
        let mut item = issue(1, "Original");
        if mode == Some("issue_missing_repo") {
            item.facts.title = "Changed issue".into();
            item.facts.body = "new body".into();
            item.facts.labels = vec!["bug".into()];
            item.facts.updated_at = "2026-11-18T08:55:00Z".parse().unwrap();
        }
        item.access.as_mut().unwrap().observed_at = at;
        let mut snap = snapshot(vec![], vec![item], vec![]);
        snap.scanned_at = at;
        let id = h.rank("u1", &snap).await;
        let job = reservation(&h, id).await;
        *github.private_mode.lock().unwrap() = mode;
        let mut dispatcher = Dispatcher::default();
        let start = Instant::now();
        enqueue(
            &h,
            &mut dispatcher,
            start,
            signal(ChangeKind::Issue, repo("wallet-ui"), Some(1)),
        )
        .await;
        flush(&h, &mut dispatcher, start + WINDOW).await;
        let claimed = claim_linked_once(&h, "u1", at).await;
        if matches!(
            mode,
            Some("issue_partial" | "issue_missing_node" | "issue_missing_repo")
        ) {
            assert_eq!(claimed.unwrap().id, job.id);
            assert_eq!(read(&h, "u1").await.issues, snap.issues);
        } else {
            assert!(claimed.is_none());
            assert_eq!(
                h.db().jobs().get(job.id).await.unwrap().state,
                JobState::Cancelled
            );
            assert_eq!(h.sent_since(at).await, 0);
            assert_eq!(read(&h, "u1").await.issues.is_empty(), mode.is_some());
        }
    }
}

#[tokio::test]
async fn issue_event_invalidates_dashboard_page() {
    use axum::http::{Method, StatusCode};
    use contracts::routes::{GET_DASHBOARD, LIST_DASHBOARD_ITEMS};

    let (h, _) = setup("alice", 1, 4000).await;
    seed(&h, "u1", &snapshot(vec![], vec![issue(1, "Old")], vec![])).await;
    let get = |path| {
        let h = &h;
        async move {
            let (status, body) = h.request("u1", Method::GET, path, None).await;
            assert_eq!(status, StatusCode::OK);
            body
        }
    };
    let before = get(GET_DASHBOARD.path).await;
    let old_page = get(LIST_DASHBOARD_ITEMS.path).await;
    assert_eq!(before["revision"], old_page["revision"]);
    assert_eq!(old_page["items"][0]["title"], "Old");

    let mut d = Dispatcher::default();
    let start = Instant::now();
    enqueue(
        &h,
        &mut d,
        start,
        signal(ChangeKind::Issue, repo("wallet-ui"), Some(1)),
    )
    .await;
    flush(&h, &mut d, start + WINDOW).await;

    let after = get(GET_DASHBOARD.path).await;
    let new_page = get(LIST_DASHBOARD_ITEMS.path).await;
    assert_eq!(after["revision"], new_page["revision"]);
    assert_eq!(new_page["items"][0]["title"], "Changed issue");
    assert_eq!(
        old_page["items"][0]["judgement"],
        new_page["items"][0]["judgement"]
    );
    assert_ne!(before["revision"], after["revision"]);
}

#[tokio::test]
async fn burst_of_events_one_reread_per_user() {
    let (h, github) = setup("alice", 1, 4000).await;
    seed(&h, "u1", &snapshot(prs(2), vec![], vec![])).await;
    let mut d = Dispatcher::default();
    let start = Instant::now();
    for number in [1, 2, 1, 2] {
        enqueue(
            &h,
            &mut d,
            start,
            signal(ChangeKind::PullRequest, repo("wallet-ui"), Some(number)),
        )
        .await;
    }
    flush(&h, &mut d, start + WINDOW).await;
    let queries = github.queries.lock().unwrap();
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0].matches("pullRequest(number:").count(), 2);
}

#[tokio::test]
async fn steady_stream_does_not_starve_window() {
    let (h, github) = setup("alice", 1, 4000).await;
    seed(&h, "u1", &snapshot(prs(1), vec![], vec![])).await;
    let mut d = Dispatcher::default();
    let start = Instant::now();
    for seconds in 0..10 {
        let at = start + Duration::from_secs(seconds);
        enqueue(
            &h,
            &mut d,
            at,
            signal(ChangeKind::PullRequest, repo("wallet-ui"), Some(1)),
        )
        .await;
        flush(&h, &mut d, at).await;
    }
    assert!(github.queries.lock().unwrap().is_empty());
    flush(&h, &mut d, start + WINDOW).await;
    assert_eq!(github.queries.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn event_reads_stop_at_hourly_budget() {
    for (cost, remaining) in [(1000, 4000), (1, 999)] {
        let (h, github) = setup("alice", cost, remaining).await;
        seed(&h, "u1", &snapshot(prs(1), vec![], vec![])).await;
        seed(&h, "u2", &snapshot(vec![pr(2, "Old")], vec![], vec![])).await;
        let logs = crate::test_support::logs::LogCapture::start();
        let mut d = Dispatcher::default();
        let start = Instant::now();
        for (offset, number) in [1, 1, 2, 1].into_iter().enumerate() {
            let at = start + WINDOW * offset as u32;
            enqueue(
                &h,
                &mut d,
                at,
                signal(ChangeKind::PullRequest, repo("wallet-ui"), Some(number)),
            )
            .await;
            flush(&h, &mut d, at + WINDOW).await;
        }
        let count = github.queries.lock().unwrap().len();
        assert_eq!(count, 2);
        let logs = logs.text();
        assert!(
            logs.lines().any(
                |line| line.contains("GitHub webhook dashboard reads skipped")
                    && line.contains("budget")
                    && line.contains("acme/wallet-ui#1")
            ),
            "{logs}"
        );
        let at = start + Duration::from_secs(3611);
        enqueue(
            &h,
            &mut d,
            at,
            signal(ChangeKind::PullRequest, repo("wallet-ui"), Some(1)),
        )
        .await;
        flush(&h, &mut d, at + WINDOW).await;
        assert_eq!(
            github.queries.lock().unwrap().len(),
            if remaining >= 1000 { 3 } else { 2 }
        );
    }
}

#[tokio::test]
async fn review_requested_adds_and_judges_new_item() {
    let (h, _) = setup("alice", 1, 4000).await;
    let id = seed(&h, "u1", &snapshot(vec![], vec![], vec![])).await;
    let mut d = Dispatcher::default();
    let start = Instant::now();
    use axum::body::Body;
    use axum::http::StatusCode;
    use tower::ServiceExt;

    let body = json!({
        "action": "review_requested",
        "repository": {"id": 99, "full_name": "acme/wallet-ui"},
        "installation": {"id": 42},
        "number": 1,
        "pull_request": {"number": 1},
        "requested_reviewer": {"login": "Alice"}
    });
    let guid = Uuid::new_v4();
    let (parts, body) = fake_github::signed_webhook(
        "/webhooks/github",
        h.state.config.github.app_id,
        "pull_request",
        guid,
        body.to_string().as_bytes(),
        b"synthetic-webhook-secret-long-enough",
    )
    .unwrap()
    .into_parts();
    let hooks = crate::webhooks::Webhooks::from_app(&h.state);
    let response = crate::api::webhook_router(hooks)
        .oneshot(axum::http::Request::from_parts(parts, Body::from(body)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let delivery = h
        .db()
        .github()
        .next_pending(Timestamp::now())
        .await
        .unwrap()
        .unwrap();
    d.enqueue(&h.state, delivery, start).await.unwrap();
    flush(&h, &mut d, start + WINDOW).await;
    assert!(
        h.db()
            .github()
            .next_pending(Timestamp::now())
            .await
            .unwrap()
            .is_none()
    );
    let (_, input) = h.serve(|i| succeeded(neutral(i))).await;
    assert_eq!(input.items[0].key, key(1));
    assert_eq!(h.ranked("u1", id).await.judged, 1);
    assert_eq!(
        read(&h, "u1").await.pull_requests[0].facts.relations,
        [Relation::ReviewRequested]
    );
}

#[tokio::test]
async fn event_added_during_scan_gets_daily_room_after_refresh_cap() {
    let (h, _) = setup("alice", 1, 4000).await;
    let id = h
        .rank("u1", &snapshot(prs(REFRESH_CAP + 1), vec![], vec![]))
        .await;
    for _ in 1..REFRESH_CAP as usize / MAX_ITEMS {
        h.serve(|i| succeeded(neutral(i))).await;
    }
    let last = h.claim().await;
    let input = JudgeWorkInput::from_prompt(&last.spec.prompt).unwrap();
    assert_eq!(input.items.len(), MAX_ITEMS);
    let mut d = Dispatcher::default();
    let start = Instant::now();
    enqueue(&h, &mut d, start, candidate(100)).await;
    flush(&h, &mut d, start + WINDOW).await;

    h.complete(&last, succeeded(neutral(&input))).await;
    let (sent, _) = h
        .serve_until_ended("u1", id, |input| {
            assert_eq!(
                input.items.iter().map(|i| &i.key).collect::<Vec<_>>(),
                [&key(100)]
            );
            succeeded(neutral(input))
        })
        .await;
    assert_eq!(sent, 1);
    let status = h.ranked("u1", id).await;
    assert_eq!(
        status.left_provisional, 1,
        "the scan's other capped item stays capped"
    );
    assert_eq!(status.left_provisional_by, Some(RankingLimit::PerRefresh));
    let snap = read(&h, "u1").await;
    assert!(h.judgements("u1", &snap).await.contains_key(&key(100)));
}

#[tokio::test]
async fn event_added_during_scan_gets_follow_up_after_failure() {
    let (h, _) = setup("alice", 1, 4000).await;
    let id = h.rank("u1", &snapshot(prs(1), vec![], vec![])).await;
    let first = h.claim().await;
    let mut d = Dispatcher::default();
    let start = Instant::now();
    enqueue(&h, &mut d, start, candidate(2)).await;
    flush(&h, &mut d, start + WINDOW).await;

    h.complete(
        &first,
        JobOutcome::Failed {
            kind: JobFailureKind::Configuration,
            message: "The scan job failed".into(),
        },
    )
    .await;
    let (sent, _) = h
        .serve_until_ended("u1", id, |input| {
            assert_eq!(
                input.items.iter().map(|i| &i.key).collect::<Vec<_>>(),
                [&key(2)]
            );
            succeeded(neutral(input))
        })
        .await;
    assert_eq!(sent, 1);
    let snap = read(&h, "u1").await;
    assert!(h.judgements("u1", &snap).await.contains_key(&key(2)));
}

#[tokio::test]
async fn cancel_does_not_start_event_follow_up() {
    let (h, _) = setup("alice", 1, 4000).await;
    let id = h.rank("u1", &snapshot(prs(1), vec![], vec![])).await;
    let first = h.claim().await;
    let mut d = Dispatcher::default();
    let start = Instant::now();
    enqueue(&h, &mut d, start, candidate(2)).await;
    flush(&h, &mut d, start + WINDOW).await;

    let (status, body) = h
        .post(
            "u1",
            &format!("/api/v1/dashboard/refreshes/{id}/cancel"),
            None,
        )
        .await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert_eq!(body["ranking"]["state"], "cancelled");
    let record = h
        .db()
        .dashboard()
        .refresh(DEFAULT_TENANT, "u1", id)
        .await
        .unwrap();
    assert_eq!(
        (record.state, record.ranking_attempt),
        (RefreshState::Finished, first.round)
    );
    assert_eq!(h.jobs(id).await.len(), 1);
    assert_eq!(read(&h, "u1").await.pending_event_items, [key(2)]);

    h.complete(&first, JobOutcome::Cancelled).await;
    enqueue(&h, &mut d, start + WINDOW, candidate(2)).await;
    flush(&h, &mut d, start + WINDOW * 2).await;
    let (_, input) = h.serve(|input| succeeded(neutral(input))).await;
    assert_eq!(
        input.items.iter().map(|item| &item.key).collect::<Vec<_>>(),
        [&key(2)]
    );
    h.ranked("u1", id).await;
}

#[tokio::test]
async fn new_item_relation_from_reread_not_event() {
    let (h, github) = setup("somebody-else", 1, 4000).await;
    let id = seed(&h, "u1", &snapshot(vec![], vec![], vec![])).await;
    let mut d = Dispatcher::default();
    let start = Instant::now();
    enqueue(&h, &mut d, start, candidate(1)).await;
    flush(&h, &mut d, start + WINDOW).await;
    assert_eq!(github.queries.lock().unwrap().len(), 1);
    assert!(read(&h, "u1").await.pull_requests.is_empty());
    assert!(h.jobs(id).await.is_empty());
}

#[tokio::test]
async fn event_never_submits_rejudge_of_existing_item() {
    let (h, _) = setup("alice", 1, 4000).await;
    let (id, _) = h.rank_all("u1", &snapshot(prs(1), vec![], vec![])).await;
    let mut d = Dispatcher::default();
    let start = Instant::now();
    enqueue(&h, &mut d, start, candidate(1)).await;
    enqueue(&h, &mut d, start, candidate(2)).await;
    flush(&h, &mut d, start + WINDOW).await;
    let (_, input) = h.serve(|i| succeeded(neutral(i))).await;
    assert_eq!(
        input.items.iter().map(|item| &item.key).collect::<Vec<_>>(),
        [&key(2)]
    );
    h.ranked("u1", id).await;
    let snap = read(&h, "u1").await;
    assert_eq!(snap.pull_requests[0].facts.title, "Changed pull request 1");
    assert_eq!(h.jobs(id).await.len(), 2);
    let stored = h.judgements("u1", &snap).await;
    assert_eq!(stored[&key(1)].judgement.freshness, Freshness::Inherited);
    assert!(!stored[&key(1)].rejudge_requested);
}

#[tokio::test]
async fn webhook_reread_keeps_removed_p0_until_restore() {
    use axum::http::{Method, StatusCode};
    let (h, _) = setup("alice", 1, 4000).await;
    let id = h.rank("u1", &snapshot(prs(1), vec![], vec![])).await;
    h.serve(|i| {
        let mut answer = neutral(i);
        answer["items"][0]["alarm"] = json!("Active incident.");
        succeeded(answer)
    })
    .await;
    h.ranked("u1", id).await;
    let key = key(1);
    let uri = format!("/api/v1/dashboard/items/{}/p0-suppression", key.as_str());
    assert_eq!(
        h.request("u1", Method::PUT, &uri, None).await.0,
        StatusCode::NO_CONTENT
    );

    let mut dispatcher = Dispatcher::default();
    let start = Instant::now();
    enqueue(&h, &mut dispatcher, start, candidate(1)).await;
    flush(&h, &mut dispatcher, start + WINDOW).await;
    let snap = read(&h, "u1").await;
    assert_eq!(snap.pull_requests[0].facts.title, "Changed pull request 1");
    assert_eq!(
        h.judgements("u1", &snap).await[&key].judgement.freshness,
        Freshness::Inherited
    );
    let page = h
        .request("u1", Method::GET, "/api/v1/dashboard/items", None)
        .await
        .1;
    let row = &page["items"][0];
    assert_eq!(row["p0_suppressed"], true);
    assert_ne!(row["score"]["tier"], "p0");
    assert!(row["llm"]["alarm"].is_null());
    assert_eq!(
        h.request("u1", Method::DELETE, &uri, None).await.0,
        StatusCode::NO_CONTENT
    );
    let alarm_page = h
        .request("u1", Method::GET, "/api/v1/dashboard/items?tier=p0", None)
        .await
        .1;
    assert_eq!(alarm_page["items"][0]["llm"]["alarm"], "Active incident.");
    assert_eq!(h.jobs(id).await.len(), 1);
}

#[tokio::test]
async fn new_item_at_zero_room_submits_no_job() {
    let (h, _) = setup("alice", 1, 4000).await;
    for batch in 0..3 {
        let pulls = (100 + batch * 48..100 + (batch + 1) * 48)
            .map(|n| pr(n, "Filler"))
            .collect();
        h.rank_all("u1", &snapshot(pulls, vec![], vec![])).await;
    }
    let id = seed(&h, "u1", &snapshot(vec![], vec![], vec![])).await;
    let mut d = Dispatcher::default();
    let start = Instant::now();
    enqueue(&h, &mut d, start, candidate(1)).await;
    flush(&h, &mut d, start + WINDOW).await;
    let status = h.ranked("u1", id).await;
    assert_eq!(status.left_provisional, 1);
    assert!(h.jobs(id).await.is_empty());
    assert_eq!(read(&h, "u1").await.pull_requests.len(), 1);
}

#[tokio::test]
async fn at_most_20_event_items_per_day() {
    let (h, _) = setup("alice", 1, 4000).await;
    let id = seed(&h, "u1", &snapshot(vec![], vec![], vec![])).await;
    let mut d = Dispatcher::default();
    let start = Instant::now();
    for number in 1..=21 {
        enqueue(&h, &mut d, start, candidate(number)).await;
    }
    flush(&h, &mut d, start + WINDOW).await;
    let (sent, _) = h
        .serve_until_ended("u1", id, |i| succeeded(neutral(i)))
        .await;
    assert_eq!(sent, 20);
    assert_eq!(read(&h, "u1").await.pull_requests.len(), 20);

    // A completed Refresh and a fresh dispatcher must preserve the day's count.
    seed(&h, "u1", &snapshot(vec![], vec![], vec![])).await;
    let mut d = Dispatcher::default();
    enqueue(&h, &mut d, start + WINDOW, candidate(22)).await;
    flush(&h, &mut d, start + WINDOW * 2).await;
    assert!(read(&h, "u1").await.pull_requests.is_empty());
}

async fn watch_pr(h: &Harness, number: u32, watchers: &[&str], wall: Timestamp) {
    use crate::review_loop::watch::WATCH_LIMIT;
    use contracts::api::pr::PrSummary;
    use contracts::ids::CommitSha;

    let repo = repo("wallet-ui");
    let row = h
        .db()
        .repos()
        .upsert(DEFAULT_TENANT, &repo, Some(99))
        .await
        .unwrap();
    let pr_id = h
        .db()
        .pull_requests()
        .upsert(
            DEFAULT_TENANT,
            row.id,
            &PrSummary {
                repo: repo.clone(),
                number,
                title: "Watched".into(),
                author: "bob".into(),
                html_url: format!("https://github.com/acme/wallet-ui/pull/{number}"),
                head_sha: CommitSha("a".repeat(40)),
                base_sha: CommitSha("b".repeat(40)),
            },
            wall,
        )
        .await
        .unwrap();
    for user in watchers {
        h.db()
            .review_loop()
            .watch(DEFAULT_TENANT, user, pr_id, WATCH_LIMIT, wall)
            .await
            .unwrap();
        h.db()
            .review_loop()
            .record_probe(
                user,
                pr_id,
                &json!({
                    "head": "a".repeat(40), "updated_at": "2026-11-18T08:55:00Z",
                    "threads": 0, "comments": 0, "last_review": null,
                }),
                wall - SignedDuration::from_mins(1),
            )
            .await
            .unwrap();
    }
    h.db()
        .github()
        .record_installation_lookup(&repo, Some((42, false)), wall)
        .await
        .unwrap();
}

#[tokio::test]
async fn watched_pr_probe_at_most_once_per_minute() {
    let (h, github) = setup("alice", 1, 4000).await;
    let repo = repo("wallet-ui");
    let wall = Timestamp::now();
    watch_pr(&h, 1, &["u1", "u2"], wall).await;
    let mut d = Dispatcher::default();
    let start = Instant::now();
    for (offset, kind) in [
        (0, ChangeKind::PullRequest),
        (15, ChangeKind::PullRequestReview),
    ] {
        let at = start + Duration::from_secs(offset);
        let mut change = signal(kind, repo.clone(), Some(1));
        change.action = Some(
            if offset == 0 {
                "synchronize"
            } else {
                "resolved"
            }
            .into(),
        );
        enqueue(&h, &mut d, at, change).await;
        d.flush(
            &h.state,
            at + WINDOW,
            wall + SignedDuration::from_secs(offset as i64 + 10),
        )
        .await
        .unwrap();
        assert_eq!(github.queries.lock().unwrap().len(), 1);
    }
    assert_eq!(
        intake_ready(
            &h,
            &mut d,
            start + Duration::from_secs(71),
            wall + SignedDuration::from_secs(71)
        )
        .await,
        1
    );
    d.flush(
        &h.state,
        start + Duration::from_secs(81),
        wall + SignedDuration::from_secs(81),
    )
    .await
    .unwrap();
    let queries = github.queries.lock().unwrap();
    assert_eq!(
        queries
            .iter()
            .filter(|query| query.contains("reviewThreads { totalCount }"))
            .count(),
        2
    );
    assert!(
        queries
            .iter()
            .any(|query| !query.contains("a0: repository")),
        "resolving a thread must reach the full watch read even when the probe matches"
    );
}

#[tokio::test]
async fn event_item_waits_behind_dedicated_rejudge() {
    let (h, _) = setup("alice", 1, 4000).await;
    let mut snap = snapshot(prs(1), vec![], vec![]);
    let (id, _) = h.rank_all("u1", &snap).await;
    snap.pull_requests[0].facts.title = "Facts changed".into();
    h.db()
        .dashboard()
        .replace_current_snapshot(DEFAULT_TENANT, "u1", id, &snap)
        .await
        .unwrap();
    refresh::rejudge(&h.state, &scope("u1"), &key(1), false)
        .await
        .unwrap();
    let first = h.claim().await;
    let input = JudgeWorkInput::from_prompt(&first.spec.prompt).unwrap();
    assert_eq!(input.items[0].key, key(1));

    let mut d = Dispatcher::default();
    let start = Instant::now();
    enqueue(&h, &mut d, start, candidate(2)).await;
    flush(&h, &mut d, start + WINDOW).await;
    assert_eq!(read(&h, "u1").await.pending_event_items, [key(2)]);
    h.complete(&first, succeeded(neutral(&input))).await;
    let (next, input) = h.serve(|i| succeeded(neutral(i))).await;
    assert_eq!(input.items[0].key, key(2));
    assert!(next.round > first.round);
    h.ranked("u1", id).await;
    assert!(read(&h, "u1").await.pending_event_items.is_empty());
}

#[tokio::test]
async fn event_during_scan_rereads_the_replacement_snapshot() {
    let (h, github) = setup("alice", 1, 4000).await;
    seed(&h, "u1", &snapshot(prs(2), vec![], vec![])).await;
    let dashboard = h.db().dashboard();
    let StartOutcome::Started { refresh, .. } = dashboard
        .start_refresh(
            DEFAULT_TENANT,
            "u1",
            RefreshTrigger::Manual,
            now() + SignedDuration::from_secs(1),
        )
        .await
        .unwrap()
    else {
        panic!("expected scanning refresh")
    };
    let mut d = Dispatcher::default();
    let at = Instant::now();
    let wall = Timestamp::now();
    for number in [1, 2] {
        enqueue(
            &h,
            &mut d,
            at,
            signal(ChangeKind::PullRequest, repo("wallet-ui"), Some(number)),
        )
        .await;
    }
    d.flush(&h.state, at + WINDOW, wall + SignedDuration::from_secs(10))
        .await
        .unwrap();
    assert!(github.queries.lock().unwrap().is_empty());
    assert!(d.in_flight().is_empty());
    assert!(h.db().github().next_retry(wall).await.unwrap().is_some());
    dashboard
        .store_snapshot(
            DEFAULT_TENANT,
            "u1",
            refresh.id,
            &snapshot(prs(2), vec![], vec![]),
            now(),
        )
        .await
        .unwrap();
    // One carrier holds both affected items after a worker restart.
    let mut d = Dispatcher::default();
    let resumed = wall + SignedDuration::from_secs(20);
    assert_eq!(intake_ready(&h, &mut d, at + WINDOW * 2, resumed).await, 1);
    d.flush(
        &h.state,
        at + WINDOW * 3,
        resumed + SignedDuration::from_secs(10),
    )
    .await
    .unwrap();
    let stored = read(&h, "u1").await;
    assert_eq!(stored.pull_requests.len(), 2);
    for pr in stored.pull_requests {
        assert_eq!(
            pr.facts.title,
            format!("Changed pull request {}", pr.facts.number)
        );
    }
    assert!(
        h.db()
            .github()
            .next_pending(resumed)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn explicit_base_check_rereads_pr_with_stale_head() {
    let (h, github) = setup("alice", 1, 4000).await;
    seed(&h, "u1", &snapshot(prs(1), vec![], vec![])).await;
    let mut d = Dispatcher::default();
    let at = Instant::now();
    let mut check = signal(ChangeKind::Check, repo("wallet-ui"), Some(1));
    check.head_sha = Some("b".repeat(40));
    check.base_repository = Some(check.repository.clone());
    enqueue(&h, &mut d, at, check).await;
    flush(&h, &mut d, at + WINDOW).await;
    assert_eq!(github.queries.lock().unwrap().len(), 1);
    assert_eq!(
        read(&h, "u1").await.pull_requests[0].facts.title,
        "Changed pull request 1"
    );
}

#[tokio::test]
async fn sha_only_check_matches_the_base_repository_of_a_fork() {
    assert_eq!(fork_check("acme").await, 1);
}

#[tokio::test]
async fn new_item_allowance_resets_at_local_midnight() {
    let (mut h, github) = setup("alice", 1, 4000).await;
    let mut config = h
        .db()
        .dashboard()
        .settings(DEFAULT_TENANT, "u1")
        .await
        .unwrap()
        .unwrap()
        .settings;
    config.time_zone = Some("Europe/Warsaw".into());
    h.db()
        .dashboard()
        .save_settings(DEFAULT_TENANT, "u1", &config, now())
        .await
        .unwrap();
    let before_midnight: Timestamp = "2026-11-18T22:59:00Z".parse().unwrap();
    let mut snap = snapshot(vec![], vec![], vec![]);
    snap.event_additions = vec![before_midnight; 20];
    let id = seed(&h, "u1", &snap).await;
    let mut d = Dispatcher::default();
    let at = Instant::now();
    h.state.dashboard = DashboardHub::testing(
        Clock::starting_at(before_midnight),
        SCAN_LIMIT,
        Arc::new(JudgeRanker),
        Duration::ZERO,
    );
    enqueue(&h, &mut d, at, candidate(21)).await;
    flush(&h, &mut d, at + WINDOW).await;
    assert!(github.queries.lock().unwrap().is_empty());
    let midnight = before_midnight + SignedDuration::from_mins(1);
    h.state.dashboard = DashboardHub::testing(
        Clock::starting_at(midnight),
        SCAN_LIMIT,
        Arc::new(JudgeRanker),
        Duration::ZERO,
    );
    enqueue(&h, &mut d, at + WINDOW, candidate(21)).await;
    flush(&h, &mut d, at + WINDOW * 2).await;
    assert_eq!(read(&h, "u1").await.event_additions.len(), 1);
    let (_, input) = h.serve(|i| succeeded(neutral(i))).await;
    assert_eq!(input.items[0].key, key(21));
    h.ranked("u1", id).await;
}

#[tokio::test]
async fn watch_windows_survive_rate_limit_until_reset() {
    let (h, github) = setup("alice", 1, 4000).await;
    let watcher = rate_limited_watcher(&h).await;
    let wall = Timestamp::now();
    *github.throttle_once.lock().unwrap() = Some(wall + SignedDuration::from_secs(90));
    watch_pr(&h, 1, &[&watcher], wall).await;
    watch_pr(&h, 2, &[&watcher], wall).await;
    let mut d = Dispatcher::default();
    let at = Instant::now();
    for (number, offset) in [(1, 0), (2, 20)] {
        enqueue(
            &h,
            &mut d,
            at + Duration::from_secs(offset),
            signal(ChangeKind::PullRequest, repo("wallet-ui"), Some(number)),
        )
        .await;
        d.flush(
            &h.state,
            at + Duration::from_secs(offset + 10),
            wall + SignedDuration::from_secs(offset as i64 + 10),
        )
        .await
        .unwrap();
        assert!(d.in_flight().is_empty());
        let clock = wall + SignedDuration::from_secs(offset as i64 + 10);
        assert!(h.db().github().next_pending(clock).await.unwrap().is_none());
        assert_eq!(github.queries.lock().unwrap().len(), 1);
    }
    assert_eq!(
        intake_ready(
            &h,
            &mut d,
            at + Duration::from_secs(91),
            wall + SignedDuration::from_secs(91)
        )
        .await,
        2
    );
    d.flush(
        &h.state,
        at + Duration::from_secs(101),
        wall + SignedDuration::from_secs(101),
    )
    .await
    .unwrap();
    assert!(d.in_flight().is_empty());
    assert_eq!(github.queries.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn comment_flood_on_watched_pr_stays_within_event_budget() {
    for (cost, remaining) in [(1000, 4000), (1, 999)] {
        let (h, github) = setup("alice", cost, remaining).await;
        seed(&h, "u1", &snapshot(prs(1), vec![], vec![])).await;
        let wall = Timestamp::now();
        watch_pr(&h, 2, &["u1"], wall).await;
        let mut d = Dispatcher::default();
        let at = Instant::now();
        enqueue(
            &h,
            &mut d,
            at,
            signal(ChangeKind::PullRequest, repo("wallet-ui"), Some(1)),
        )
        .await;
        flush(&h, &mut d, at + WINDOW).await;
        for offset in [20, 90, 160] {
            let later = at + Duration::from_secs(offset);
            enqueue(
                &h,
                &mut d,
                later,
                signal(ChangeKind::PullRequestReview, repo("wallet-ui"), Some(2)),
            )
            .await;
            d.flush(
                &h.state,
                later + WINDOW,
                wall + SignedDuration::from_secs(offset as i64 + 10),
            )
            .await
            .unwrap();
        }
        assert_eq!(github.queries.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn watch_probe_charges_shared_budget_and_gates_the_full_read() {
    for (cost, remaining, kind) in [
        (1000, 4000, ChangeKind::PullRequest),
        (1, 999, ChangeKind::PullRequestReview),
    ] {
        let (h, github) = setup("alice", cost, remaining).await;
        seed(&h, "u1", &snapshot(prs(1), vec![], vec![])).await;
        let wall = Timestamp::now();
        watch_pr(&h, 2, &["u1"], wall).await;
        let mut d = Dispatcher::default();
        let at = Instant::now();
        enqueue(&h, &mut d, at, signal(kind, repo("wallet-ui"), Some(2))).await;
        d.flush(&h.state, at + WINDOW, wall + SignedDuration::from_secs(10))
            .await
            .unwrap();
        enqueue(
            &h,
            &mut d,
            at + WINDOW,
            signal(ChangeKind::PullRequest, repo("wallet-ui"), Some(1)),
        )
        .await;
        flush(&h, &mut d, at + WINDOW * 2).await;
        assert_eq!(github.queries.lock().unwrap().len(), 1);
        assert_eq!(
            read(&h, "u1").await.pull_requests[0].facts.title,
            "feat(ui): screen 1"
        );

        if remaining < 1000 {
            assert!(
                d.in_flight().is_empty(),
                "waiting for the floor cannot occupy intake"
            );
            let late = wall + SignedDuration::from_secs(3960);
            let instant = at + Duration::from_secs(3960);
            assert_eq!(intake_ready(&h, &mut d, instant, late).await, 1);
            let expired = late + SignedDuration::from_secs(10);
            d.flush(&h.state, instant + WINDOW, expired).await.unwrap();
            assert!(d.in_flight().is_empty(), "the deferral must be bounded");
            let retry = h
                .db()
                .github()
                .next_pending(h.db().github().next_retry(expired).await.unwrap().unwrap())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                retry.attempts, 0,
                "waiting for the rate limit cannot consume a failure retry"
            );
        }
    }
}

#[tokio::test]
async fn deferred_watch_burst_does_not_block_other_deliveries() {
    let (h, github) = setup("alice", 1, 4000).await;
    let watcher = rate_limited_watcher(&h).await;
    let wall = Timestamp::now();
    let start = Instant::now();
    watch_pr(&h, 2, &[&watcher], wall).await;
    seed(&h, "u2", &snapshot(vec![pr(3, "Before")], vec![], vec![])).await;
    *github.throttle_once.lock().unwrap() = Some(wall + SignedDuration::from_hours(1));

    let watch = signal(ChangeKind::PullRequestReview, repo("wallet-ui"), Some(2));
    let dashboard = signal(ChangeKind::PullRequest, repo("wallet-ui"), Some(3));
    record(&h, wall, &watch).await;
    let mut d = Dispatcher::default();
    assert_eq!(
        crate::webhooks::work_step(&h.state, &mut d).await.unwrap(),
        Some(Duration::ZERO)
    );
    d.flush(
        &h.state,
        start + WINDOW * 2,
        wall + SignedDuration::from_secs(20),
    )
    .await
    .unwrap();
    for _ in 0..300 {
        record(&h, wall, &watch).await;
    }
    let unrelated = record(&h, wall, &dashboard).await;

    for seconds in [30, 50, 70] {
        for _ in 0..301 {
            if crate::webhooks::work_step(&h.state, &mut d).await.unwrap() != Some(Duration::ZERO) {
                break;
            }
        }
        d.flush(
            &h.state,
            start + Duration::from_secs(seconds),
            wall + SignedDuration::from_secs(seconds as i64),
        )
        .await
        .unwrap();
    }

    assert_eq!(
        read(&h, "u2").await.pull_requests[0].facts.title,
        "Changed pull request 3"
    );
    assert!(!d.in_flight().contains(&unrelated));
    let queries = github.queries.lock().unwrap();
    assert_eq!(
        queries
            .iter()
            .filter(|query| query.contains("reviewThreads { totalCount }"))
            .count(),
        1
    );
}

#[tokio::test]
async fn deferred_flood_for_one_pr_keeps_one_pending_row() {
    let (h, github) = setup("alice", 1, 4000).await;
    let watcher = rate_limited_watcher(&h).await;
    let wall = Timestamp::now();
    let start = Instant::now();
    watch_pr(&h, 2, &[&watcher], wall).await;
    *github.throttle_once.lock().unwrap() = Some(wall + SignedDuration::from_mins(20));
    let pull = signal(ChangeKind::PullRequest, repo("wallet-ui"), Some(2));
    let review = signal(ChangeKind::PullRequestReview, repo("wallet-ui"), Some(2));
    let mut d = Dispatcher::default();
    for offset in [0, 20] {
        let at = start + Duration::from_secs(offset);
        let clock = wall + SignedDuration::from_secs(offset as i64);
        for _ in 0..150 {
            record(&h, clock, &pull).await;
        }
        if offset != 0 {
            record(&h, clock, &review).await;
        }
        intake_ready(&h, &mut d, at, clock).await;
        d.flush(&h.state, at + WINDOW, clock + SignedDuration::from_secs(10))
            .await
            .unwrap();
    }
    let db = h.db().github();
    let reset = wall + SignedDuration::from_mins(21);
    let carrier = db.next_pending(reset).await.unwrap().unwrap();
    assert!(db.next_retry(reset).await.unwrap().is_none());
    assert!(
        db.next_pending_excluding(reset, &[carrier.id])
            .await
            .unwrap()
            .is_none()
    );
    d = Dispatcher::default();
    let at = start + Duration::from_secs(21 * 60);
    assert_eq!(intake_ready(&h, &mut d, at, reset).await, 1);
    d.flush(&h.state, at + WINDOW, reset + SignedDuration::from_secs(10))
        .await
        .unwrap();
    assert!(
        github
            .queries
            .lock()
            .unwrap()
            .iter()
            .any(|q| q.starts_with("query(")),
        "the review signal in the second window triggers a full read after restart"
    );
}

#[tokio::test]
async fn deferred_watch_spacing_does_not_reread_completed_dashboard() {
    let (h, github) = setup("alice", 1, 4000).await;
    let wall = Timestamp::now();
    let start = Instant::now();
    watch_pr(&h, 1, &["u1"], wall).await;
    let change = || signal(ChangeKind::PullRequest, repo("wallet-ui"), Some(1));
    let mut d = Dispatcher::default();
    enqueue(&h, &mut d, start, change()).await;
    d.flush(
        &h.state,
        start + WINDOW,
        wall + SignedDuration::from_secs(10),
    )
    .await
    .unwrap();
    seed(&h, "u1", &snapshot(prs(1), vec![], vec![])).await;
    let later = start + WINDOW * 2;
    enqueue(&h, &mut d, later, change()).await;
    d.flush(
        &h.state,
        later + WINDOW,
        wall + SignedDuration::from_secs(30),
    )
    .await
    .unwrap();
    assert_eq!(
        read(&h, "u1").await.pull_requests[0].facts.title,
        "Changed pull request 1"
    );
    let mut d = Dispatcher::default();
    let ready = wall + SignedDuration::from_secs(71);
    let at = start + Duration::from_secs(71);
    assert_eq!(intake_ready(&h, &mut d, at, ready).await, 1);
    d.flush(&h.state, at + WINDOW, ready + SignedDuration::from_secs(10))
        .await
        .unwrap();
    let queries = github.queries.lock().unwrap();
    assert_eq!(
        queries
            .iter()
            .filter(|q| q.contains("a0: repository") && !q.contains("reviewThreads { totalCount }"))
            .count(),
        1
    );
    assert_eq!(
        queries
            .iter()
            .filter(|q| q.contains("reviewThreads { totalCount }"))
            .count(),
        2
    );
}

#[tokio::test]
async fn retried_scan_hold_starts_when_blocked_and_keeps_its_w4_attempt() {
    let (h, github) = setup("alice", 1, 4000).await;
    seed(&h, "u1", &snapshot(prs(1), vec![], vec![])).await;
    let dashboard = h.db().dashboard();
    let StartOutcome::Started { refresh, .. } = dashboard
        .start_refresh(
            DEFAULT_TENANT,
            "u1",
            RefreshTrigger::Manual,
            now() + SignedDuration::from_secs(1),
        )
        .await
        .unwrap()
    else {
        panic!("expected scanning refresh")
    };
    let wall = Timestamp::now();
    let start = Instant::now();
    let id = record(
        &h,
        wall - SignedDuration::from_mins(30),
        &signal(ChangeKind::PullRequest, repo("wallet-ui"), Some(1)),
    )
    .await;
    let db = h.db().github();
    let original = db.next_pending(wall).await.unwrap().unwrap();
    db.fail(
        &original,
        db::repo::github::DeliveryError::Dispatch,
        Some(wall),
        wall,
    )
    .await
    .unwrap();
    let mut d = Dispatcher::default();
    assert_eq!(
        crate::webhooks::work_step(&h.state, &mut d).await.unwrap(),
        Some(Duration::ZERO)
    );
    d.flush(
        &h.state,
        start + WINDOW * 2,
        wall + SignedDuration::from_secs(20),
    )
    .await
    .unwrap();
    assert!(
        d.in_flight().is_empty(),
        "a running scan cannot occupy intake"
    );
    let first_hold = db
        .next_pending(wall + SignedDuration::from_secs(24))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((first_hold.id, first_hold.attempts), (id, 1));
    let late = wall + SignedDuration::from_mins(6);
    assert_eq!(
        intake_ready(&h, &mut d, start + Duration::from_secs(360), late).await,
        1
    );
    let expired = late + SignedDuration::from_secs(10);
    d.flush(&h.state, start + Duration::from_secs(370), expired)
        .await
        .unwrap();
    assert!(
        d.in_flight().is_empty(),
        "the scan hold must stop pinning intake"
    );
    let ready = h
        .db()
        .github()
        .next_pending(expired + SignedDuration::from_secs(11))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((ready.id, ready.attempts), (id, 1));
    assert!(github.queries.lock().unwrap().is_empty());
    assert_eq!(
        dashboard
            .latest_refresh(DEFAULT_TENANT, "u1")
            .await
            .unwrap()
            .unwrap()
            .state,
        RefreshState::Scanning
    );
    dashboard
        .store_snapshot(
            DEFAULT_TENANT,
            "u1",
            refresh.id,
            &snapshot(prs(1), vec![], vec![]),
            now(),
        )
        .await
        .unwrap();
    let resumed = expired + SignedDuration::from_secs(20);
    assert_eq!(
        intake_ready(&h, &mut d, start + Duration::from_secs(390), resumed).await,
        1
    );
    d.flush(
        &h.state,
        start + Duration::from_secs(400),
        resumed + SignedDuration::from_secs(10),
    )
    .await
    .unwrap();
    assert_eq!(
        read(&h, "u1").await.pull_requests[0].facts.title,
        "Changed pull request 1"
    );
}

#[tokio::test]
async fn full_watch_read_charges_every_graphql_page_to_the_shared_budget() {
    let (h, github) = setup("alice", 1, 4000).await;
    seed(&h, "u1", &snapshot(prs(1), vec![], vec![])).await;
    let wall = Timestamp::now();
    watch_pr(&h, 2, &["u1"], wall).await;
    *github.review_page_cost.lock().unwrap() = Some(200);
    let mut d = Dispatcher::default();
    let at = Instant::now();
    enqueue(
        &h,
        &mut d,
        at,
        signal(ChangeKind::PullRequestReview, repo("wallet-ui"), Some(2)),
    )
    .await;
    flush(&h, &mut d, at + WINDOW).await;
    assert_eq!(
        github.queries.lock().unwrap().len(),
        6,
        "probe, facts and four connection pages"
    );
    enqueue(
        &h,
        &mut d,
        at + WINDOW,
        signal(ChangeKind::PullRequest, repo("wallet-ui"), Some(1)),
    )
    .await;
    flush(&h, &mut d, at + WINDOW * 2).await;
    assert_eq!(
        github.queries.lock().unwrap().len(),
        6,
        "the Watch read spent the user's remaining event budget"
    );
    assert_eq!(
        read(&h, "u1").await.pull_requests[0].facts.title,
        "feat(ui): screen 1"
    );
}

#[tokio::test]
async fn full_watch_read_parks_before_fetching_a_page_over_budget() {
    let (h, github) = setup("alice", 1, 4000).await;
    let wall = Timestamp::now();
    watch_pr(&h, 2, &["u1"], wall).await;
    *github.review_page_cost.lock().unwrap() = Some(500);
    let mut d = Dispatcher::default();
    let at = Instant::now();
    enqueue(
        &h,
        &mut d,
        at,
        signal(ChangeKind::PullRequestReview, repo("wallet-ui"), Some(2)),
    )
    .await;
    flush(&h, &mut d, at + WINDOW).await;
    {
        let queries = github.queries.lock().unwrap();
        assert_eq!(
            queries.len(),
            3,
            "probe, facts and only the first thread page"
        );
        assert!(queries[1..].iter().all(|query| query.contains("rateLimit")));
    }
    assert!(d.in_flight().is_empty());
    assert!(h.db().github().next_retry(wall).await.unwrap().is_some());
}

async fn publication(h: &Harness) -> i64 {
    h.db().dashboard().assessment_watermark().await.unwrap()
}

async fn denials(db: &Db, user: &str) -> HashSet<String> {
    db.dashboard()
        .denied_since(DEFAULT_TENANT, user, 0)
        .await
        .unwrap()
}

async fn reader_judgement(db: &Db, number: u32) -> Vec<StoredJudgement> {
    db.dashboard()
        .judgements(DEFAULT_TENANT, "u2", &[key(number)])
        .await
        .unwrap()
}

fn set_watermark(snapshot: &mut Snapshot, watermark: i64) {
    for pr in &mut snapshot.pull_requests {
        pr.private_watermark = Some(watermark);
    }
}

async fn rank_reader(h: &Harness, snap: &Snapshot) {
    let run = h.rank_private("u2", snap).await;
    h.ranked("u2", run).await;
}

fn reader_client(h: &Harness) -> crate::github::work::WorkClient<crate::github::work::UserTokens> {
    use crate::github::work::{UserTokens, WorkClient};
    WorkClient::new(
        h.state.config.github.api_url.clone(),
        UserTokens {
            state: h.state.clone(),
            user_id: "u2".into(),
        },
    )
    .unwrap()
}

async fn provisional_reader(h: &Harness, snap: &Snapshot) {
    publish_private(h, snap).await;
    h.language("u2", LlmLanguage::Pl).await;
    rank_reader(h, snap).await;
    h.language("u2", LlmLanguage::En).await;
}

async fn publish_private(h: &Harness, snap: &Snapshot) {
    let a = h.rank_private("u1", snap).await;
    h.serve(|i| succeeded(neutral(i))).await;
    h.ranked("u1", a).await;
}

async fn private_read_world() -> (Harness, Github, Snapshot) {
    private_world_in(Db::in_memory().await.unwrap()).await
}

#[tokio::test]
async fn reread_compares_visibility_to_the_last_verified_repository_identity() {
    let internal = Some("internal_private_flag");
    let internal_public_flag = Some("internal");
    let private = Some("granted");
    let missing = Some("internal_without_id");
    for (first, middle, last, legacy_id, changed) in [
        (internal, internal, internal, None, false),
        (internal, missing, internal, None, false),
        (internal, missing, internal, Some(42), false),
        (internal_public_flag, missing, internal, Some(42), false),
        (internal, missing, internal_public_flag, None, false),
        (private, missing, internal, None, true),
        (None, missing, internal, None, true),
        (private, missing, private, None, false),
        (None, missing, None, None, false),
        (Some("child"), missing, internal, None, true),
    ] {
        let (h, github, mut snap) = private_read_world().await;
        snap.pull_requests.truncate(1);
        let pr = &mut snap.pull_requests[0];
        pr.repository_id = None;
        // A legacy denial-only binding has no accompanying verified class.
        pr.denial_repository_id = legacy_id;
        let pulls = [crate::dashboard::plugin::PrKey::new(
            &pr.facts.repo,
            pr.facts.number,
        )]
        .into();
        h.stored_at("u2", &snap, snap.scanned_at).await;
        for (mode, denied) in [(first, false), (middle, false), (last, changed)] {
            *github.private_mode.lock().unwrap() = mode;
            let result = refresh::reread::reread(&h.state, &scope("u2"), &pulls)
                .await
                .unwrap();
            assert!(matches!(
                result,
                refresh::reread::Reread::Written {
                    updated: 1,
                    closed: 0
                }
            ));
            if mode == missing || mode == Some("child") {
                let stored = read(&h, "u2").await;
                let partial = &stored.pull_requests[0];
                assert_eq!(
                    partial.denial_repository_id,
                    Some(42),
                    "{first:?} / {mode:?}"
                );
                if mode == missing {
                    assert!(partial.auto_judge_blocked);
                    assert!(partial.partial_repository_id.is_none());
                }
                assert!(
                    partial.repository_id.is_none() && partial.internal_repository_id.is_none()
                );
            }
            assert_eq!(
                denials(h.db(), "u2").await.contains("github:42"),
                denied,
                "first={first:?}, middle={middle:?}, current={mode:?}"
            );
        }
    }
}

async fn private_world_in(db: Db) -> (Harness, Github, Snapshot) {
    let (h, github) = setup_with_db("alice", 1, 5000, db).await;
    *github.private_mode.lock().unwrap() = Some("granted");
    h.link_payer("u2").await;
    let snap = private_fixture(&h).await;
    (h, github, snap)
}

async fn private_fixture(h: &Harness) -> Snapshot {
    let mut seed = private_pair(h.state.dashboard.now());
    for pr in &mut seed.pull_requests {
        pr.repository_id = None;
    }
    // Reading the fixture's placeholder titles should not seed either participant's denial history.
    add_user(h.db(), "fixture", "fixture", 44).await;
    sign_in(h, "fixture").await;
    let mut snap = refresh::reread::assessment_sources(
        &h.state,
        &scope("fixture"),
        &seed,
        &[key(201), key(202)].into_iter().collect(),
    )
    .await
    .unwrap();
    assert_eq!(snap.pull_requests.len(), 2);
    snap.scanned_at = h.state.dashboard.now();
    for p in &mut snap.pull_requests {
        assert!(p.private);
        p.private_observed_at = Some(snap.scanned_at);
        p.private_watermark = Some(0);
    }
    snap
}

#[tokio::test]
async fn concurrent_private_misses_recheck_committed_batch_before_import() {
    for mode in ["granted", "overlap", "denied", "partial", "changed"] {
        let allowed = matches!(mode, "granted" | "overlap");
        let (h, github, snap) = private_read_world().await;
        let a = h.rank_private("u1", &snap).await;
        let (job, input) = h.claim_input("u1").await;
        assert_eq!(input.items.len(), 2);
        // Keep publication blocked while the other reader's authenticated scan finishes.
        let writer = h.state.dashboard.readers().writer(&scope("u1")).await;
        h.complete(&job, succeeded(neutral(&input))).await;
        let mut reader = snap.clone();
        if mode == "granted" {
            for pr in &mut reader.pull_requests {
                pr.facts.repo.owner = "Acme".into();
                pr.facts.repo.name = "Wallet-UI".into();
            }
        }
        if mode == "overlap" {
            let mut independent = reader.pull_requests[0].clone();
            independent.facts.number = 203;
            independent.node_id = Some("PR_203".into());
            reader.pull_requests.push(independent);
        }
        reader.scanned_at = h.state.dashboard.now();
        for p in &mut reader.pull_requests {
            p.private_observed_at = Some(reader.scanned_at);
        }
        let b = h.rank_private("u2", &reader).await;
        h.wait_until("u2", b, |s| {
            s.ranking
                .as_ref()
                .is_some_and(|r| r.total as usize == reader.pull_requests.len())
        })
        .await;
        let independent = usize::from(mode == "overlap");
        if independent == 1 {
            let (mine, batch) = h.claim_input("u2").await;
            assert_eq!(batch.items.len(), 1);
            assert_eq!(batch.items[0].key, key(203));
            h.complete(&mine, succeeded(neutral(&batch))).await;
        }
        let candidates = runtime_candidates(&h.state, "u2", &reader, LlmLanguage::En)
            .await
            .unwrap();
        let family = &candidates[0].neutral.as_ref().unwrap().family;
        let slot = h
            .state
            .dashboard
            .readers()
            .assessment_slot(DEFAULT_TENANT, family);
        tokio::time::timeout(WAIT, async {
            while !slot.has_ready_waiter() && h.jobs(b).await.len() == independent {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("waiter reached the owner's family or submitted a duplicate");
        assert_eq!(h.jobs(b).await.len(), independent);
        *github.private_mode.lock().unwrap() = Some(mode);
        let before = github.queries.lock().unwrap().len();
        drop(writer);
        h.ranked("u1", a).await;
        let published = publication(&h).await;
        let end = if allowed {
            h.ranked("u2", b).await
        } else {
            let (end, keys) = paid_ranking(&h, b).await;
            assert_eq!(
                keys,
                if mode == "denied" {
                    vec![]
                } else {
                    vec![key(201)]
                },
                "{mode}"
            );
            end
        };
        assert_eq!(
            end.judged,
            if allowed {
                independent as u32
            } else {
                u32::from(mode != "denied")
            },
            "{mode}"
        );
        assert_eq!(end.reused, if allowed { 2 } else { 0 }, "{mode}");
        assert_eq!(
            publication(&h).await,
            published,
            "a fallback after failed reauthorization must stay reader-scoped"
        );
        assert_eq!(
            github.queries.lock().unwrap().len() - before,
            1,
            "one post-publication Q2 batch for {mode}"
        );
    }
}

#[tokio::test]
async fn private_localization_click_imports_a_new_exact_answer_only_with_current_access() {
    for mode in [
        "granted",
        "omitted",
        "missing_body",
        "missing_decision",
        "child",
        "rate",
        "timeout",
        "denied",
        "expired_child",
    ] {
        let granted = mode == "granted";
        let (h, github, snap) = private_read_world().await;
        publish_private(&h, &snap).await;
        h.language("u2", LlmLanguage::Pl).await;
        let mut reader = snap.clone();
        for pr in &mut reader.pull_requests {
            pr.facts.repo.owner = "Acme".into();
            pr.facts.repo.name = "Wallet-UI".into();
        }
        let b = h.rank_private("u2", &reader).await;
        h.ranked("u2", b).await;
        assert!(h.judgements("u2", &snap).await[&key(201)].missing_language);
        polish_single(&h, &snap, 201).await;
        if mode == "expired_child" {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(601)).await;
            tokio::time::resume();
        }
        *github.private_mode.lock().unwrap() = Some(if mode == "expired_child" {
            "child"
        } else {
            mode
        });
        if mode == "rate" {
            *github.throttle_once.lock().unwrap() = Some(now() + SignedDuration::from_secs(60));
        }
        let generation = h.db().dashboard().denial_generation().await.unwrap();
        let before = github.queries.lock().unwrap().len();
        let response = h.localize("u2", key(201)).await;
        assert_eq!(
            h.db().dashboard().denial_generation().await.unwrap() > generation,
            mode == "denied",
            "{mode}"
        );
        if matches!(mode, "denied" | "expired_child") {
            assert_eq!(response, StatusCode::NOT_FOUND);
            assert!(h.jobs(b).await.is_empty());
            continue;
        }
        if !granted {
            let (mine, input) = h.claim_input("u2").await;
            h.complete(&mine, succeeded(neutral(&input))).await;
        }
        h.ranked("u2", b).await;
        assert_eq!(h.jobs(b).await.len(), usize::from(!granted));
        assert_eq!(github.queries.lock().unwrap().len() - before, 1);
        assert!(h.judgements("u2", &snap).await[&key(201)].text.is_some());
    }
}

#[tokio::test]
async fn localization_queued_before_publication_requires_its_own_live_proof() {
    for mode in ["granted", "omitted", "expired"] {
        let (h, github, mut snap) = private_read_world().await;
        publish_private(&h, &snap).await;
        h.language("u2", LlmLanguage::Pl).await;
        rank_reader(&h, &snap).await;
        let run = h.scanning("u2", snap.scanned_at).await;
        h.localize("u2", key(201)).await;
        polish_single(&h, &snap, 201).await;
        let watermark = publication(&h).await;
        set_watermark(&mut snap, watermark);
        h.db()
            .dashboard()
            .store_snapshot(DEFAULT_TENANT, "u2", run, &snap, now())
            .await
            .unwrap();
        if mode == "expired" {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(601)).await;
            tokio::time::resume();
        }
        *github.private_mode.lock().unwrap() = Some(mode);
        let before = github.queries.lock().unwrap().len();
        h.rank_stored("u2", run, RankMode::Scan);
        if mode == "omitted" {
            let (job, input) = h.claim_input("u2").await;
            assert_eq!(input.items[0].key, key(201));
            h.complete(&job, succeeded(neutral(&input))).await;
        }
        let status = h.ranked("u2", run).await;
        assert_eq!(status.judged, u32::from(mode == "omitted"));
        assert_eq!(
            github.queries.lock().unwrap().len() - before,
            usize::from(mode != "expired")
        );
        assert!(
            reader_judgement(h.db(), 201).await[0]
                .rejudge_requested_at
                .is_none()
        );
        assert!(denials(h.db(), "u2").await.is_empty());
    }
}

#[tokio::test]
async fn incomplete_localization_preserves_an_overlapping_paid_private_publication_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("access.sqlite");
    let (h, github, mut snap) = private_world_in(Db::open(&path).await.unwrap()).await;
    provisional_reader(&h, &snap).await;
    let dash = h.db().dashboard();
    let committed = dash.assessment_watermark().await.unwrap();
    set_watermark(&mut snap, committed);
    let mut sibling = dash
        .judgements(DEFAULT_TENANT, "u1", &[key(202)])
        .await
        .unwrap();
    sibling[0].job_id = None;
    // Keep the verified import for this synthetic outdated English assessment.
    let previous = reader_judgement(h.db(), 202).await;
    sibling[0].body["private_import"] = previous[0].body["private_import"].clone();
    sibling[0].prompt_version -= 1;
    dash.save_judgements(DEFAULT_TENANT, "u2", &sibling)
        .await
        .unwrap();
    let run = h.stored_at("u2", &snap, snap.scanned_at).await;
    h.rank_stored("u2", run, RankMode::ScanWithRejudge);
    let (paid, input) = h.claim_input("u2").await;
    assert_eq!(input.items.len(), 1);
    assert_eq!(input.items[0].key, key(202));
    *github.private_mode.lock().unwrap() = Some("hold");
    let before = github.queries.lock().unwrap().len();
    {
        let click = h.localize("u2", key(201));
        let entered = async {
            while github.queries.lock().unwrap().len() == before {
                tokio::task::yield_now().await;
            }
        };
        tokio::select! { _=click=>panic!("held recheck finished"), ready=tokio::time::timeout(Duration::from_secs(3),entered)=>ready.unwrap() }
    }
    assert!(
        dash.denied_since(DEFAULT_TENANT, "u2", 0)
            .await
            .unwrap()
            .is_empty()
    );
    *github.private_mode.lock().unwrap() = Some("partial_field");
    h.localize("u2", key(201)).await;
    let saved = Db::open(&path).await.unwrap();
    let pending = reader_judgement(&saved, 201).await;
    assert!(pending[0].private_request().is_some_and(|p| p.local));
    drop(saved);
    h.complete(&paid, succeeded(neutral(&input))).await;
    let (local, input) = h.claim_input("u2").await;
    assert_eq!(input.items[0].key, key(201));
    h.complete(&local, succeeded(neutral(&input))).await;
    assert_eq!(h.ranked("u2", run).await.judged, 2);
    drop(h);
    let reopened = Db::open(&path).await.unwrap();
    assert!(denials(&reopened, "u2").await.is_empty());
    assert_eq!(
        reopened.dashboard().assessment_watermark().await.unwrap(),
        committed + 1,
        "the already-paid sibling publishes; the unverified localization stays personal"
    );
}

#[tokio::test]
async fn incomplete_members_cannot_prove_or_deny_private_source_facts() {
    let (h, github, original) = private_read_world().await;
    for (mode, empty, verify) in [
        ("missing_body", false, false),
        ("missing_body", true, false),
        ("empty_body", true, true),
        ("missing_decision", true, false),
        ("missing_decision", false, false),
        ("missing_rollup", false, false),
        ("missing_conclusion", false, false),
        ("missing_labels", false, false),
        ("missing_branch", false, false),
        ("null_decision", true, true),
    ] {
        let mut snap = original.clone();
        let pr = &mut snap.pull_requests[0];
        if mode.contains("body") && empty {
            pr.facts.body.clear();
        }
        if mode.contains("decision") && empty {
            pr.facts.review_decision = None;
        }
        *github.private_mode.lock().unwrap() = Some(mode);
        if mode == "missing_body" && !empty {
            use crate::github::work::ItemRef;
            let client = reader_client(&h);
            let item = ItemRef::new("acme", "wallet-ui", 201).unwrap();
            let display = client
                .pull_requests(std::slice::from_ref(&item))
                .await
                .unwrap();
            assert!(display.found[&item].body.is_empty());
            assert!(display.found[&item].incomplete);
        }
        let fresh = refresh::reread::assessment_sources(
            &h.state,
            &scope("u2"),
            &snap,
            &[key(201), key(202)].into(),
        )
        .await
        .unwrap();
        assert_eq!(
            fresh.pull_requests.iter().any(|p| p.facts.number == 201),
            verify,
            "{mode} {empty}"
        );
        assert!(fresh.pull_requests.iter().any(|p| p.facts.number == 202));
        assert!(denials(h.db(), "u2").await.is_empty(), "{mode}");
    }
}

#[tokio::test]
async fn authenticated_terminal_history_fences_a_localization_before_snapshot_storage() {
    for q in ["Q2", "Q13", "Q16"] {
        for mode in ["history_child", "history_partial", "history_identity"] {
            check_terminal_receipt(q, mode).await;
        }
        if q != "Q2" {
            check_terminal_receipt(q, "history_terminal").await;
        }
    }
}

#[tokio::test]
async fn incomplete_history_node_preserves_an_independent_parent_transition() {
    for mode in [
        "history_repo_id",
        "history_repo_visibility",
        "history_repo_rename",
        "history_repo_unchanged",
        "history_repo_error_fullDatabaseId",
        "history_repo_error_nameWithOwner",
        "history_repo_error_visibility",
        "history_repo_error_isPrivate",
    ] {
        check_terminal_receipt("Q16", mode).await;
    }
}

#[tokio::test]
async fn numbered_absence_preserves_parent_evidence_for_a_sibling_only_import() {
    for mode in [
        "history_missing_clean",
        "history_missing_id",
        "history_missing_same",
        "history_missing_parent_error",
        "history_missing_signed_mismatch",
    ] {
        check_terminal_receipt("Q13", mode).await;
    }
}

async fn check_terminal_receipt(q: &str, mode: &'static str) {
    use crate::github::work::{ItemRef, ReaderAccess};
    let missing = mode.starts_with("history_missing_");
    let definitive = matches!(mode, "history_terminal" | "history_child")
        || (missing && mode != "history_missing_signed_mismatch");
    let changed = matches!(
        mode,
        "history_repo_id"
            | "history_repo_visibility"
            | "history_repo_rename"
            | "history_missing_id"
            | "history_missing_clean"
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.sqlite");
    let (h, github, mut snap) = private_world_in(Db::open(&path).await.unwrap()).await;
    if missing {
        snap.pull_requests.retain(|p| p.facts.number == 201);
    }
    provisional_reader(&h, &snap).await;
    let scan = h.scanning("u2", snap.scanned_at).await;
    let source = ItemRef::new("acme", "wallet-ui", 202).unwrap();
    let other = ItemRef::new("acme", "wallet-ui", 201).unwrap();
    let client = reader_client(&h).with_access(ReaderAccess::new(
        h.db().clone(),
        DEFAULT_TENANT,
        "u2",
        [
            (source.clone(), Some(42), Some("PRIVATE")),
            (other, Some(42), Some("PRIVATE")),
            (
                ItemRef::new("acme", "unrelated", 202).unwrap(),
                Some(99),
                Some("PRIVATE"),
            ),
        ]
        .into_iter(),
        (mode == "history_missing_signed_mismatch")
            .then(|| (source.clone(), 42))
            .into_iter(),
    ));
    *github.private_mode.lock().unwrap() = Some("scan_overlap");
    let history = async {
        tokio::time::timeout(WAIT, github.overlap.click_read.notified())
            .await
            .unwrap();
        *github.private_mode.lock().unwrap() = Some(mode);
        if q == "Q2" {
            client.reread_pulls(std::slice::from_ref(&source)).await;
        } else if q == "Q16" {
            let authors = ["alice".to_owned()];
            let read = client.authored_pull_requests(
                std::slice::from_ref(&source.repo),
                &[],
                &authors,
                now(),
            );
            if mode != "history_terminal" && !mode.starts_with("history_repo_") {
                read.await.unwrap();
            } else {
                // Drop the scan's history future while its second physical page is blocked.
                tokio::select! {
                    _ = read => panic!("second history page returned"),
                    r = tokio::time::timeout(WAIT, github.overlap.next_history_page.notified()) => r.unwrap(),
                }
            }
        } else {
            client
                .history_details(std::slice::from_ref(&source), &["alice".to_owned()])
                .await
                .unwrap();
        }
        github.overlap.return_click.notify_one();
    };
    let (_, ()) = tokio::join!(h.localize("u2", key(201)), history);
    refresh::cancel(&h.state, &scope("u2"), scan).await.unwrap();
    let reopened = Db::open(&path).await.unwrap();
    let d = reopened.dashboard();
    let denied = d.denied_since(DEFAULT_TENANT, "u2", 0).await.unwrap();
    assert_eq!(denied.contains("github:42#202"), definitive, "{q} {mode}");
    assert_eq!(denied.contains("github:42"), changed, "{mode}");
    assert!(!denied.contains("github:99"));
    assert!(!denied.contains("github:42#201"));
    let row = reader_judgement(&reopened, 201).await;
    assert_eq!(
        row[0].private_request().is_some_and(|p| p.local),
        definitive && !missing && !changed
    );
}

#[tokio::test]
async fn full_scan_change_blocks_a_concurrent_private_localization() {
    let (h, github, snap) = private_read_world().await;
    provisional_reader(&h, &snap).await;
    let dash = h.db().dashboard();
    let published = dash.assessment_watermark().await.unwrap();
    *github.private_mode.lock().unwrap() = Some("scan_overlap");
    let scan = refresh::start(&h.state, &scope("u2"), RefreshTrigger::Manual, false)
        .await
        .unwrap();
    let interleave = async {
        tokio::time::timeout(WAIT, github.overlap.click_read.notified())
            .await
            .unwrap();
        *github.private_mode.lock().unwrap() = Some("changed_scan");
        github.overlap.resume_search.notify_one();
        h.wait_until("u2", scan.id, |s| {
            s.steps.iter().any(|step| {
                step.key == contracts::api::dashboard::ScanStepKey::PrDetails
                    && step.done == Some(2)
            })
        })
        .await;
        github.overlap.return_click.notify_one();
    };
    let (status, ()) = tokio::join!(h.localize("u2", key(201)), interleave);
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        refresh::cancel(&h.state, &scope("u2"), scan.id)
            .await
            .unwrap()
            .state,
        RefreshState::Cancelled
    );
    let pending = reader_judgement(h.db(), 201).await;
    assert!(
        pending[0].private_request().is_some_and(|p| p.local),
        "an old sibling proof cannot authorize localization"
    );
    let past = h.rank_private("u2", &snap).await;
    let (paid, input) = h.claim_input("u2").await;
    h.complete(&paid, succeeded(neutral(&input))).await;
    h.ranked("u2", past).await;
    assert_eq!(
        dash.assessment_watermark().await.unwrap(),
        published,
        "the admitted fallback stays local"
    );
}
#[tokio::test]
async fn cancelling_split_q2_after_material_observation_fences_paid_publication() {
    for mode in ["split_closed", "split_material"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("split.db");
        let (h, github, snap) = private_world_in(Db::open(&path).await.unwrap()).await;
        let run = h.rank_private("u1", &snap).await;
        let (paid, input) = h.claim_input("u1").await;
        assert_eq!(input.items.len(), 2);
        let before = github.queries.lock().unwrap().len();
        *github.private_mode.lock().unwrap() = Some(mode);
        let scope = scope("u1");
        let sources = [key(201), key(202)].into();
        {
            let _guard = h.state.dashboard.readers().writer(&scope).await;
            let recheck = refresh::reread::assessment_sources(&h.state, &scope, &snap, &sources);
            let held = async {
                while github.queries.lock().unwrap().len() < before + 3 {
                    tokio::task::yield_now().await;
                }
            };
            tokio::select! { _=recheck=>panic!("second half held"), done=tokio::time::timeout(Duration::from_secs(3),held)=>done.unwrap() }
        }
        h.complete(&paid, succeeded(neutral(&input))).await;
        assert_eq!(h.ranked("u1", run).await.judged, 2);
        drop(h);
        let reopened = Db::open(&path).await.unwrap();
        let dash = reopened.dashboard();
        assert_eq!(dash.assessment_watermark().await.unwrap(), 0, "{mode}");
        let denied = dash.denied_since(DEFAULT_TENANT, "u1", 0).await.unwrap();
        assert!(denied.contains("github:42#201"));
        assert!(!denied.contains("github:42#202"));
    }
}

#[tokio::test]
async fn authenticated_q16_rename_fences_old_private_repository_before_ranking() {
    verify_history_rename(RenameRead::NamedHistory).await;
}

#[tokio::test]
async fn owner_enumeration_fences_old_private_repository_before_ranking() {
    for read in [RenameRead::OwnerOpen, RenameRead::OwnerHistory] {
        verify_history_rename(read).await;
    }
}

enum RenameRead {
    NamedHistory,
    OwnerHistory,
    OwnerOpen,
}

async fn verify_history_rename(read: RenameRead) {
    use crate::github::work::{ItemRef, ReaderAccess};
    let (h, github, mut snap) = private_read_world().await;
    let mut single = snap.clone();
    single.pull_requests.retain(|p| p.facts.number == 201);
    publish_private(&h, &single).await;
    let dash = h.db().dashboard();
    let watermark = dash.assessment_watermark().await.unwrap();
    set_watermark(&mut snap, watermark);
    let run = h.stored_at("u2", &snap, snap.scanned_at).await;
    let old = ItemRef::new("acme", "wallet-ui", 202).unwrap();
    let unrelated = ItemRef::new("acme", "other", 201).unwrap();
    let class = (!matches!(read, RenameRead::OwnerOpen)).then_some("PRIVATE");
    let client = reader_client(&h).with_access(ReaderAccess::new(
        h.db().clone(),
        DEFAULT_TENANT,
        "u2",
        [
            (old, Some(42), class),
            (unrelated, Some(77), Some("PRIVATE")),
            (
                ItemRef::new("acme", "inactive", 1).unwrap(),
                Some(83),
                Some("PRIVATE"),
            ),
        ]
        .into_iter(),
        std::iter::empty(),
    ));
    let owners = ["acme".to_owned()];
    let authors = ["alice".to_owned()];
    *github.private_mode.lock().unwrap() = Some(match read {
        RenameRead::NamedHistory => "q16_rename",
        _ => "owner_rename",
    });
    match read {
        RenameRead::OwnerOpen => {
            let open = client.enumerate_owners(&owners, &authors).await.unwrap();
            assert!(!open.notes.is_empty());
        }
        RenameRead::OwnerHistory => {
            let history = client
                .authored_pull_requests(&[], &owners, &authors, now())
                .await
                .unwrap();
            assert!(history.repositories.is_empty());
        }
        RenameRead::NamedHistory => {
            client
                .authored_pull_requests(&[repo("wallet-ui")], &[], &authors, now())
                .await
                .unwrap();
        }
    }
    let denied = dash.denied_since(DEFAULT_TENANT, "u2", 0).await.unwrap();
    let mut expected = HashSet::from(["github:42".to_owned()]);
    if !matches!(read, RenameRead::NamedHistory) {
        expected.insert("github:83".to_owned());
    }
    assert_eq!(denied, expected);
    h.rank_stored("u2", run, RankMode::Scan);
    let (old, keys) = paid_ranking(&h, run).await;
    assert!(keys.is_empty() && old.reused == 0);
    assert_eq!(dash.assessment_watermark().await.unwrap(), watermark);
    let floor = dash.reader_generation(DEFAULT_TENANT, "u2").await.unwrap();
    for p in &mut snap.pull_requests {
        p.facts.repo = repo("renamed-wallet");
    }
    let renamed = snap
        .pull_requests
        .iter()
        .map(|p| {
            ItemRef {
                repo: p.facts.repo.clone(),
                number: p.facts.number,
            }
            .pr_key()
            .unwrap()
        })
        .collect();
    *github.private_mode.lock().unwrap() = Some("renamed_grant");
    let item = ItemRef::new("acme", "renamed-wallet", 202).unwrap();
    client
        .pull_requests(std::slice::from_ref(&item))
        .await
        .unwrap();
    assert_eq!(
        client
            .scan_evidence(&item, &item.pr_key().unwrap())
            .0
            .unwrap()
            .q2_generation,
        Some(floor)
    );
    assert_eq!(
        dash.reader_generation(DEFAULT_TENANT, "u2").await.unwrap(),
        floor
    );
    let mut fresh = refresh::reread::assessment_sources(&h.state, &scope("u2"), &snap, &renamed)
        .await
        .unwrap();
    assert_eq!(fresh.pull_requests.len(), 2);
    fresh.private_generation = Some(floor);
    fresh.scanned_at = h.state.dashboard.now();
    for p in &mut fresh.pull_requests {
        p.private_observed_at = Some(fresh.scanned_at);
        p.private_watermark = Some(watermark);
    }
    let run = h.rank_private("u2", &fresh).await;
    let (paid, input) = h.claim_input("u2").await;
    h.complete(&paid, succeeded(neutral(&input))).await;
    assert_eq!(h.ranked("u2", run).await.judged, 2);
    assert_eq!(dash.assessment_watermark().await.unwrap(), watermark + 2);
}

#[tokio::test]
async fn partial_private_recheck_keeps_earlier_physical_batches() {
    let (h, github, mut snap) = private_read_world().await;
    snap.pull_requests = (201..=211).map(|n| extra_private(&snap, n)).collect();
    let needed = (201..=211).map(key).collect();
    for (mode, upper) in [("later_rate", 211), ("split_timeout", 206)] {
        *github.private_mode.lock().unwrap() = Some(mode);
        let scope = scope("u2");
        let read = refresh::reread::assessment_sources(&h.state, &scope, &snap, &needed);
        let budget = crate::github::work::HTTP_TIMEOUT;
        let current = tokio::time::timeout(budget + budget / 3, read)
            .await
            .expect("the shared deadline must expire before the second half's HTTP timeout")
            .unwrap();
        assert_eq!(
            current
                .pull_requests
                .iter()
                .map(|pr| pr.facts.number)
                .collect::<Vec<_>>(),
            (201..upper).collect::<Vec<_>>()
        );
        assert!(denials(h.db(), "u2").await.is_empty());
    }
}

async fn polish_single(h: &Harness, snap: &Snapshot, number: u32) {
    add_user(h.db(), "u3", "carol", 33).await;
    h.link_payer("u3").await;
    h.language("u3", LlmLanguage::Pl).await;
    let mut single = snap.clone();
    single.pull_requests.retain(|pr| pr.facts.number == number);
    let c = h.rank_private("u3", &single).await;
    let (mine, input) = h.claim_input("u3").await;
    assert_eq!(input.items[0].key, key(number));
    assert!(mine.spec.prompt.contains("Polish"));
    h.complete(&mine, succeeded(neutral(&input))).await;
    h.ranked("u3", c).await;
}

#[tokio::test]
async fn newer_denied_source_excludes_older_exact_and_sibling_private_answers() {
    for mode in [
        "partial",
        "partial_field",
        "expire",
        "expire_child",
        "plugin",
        "event",
        "rename",
    ] {
        let (h, github, mut snap) = private_read_world().await;
        publish_private(&h, &snap).await;
        let before = publication(&h).await;
        polish_single(&h, &snap, 202).await;
        let published = publication(&h).await;
        if mode.starts_with("expire") {
            snap.scanned_at = h.state.dashboard.now() - SignedDuration::from_secs(590);
        }
        for p in &mut snap.pull_requests {
            p.private_observed_at = Some(snap.scanned_at);
            p.private_watermark = Some(before);
        }
        hide_fixture_todos(&h, &mut snap).await;
        let b = rank_after_read(&h, &github, &snap, mode).await;
        if mode == "partial_field" {
            assert_eq!(
                h.ranked("u2", b).await.reused,
                2,
                "both earlier authorized answers survive an inconclusive recheck of the newer variant"
            );
            assert!(h.jobs(b).await.is_empty());
            assert_eq!(
                denials(h.db(), "u2").await,
                [db::repo::dashboard::TODO_OPT_OUT.to_owned()].into()
            );
            continue;
        }
        let (status, keys) = paid_ranking(&h, b).await;
        let expected = match mode {
            "expire" => vec![key(202)],
            "expire_child" => vec![],
            _ => vec![key(201)],
        };
        assert_eq!(keys, expected, "{mode}");
        assert_eq!(status.reused, 0);
        if mode == "expire" {
            assert_eq!(
                denials(h.db(), "u2").await,
                [db::repo::dashboard::TODO_OPT_OUT.to_owned()].into()
            );
        }
        check_retained_todos(&h, &snap).await;
        assert_eq!(publication(&h).await, published);
    }
}

/// Complete only admitted jobs, including the zero-send case, and check their exact charge.
async fn paid_ranking(h: &Harness, id: RefreshId) -> (RefreshStatus, Vec<ItemKey>) {
    paid_ranking_with(h, id, |_| {}).await
}

async fn paid_ranking_with(
    h: &Harness,
    id: RefreshId,
    inspect: impl Fn(&JudgeWorkInput),
) -> (RefreshStatus, Vec<ItemKey>) {
    let mut keys = Vec::new();
    let status = loop {
        tokio::select! {
            finished = h.ranked("u2", id) => break finished,
            (job, input) = h.claim_input("u2") => {
                inspect(&input);
                keys.extend(input.items.iter().map(|item| item.key.clone()));
                h.complete(&job, succeeded(neutral(&input))).await;
            }
        }
    };
    let charged = h
        .db()
        .dashboard()
        .sent_totals(
            DEFAULT_TENANT,
            "u2",
            id,
            now() - SignedDuration::from_hours(1),
        )
        .await
        .unwrap();
    assert_eq!(charged.refresh as usize, keys.len());
    assert_eq!(status.judged as usize, keys.len());
    keys.sort();
    (status, keys)
}

async fn rank_after_read(
    h: &Harness,
    github: &Github,
    snap: &Snapshot,
    mode: &'static str,
) -> RefreshId {
    let path = matches!(mode, "plugin" | "event" | "rename");
    *github.private_mode.lock().unwrap() = Some(if path { "denied" } else { mode });
    let id = h.stored_at("u2", snap, snap.scanned_at).await;
    if path {
        missing_private_sibling(h, "u2", mode).await;
    }
    h.rank_stored("u2", id, RankMode::Scan)
}

async fn missing_private_sibling(h: &Harness, user: &str, path: &str) {
    use crate::dashboard::plugin::PrKey;
    use crate::github::work::{ItemRef, WorkError};
    use refresh::event::{EventItems, EventReadError, reread_items};
    let floor = h
        .db()
        .dashboard()
        .reader_generation(DEFAULT_TENANT, user)
        .await
        .unwrap();
    let reader = scope(user);
    let item = ItemRef::new("acme", "wallet-ui", 202).unwrap();
    let pr = PrKey::new(&item.repo, item.number);
    if path == "plugin" {
        assert!(matches!(
            refresh::reread::reread(&h.state, &reader, &[pr].into()).await,
            Err(refresh::reread::RereadError::Incomplete { missing: 1 })
        ));
    } else if path == "rename" {
        h.db()
            .repos()
            .upsert(DEFAULT_TENANT, &item.repo, Some(42))
            .await
            .unwrap();
        let mut delivery = signal(
            ChangeKind::PullRequest,
            repo("renamed-wallet"),
            Some(item.number),
        );
        delivery.action = Some("closed".into());
        delivery.repository.id = Some(42);
        let mut dispatcher = Dispatcher::default();
        let start = Instant::now();
        enqueue(h, &mut dispatcher, start, delivery).await;
        flush(h, &mut dispatcher, start + WINDOW).await;
    } else {
        let pulls = [201, 202, 999].map(|n| {
            let item = ItemRef::new("acme", "wallet-ui", n).unwrap();
            (PrKey::new(&item.repo, n), item)
        });
        // The first delivery names a different repository ID, and the last PR is untracked.
        let items = EventItems {
            pull_repo_ids: [(pulls[0].0.clone(), 43)].into(),
            pulls: pulls.into(),
            ..Default::default()
        };
        let event = reread_items(
            &h.state,
            &reader,
            &items,
            Default::default(),
            Instant::now(),
        )
        .await;
        assert!(matches!(
            event,
            Err(EventReadError::Github(WorkError::ExecutionFailed))
        ));
    }
    let denied = h
        .db()
        .dashboard()
        .denied_since(DEFAULT_TENANT, user, floor)
        .await
        .unwrap();
    assert_eq!(
        denied,
        [key(202).as_str().to_owned(), "github:42#202".into()].into()
    );
}

#[tokio::test]
async fn repeated_private_click_renews_a_pending_request_without_another_charge() {
    for deny_after_renewal in [false, true] {
        let (h, github, mut snap) = private_read_world().await;
        snap.pull_requests.truncate(1);
        *github.private_mode.lock().unwrap() = Some("catalogue");
        let facts = &mut snap.pull_requests[0].facts;
        facts.milestone = crate::dashboard::score::Milestone::Assigned("Spring".into());
        facts.milestone_context.release_tags = Some(vec!["v1.2.3".into()]);
        paid_ranking(&h, h.rank_private("u2", &snap).await).await;
        let dashboard = h.db().dashboard();
        let mut row = reader_judgement(h.db(), 201).await;
        row[0].prompt_version -= 1;
        dashboard
            .save_judgements(DEFAULT_TENANT, "u2", &row)
            .await
            .unwrap();
        snap.issues.push(issue(301, "Unrelated issue"));
        let run = h.rank_private("u2", &snap).await;
        let (first, input) = h.claim_input("u2").await;
        assert_ne!(input.items[0].key, key(201));
        let charged = dashboard
            .sent_today(DEFAULT_TENANT, "u2", now())
            .await
            .unwrap();
        assert_eq!(h.click("u2", key(201)).await.0, StatusCode::ACCEPTED);
        h.db()
            .queue_source_denials(DEFAULT_TENANT, "u2", ["github:77".into()].into())
            .await
            .unwrap()
            .unwrap();
        let first_proof = reader_judgement(h.db(), 201).await[0]
            .private_request()
            .unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(590)).await;
        tokio::time::resume();
        assert_eq!(h.click("u2", key(201)).await.0, StatusCode::ACCEPTED);
        let renewed = reader_judgement(h.db(), 201).await[0]
            .private_request()
            .unwrap();
        assert!(renewed.expires_at > first_proof.expires_at);
        assert!(renewed.generation > first_proof.generation);
        *github.private_mode.lock().unwrap() = Some("omitted");
        assert_eq!(h.click("u2", key(201)).await.0, StatusCode::ACCEPTED);
        assert_eq!(
            reader_judgement(h.db(), 201).await[0]
                .private_request()
                .unwrap()
                .expires_at,
            renewed.expires_at
        );
        if deny_after_renewal {
            h.db()
                .queue_source_denials(DEFAULT_TENANT, "u2", ["github:42".into()].into())
                .await
                .unwrap()
                .unwrap();
        }
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(11)).await;
        tokio::time::resume();
        let expected = if deny_after_renewal {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::ACCEPTED
        };
        assert_eq!(h.click("u2", key(201)).await.0, expected);
        h.complete(&first, succeeded(neutral(&input))).await;
        if !deny_after_renewal {
            let (replacement, input) = h.claim_input("u2").await;
            assert_eq!(input.items.len(), 1);
            assert_eq!(input.items[0].key, key(201));
            h.complete(&replacement, succeeded(neutral(&input))).await;
        }
        assert_eq!(
            h.ranked("u2", run).await.judged,
            1 + u32::from(!deny_after_renewal)
        );
        assert_eq!(
            dashboard
                .sent_today(DEFAULT_TENANT, "u2", now())
                .await
                .unwrap(),
            charged + u32::from(!deny_after_renewal)
        );
    }
}

#[tokio::test]
async fn changed_public_catalogue_target_revokes_pending_paid_request() {
    let (h, github, mut snap) = private_read_world().await;
    snap.pull_requests.retain(|p| p.facts.number == 202);
    let pr = &mut snap.pull_requests[0];
    pr.private = false;
    pr.confirmed_public = true;
    pr.private_observed_at = None;
    pr.facts.milestone = crate::dashboard::score::Milestone::Assigned("Spring".into());
    pr.facts.milestone_context.release_tags = Some(vec!["v1.2.3".into()]);
    pr.facts.milestone_context.reader_access = Some(catalogue_observed(snap.scanned_at));
    *github.private_mode.lock().unwrap() = Some("public_catalogue");
    paid_ranking(&h, h.rank_private("u2", &snap).await).await;
    let dash = h.db().dashboard();
    let mut row = reader_judgement(h.db(), 202).await;
    row[0].prompt_version -= 1;
    dash.save_judgements(DEFAULT_TENANT, "u2", &row)
        .await
        .unwrap();
    snap.issues.push(issue(301, "Unrelated issue"));
    let run = h.rank_private("u2", &snap).await;
    let (job, input) = h.claim_input("u2").await;
    assert_ne!(input.items[0].key, key(202));
    assert_eq!(h.click("u2", key(202)).await.0, StatusCode::ACCEPTED);
    let proof = reader_judgement(h.db(), 202).await[0]
        .private_request()
        .unwrap();
    *github.private_mode.lock().unwrap() = Some("changed_public_catalogue");
    assert_eq!(h.click("u2", key(202)).await.0, StatusCode::NOT_FOUND);
    assert!(
        dash.denied_since(DEFAULT_TENANT, "u2", proof.generation)
            .await
            .unwrap()
            .contains("github:42#202")
    );
    h.complete(&job, succeeded(neutral(&input))).await;
    assert_eq!(h.ranked("u2", run).await.judged, 1);
}

#[tokio::test]
async fn failed_scan_with_unbound_previous_facts_revokes_the_first_paid_grant() {
    let (h, github, mut snap) = private_read_world().await;
    paid_ranking(&h, h.rank_private("u2", &snap).await).await;
    let dash = h.db().dashboard();
    let mut row = reader_judgement(h.db(), 202).await;
    row[0].prompt_version -= 1;
    dash.save_judgements(DEFAULT_TENANT, "u2", &row)
        .await
        .unwrap();
    for pr in &mut snap.pull_requests {
        pr.repository_id = None;
        pr.private_observed_at = None;
    }
    h.stored_at("u2", &snap, snap.scanned_at).await;
    *github.private_mode.lock().unwrap() = Some("first_binding_scan");
    let scan = refresh::start(&h.state, &scope("u2"), RefreshTrigger::Manual, false)
        .await
        .unwrap();
    tokio::time::timeout(WAIT, github.overlap.next_history_page.notified())
        .await
        .unwrap();
    assert_eq!(h.click("u2", key(202)).await.0, StatusCode::ACCEPTED);
    let proof = reader_judgement(h.db(), 202).await[0]
        .private_request()
        .unwrap();
    assert_eq!(proof.repository_id, 42);
    *github.private_mode.lock().unwrap() = Some("failed_binding_scan");
    github.overlap.resume_search.notify_one();
    h.wait_until("u2", scan.id, |s| {
        s.steps.iter().any(|step| {
            step.key == contracts::api::dashboard::ScanStepKey::PrDetails && step.done == Some(2)
        })
    })
    .await;
    github.overlap.return_click.notify_one();
    h.wait_until("u2", scan.id, |s| s.state == RefreshState::Failed)
        .await;
    let denied = dash
        .denied_since(DEFAULT_TENANT, "u2", proof.generation)
        .await
        .unwrap();
    assert!(denied.contains("github:42#202"));
    assert!(!denied.contains("github:42#201"));
    let ranking = h.stored_at("u2", &snap, snap.scanned_at).await;
    assert_reservation_revoked(&h, ranking, proof.generation, "github:42#202").await;
}

#[tokio::test]
async fn partial_reread_replaces_a_queued_private_cold_miss() {
    use crate::dashboard::plugin::PrKey;
    let (h, github, snap) = private_read_world().await;
    let reader = scope("u2");
    let candidates = runtime_candidates(&h.state, "u2", &snap, LlmLanguage::En)
        .await
        .unwrap();
    let slots: Vec<_> = candidates
        .iter()
        .map(|c| {
            h.state
                .dashboard
                .readers()
                .assessment_slot(DEFAULT_TENANT, &c.neutral.as_ref().unwrap().family)
        })
        .collect();
    let claims: Vec<_> = slots
        .iter()
        .map(|s| s.clone().try_claim().unwrap())
        .collect();
    let id = h.rank_private("u2", &snap).await;
    tokio::time::timeout(WAIT, async {
        while !slots.iter().any(|s| s.has_ready_waiter()) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    *github.private_mode.lock().unwrap() = Some("mixed_partial");
    let changed = [PrKey::new(&repo("wallet-ui"), 202)].into();
    assert!(matches!(
        refresh::reread::reread(&h.state, &reader, &changed)
            .await
            .unwrap(),
        refresh::reread::Reread::Written {
            updated: 1,
            closed: 0
        }
    ));
    assert!(denials(h.db(), "u2").await.is_empty());
    drop(claims);
    let (_, keys) = paid_ranking_with(&h, id, |input| {
        if let Some(item) = input.items.iter().find(|i| i.key == key(202)) {
            assert_eq!(item.facts.title, "Indeterminate alias");
        }
    })
    .await;
    assert!(keys.contains(&key(201)));
}

#[tokio::test]
async fn refreshed_queue_drops_a_removed_private_payload() {
    for rename in [false, true] {
        let (h, _, mut snap) = private_read_world().await;
        let independent = &mut snap.pull_requests[1];
        independent.facts.repo.name = "independent".into();
        independent.repository_id = Some(99);
        let mut current = snap.clone();
        current.pull_requests.retain(|p| p.facts.number == 202);
        publish_private(&h, &current).await;
        let published = publication(&h).await;
        set_watermark(&mut snap, published);
        set_watermark(&mut current, published);
        if rename {
            let mut renamed = snap.pull_requests[0].clone();
            renamed.facts.repo.name = "renamed-wallet".into();
            current.pull_requests.push(renamed);
        }
        let reader = scope("u2");
        let readers = h.state.dashboard.readers();
        let candidates = runtime_candidates(&h.state, "u2", &snap, LlmLanguage::En)
            .await
            .unwrap();
        let target = candidates.iter().find(|c| c.item.key == key(201)).unwrap();
        let slot =
            readers.assessment_slot(DEFAULT_TENANT, &target.neutral.as_ref().unwrap().family);
        let claim = slot.clone().try_claim().unwrap();
        let id = h.rank_private("u2", &snap).await;
        // The old payload is in the ranker's queue and cannot reach reservation until we release its slot.
        tokio::time::timeout(WAIT, async {
            while !slot.has_ready_waiter() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        {
            let _guard = readers.writer(&reader).await;
            let marker = if rename { "github:42" } else { "github:42#201" };
            h.db()
                .queue_source_denials(DEFAULT_TENANT, "u2", [marker.into()].into())
                .await
                .unwrap()
                .unwrap();
            h.db()
                .dashboard()
                .replace_current_snapshot(DEFAULT_TENANT, "u2", id, &current)
                .await
                .unwrap();
        }
        drop(claim);
        let (status, keys) = paid_ranking(&h, id).await;
        assert!(!keys.contains(&key(201)), "{keys:?}");
        assert!(rename || keys.is_empty());
        assert_eq!(status.reused, 1);
    }
}

#[tokio::test]
async fn public_localization_survives_private_queue_recheck() {
    let (h, _, mut snap) = private_read_world().await;
    publish_private(&h, &snap).await;
    let mut public_pr = pr(204, "Public localization");
    public_pr.facts.repo = repo("public");
    public_pr.repository_id = Some(99);
    let public_key = public_pr.item_ref().pr_key().unwrap();
    let public = snapshot(vec![public_pr], vec![], vec![]);
    h.rank_all("u1", &public).await;
    h.language("u2", LlmLanguage::Pl).await;
    rank_reader(&h, &public).await;
    snap.scanned_at = h.state.dashboard.now();
    for pr in &mut snap.pull_requests {
        pr.private_observed_at = Some(snap.scanned_at);
    }
    set_watermark(&mut snap, publication(&h).await);
    let mut unknown = pr(205, "Unbound");
    unknown.confirmed_public = false;
    unknown.repository_id = None;
    snap.pull_requests.push(unknown);
    snap.pull_requests.extend(public.pull_requests);
    let id = h.stored_at("u2", &snap, snap.scanned_at).await;
    assert_eq!(
        h.localize("u2", public_key.clone()).await,
        StatusCode::ACCEPTED
    );
    h.rank_stored("u2", id, RankMode::Scan);
    assert_eq!(paid_ranking(&h, id).await.1, [public_key]);
}

#[tokio::test]
async fn paid_click_uses_current_target_evidence_after_the_snapshot_expires() {
    for (mode, expected) in [
        ("catalogue", StatusCode::ACCEPTED),
        ("public_catalogue", StatusCode::ACCEPTED),
        ("expired_public_catalogue", StatusCode::ACCEPTED),
        ("regrant", StatusCode::ACCEPTED),
        ("no_regrant", StatusCode::NOT_FOUND),
        ("stale_observer_repo_denied", StatusCode::ACCEPTED),
        ("late_observer_repo_denied", StatusCode::ACCEPTED),
        ("late_observer_denied", StatusCode::ACCEPTED),
        ("late_observer_child", StatusCode::ACCEPTED),
        ("public_click", StatusCode::ACCEPTED),
        ("public_click_expired", StatusCode::ACCEPTED),
        ("public_click_legacy", StatusCode::ACCEPTED),
        ("public_click_private", StatusCode::NOT_FOUND),
        ("lost_classless_visibility", StatusCode::ACCEPTED),
        ("lost_visibility", StatusCode::ACCEPTED),
        ("observer_visibility", StatusCode::ACCEPTED),
        ("lost_unknown", StatusCode::ACCEPTED),
        ("lost_internal", StatusCode::ACCEPTED),
        ("lost_internal_private_flag", StatusCode::ACCEPTED),
        ("unknown", StatusCode::NOT_FOUND),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let db_path = directory.path().join("access.sqlite");
        let (mut h, github, mut snap) = private_world_in(Db::open(&db_path).await.unwrap()).await;
        snap.pull_requests.retain(|p| p.facts.number == 201);
        if matches!(
            mode,
            "catalogue" | "public_catalogue" | "expired_public_catalogue"
        ) {
            if mode.ends_with("public_catalogue") {
                snap.pull_requests[0].private = false;
                snap.pull_requests[0].confirmed_public = true;
                snap.pull_requests[0].private_observed_at = None;
            }
            *github.private_mode.lock().unwrap() = Some(if mode.ends_with("public_catalogue") {
                "public_catalogue"
            } else {
                mode
            });
            let facts = &mut snap.pull_requests[0].facts;
            facts.milestone = crate::dashboard::score::Milestone::Assigned("Spring".into());
            facts.milestone_context.release_tags = Some(vec!["v1.2.3".into()]);
            facts.milestone_context.reader_access = Some(catalogue_observed(snap.scanned_at));
        }
        paid_ranking(&h, h.rank_private("u2", &snap).await).await;
        let dashboard = h.db().dashboard();
        let mut row = reader_judgement(h.db(), 201).await;
        row[0].prompt_version -= 1;
        dashboard
            .save_judgements(DEFAULT_TENANT, "u2", &row)
            .await
            .unwrap();
        if mode == "unknown" || mode.starts_with("lost_") || mode.contains("observer_") {
            let p = &mut snap.pull_requests[0];
            p.private = false;
            let internal = match mode {
                "lost_internal" => Some("internal"),
                "lost_internal_private_flag" => Some("internal_private_flag"),
                _ => None,
            };
            p.internal_repository_id = internal.map(|_| 42);
            if internal.is_some() {
                *github.private_mode.lock().unwrap() = internal;
            }
            p.repository_id = None;
            p.private_observed_at = None;
        } else if matches!(mode, "regrant" | "no_regrant") {
            h.db()
                .queue_source_denials(DEFAULT_TENANT, "u2", ["github:42".into()].into())
                .await
                .unwrap()
                .unwrap();
        }
        if expected == StatusCode::NOT_FOUND {
            *github.private_mode.lock().unwrap() = Some("omitted");
        }
        if mode.starts_with("public_click") {
            let pr = &mut snap.pull_requests[0];
            pr.private = false;
            pr.confirmed_public = true;
            pr.repository_id = None;
            pr.private_observed_at = None;
            *github.private_mode.lock().unwrap() = Some(if mode == "public_click_private" {
                "granted"
            } else {
                "public_open"
            });
        }
        if mode != "no_regrant" {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(601)).await;
            tokio::time::resume();
        }
        if mode == "public_catalogue" {
            // The catalogue can have a newer authenticated observation than the PR details.
            snap.pull_requests[0].facts.milestone_context.reader_access =
                Some(catalogue_observed(h.state.dashboard.now()));
        }
        let run = h.stored_at("u2", &snap, snap.scanned_at).await;
        let observer = if mode.starts_with("late_observer_") {
            *github.private_mode.lock().unwrap() = Some(mode);
            let state = h.state.clone();
            let before = snap.clone();
            let pending = tokio::spawn(async move {
                refresh::reread::assessment_sources(
                    &state,
                    &scope("u2"),
                    &before,
                    &[key(201)].into(),
                )
                .await
            });
            github.overlap.click_read.notified().await;
            *github.private_mode.lock().unwrap() = Some("granted");
            Some(pending)
        } else {
            None
        };
        let before = github.queries.lock().unwrap().len();
        assert_eq!(h.click("u2", key(201)).await.0, expected, "{mode}");
        if mode == "public_catalogue" {
            assert_eq!(github.queries.lock().unwrap().len(), before + 1);
            assert!(
                reader_judgement(h.db(), 201).await[0]
                    .private_request()
                    .is_some_and(|p| p.local)
            );
        }
        if mode.starts_with("public_click") && expected == StatusCode::ACCEPTED {
            let mut rows = reader_judgement(h.db(), 201).await;
            let stored = &mut rows[0].body["reader_only_rejudge"];
            assert_eq!(stored["visibility"], "PUBLIC");
            assert_eq!(stored["repository_id"], 42);
            if mode == "public_click_legacy" {
                stored.as_object_mut().unwrap().remove("visibility");
                dashboard
                    .save_judgements(DEFAULT_TENANT, "u2", &rows)
                    .await
                    .unwrap();
                *github.private_mode.lock().unwrap() = Some("omitted");
            } else if mode == "public_click_expired" {
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(600)).await;
                tokio::time::resume();
            }
        }
        if mode == "stale_observer_repo_denied" {
            *github.private_mode.lock().unwrap() = Some("repo_denied");
            refresh::reread::assessment_sources(&h.state, &scope("u2"), &snap, &[key(201)].into())
                .await
                .unwrap();
            assert!(denials(h.db(), "u2").await.contains("github:42"), "{mode}");
        }
        if let Some(pending) = observer {
            github.overlap.return_click.notify_one();
            pending.await.unwrap().unwrap();
            let expected = match mode {
                "late_observer_repo_denied" => {
                    [key(201).as_str().to_owned(), "github:42".into()].into()
                }
                "late_observer_denied" => {
                    [key(201).as_str().to_owned(), "github:42#201".into()].into()
                }
                _ => HashSet::new(),
            };
            assert_eq!(denials(h.db(), "u2").await, expected, "{mode}");
        }
        if mode == "observer_visibility" {
            *github.private_mode.lock().unwrap() = Some("internal_private_flag");
            refresh::reread::assessment_sources(&h.state, &scope("u2"), &snap, &[key(201)].into())
                .await
                .unwrap();
            assert!(denials(h.db(), "u2").await.contains("github:42"));
        }
        if mode.starts_with("lost_") {
            if mode == "lost_classless_visibility" {
                snap.pull_requests[0].denial_repository_id = Some(42);
            }
            // An overlapping full scan can commit its older, still-unbound document after a click.
            dashboard
                .replace_current_snapshot(DEFAULT_TENANT, "u2", run, &snap)
                .await
                .unwrap();
            h.state.db = Db::open(&db_path).await.unwrap();
            h.state.dashboard = DashboardHub::testing(
                Clock::starting_at(h.state.dashboard.now()),
                SCAN_LIMIT,
                Arc::new(JudgeRanker),
                Duration::ZERO,
            );
            *github.private_mode.lock().unwrap() = Some(if mode.ends_with("_visibility") {
                "internal_private_flag"
            } else if mode == "lost_unknown" {
                "repo_denied"
            } else {
                "denied"
            });
            let changed =
                crate::dashboard::plugin::PrKey::new(&snap.pull_requests[0].facts.repo, 201);
            let reread = refresh::reread::reread(&h.state, &scope("u2"), &[changed].into()).await;
            if mode.ends_with("_visibility") {
                assert!(reread.is_ok());
                assert!(denials(h.db(), "u2").await.contains("github:42"));
            } else {
                assert!(reread.is_err());
            }
        }
        h.state.db = Db::open(&db_path).await.unwrap();
        h.state.dashboard = DashboardHub::testing(
            Clock::starting_at(h.state.dashboard.now()),
            SCAN_LIMIT,
            Arc::new(JudgeRanker),
            Duration::ZERO,
        );
        h.rank_stored("u2", run, RankMode::Scan);
        let (_, keys) = paid_ranking(&h, run).await;
        let admitted = (expected == StatusCode::ACCEPTED
            && !mode.starts_with("lost_")
            && !mode.ends_with("denied")
            && !matches!(
                mode,
                "observer_visibility" | "public_click_expired" | "public_click_legacy"
            ))
        .then(|| key(201));
        assert_eq!(keys, admitted.as_slice(), "{mode}");
        if matches!(mode, "catalogue" | "public_catalogue") {
            assert_eq!(publication(&h).await, 0);
        }
        if matches!(
            mode,
            "catalogue" | "public_catalogue" | "expired_public_catalogue"
        ) {
            assert_eq!(
                h.jobs(run).await[0].spec.prompt.contains("v1.2.3"),
                mode == "public_catalogue",
                "{mode}"
            );
        }
    }
}

#[tokio::test]
async fn reader_snapshot_takes_precedence_over_a_cached_repository_binding() {
    use crate::github::work::ReaderAccess;
    let (h, github, mut snap) = private_read_world().await;
    let observers = &h.state.dashboard.readers().sources;
    let target = key(201);
    observers
        .checking(DEFAULT_TENANT, "u2", [(&target, None)].into_iter())
        .learn(
            Instant::now() + Duration::from_secs(600),
            [(&target, (42, "PRIVATE"))].into_iter(),
        );
    for pr in &mut snap.pull_requests {
        pr.repository_id = Some(99);
    }
    let run = h.stored_at("u2", &snap, snap.scanned_at).await;
    let reader = observers.track(ReaderAccess::new(
        h.db().clone(),
        DEFAULT_TENANT,
        "u2",
        snap.pull_requests
            .iter()
            .map(|pr| (pr.item_ref(), pr.binding(), pr.binding_class())),
        std::iter::empty(),
    ));
    let query = snap.pull_requests[0].item_ref();
    assert_eq!(
        reader
            .scan_evidence(&query, &target)
            .0
            .unwrap()
            .repository_id,
        99
    );
    *github.private_mode.lock().unwrap() = Some("repo_denied");
    reader_client(&h)
        .with_access(reader)
        .reread_pulls(&[query])
        .await;
    let markers = denials(h.db(), "u2").await;
    assert!(markers.contains("github:99"));
    assert!(!markers.contains("github:42"));
    assert!(markers.contains(key(202).as_str()));
    h.rank_stored("u2", run, RankMode::Scan);
    assert!(paid_ranking(&h, run).await.1.is_empty());
}

#[tokio::test]
async fn repository_denial_after_partial_name_reuse_revokes_the_current_sibling() {
    use crate::dashboard::plugin::PrKey;
    for mode in ["granted", "third_identity", "repo_denied"] {
        let (h, github, mut snap) = private_read_world().await;
        // A first positive binding for the sibling can differ from the stale discovery of PR 201.
        snap.pull_requests
            .iter_mut()
            .find(|p| p.facts.number == 202)
            .unwrap()
            .repository_id = None;
        h.stored_at("u2", &snap, snap.scanned_at).await;
        let changed = |n| [PrKey::new(&snap.pull_requests[0].facts.repo, n)].into();
        *github.private_mode.lock().unwrap() = Some("mixed_reuse");
        refresh::reread::reread(&h.state, &scope("u2"), &changed(202))
            .await
            .unwrap();
        let mixed = read(&h, "u2").await;
        assert_eq!(
            mixed
                .pull_requests
                .iter()
                .map(StoredPr::binding)
                .collect::<Vec<_>>(),
            [Some(42), Some(99)]
        );
        let mut single = mixed.clone();
        single.prs_reread_at = None;
        single.pull_requests.retain(|pr| pr.facts.number == 202);
        single.pull_requests[0].private_observed_at = Some(single.scanned_at);
        publish_private(&h, &single).await;
        rank_reader(&h, &single).await;
        let run = h.stored_at("u2", &mixed, mixed.scanned_at).await;
        assert!(
            reader_judgement(h.db(), 202).await[0]
                .body
                .get("private_import")
                .is_some()
        );
        assert!(h.judgements("u2", &mixed).await.contains_key(&key(202)));
        let dash = h.db().dashboard();
        let floor = dash.reader_generation(DEFAULT_TENANT, "u2").await.unwrap();
        *github.private_mode.lock().unwrap() = Some(mode);
        assert_eq!(
            refresh::reread::reread(&h.state, &scope("u2"), &changed(201))
                .await
                .is_err(),
            mode == "repo_denied"
        );
        let markers = dash
            .denied_since(DEFAULT_TENANT, "u2", floor)
            .await
            .unwrap();
        assert!(markers.contains("github:99"));
        assert_eq!(markers.contains("github:42"), mode != "granted");
        assert!(!markers.contains("github:100"));
        if mode == "repo_denied" {
            assert!(markers.contains(key(202).as_str()));
        }
        assert_reservation_revoked(&h, run, floor, "github:99").await;
        assert!(!h.judgements("u2", &mixed).await.contains_key(&key(202)));
    }
}

#[tokio::test]
async fn owner_rename_during_first_target_check_fences_both_response_orders() {
    use crate::github::work::ReaderAccess;
    for owner_first in [false, true] {
        let (h, github, mut snap) = private_read_world().await;
        snap.pull_requests.truncate(1);
        snap.pull_requests[0].repository_id = None;
        let run = h.stored_at("u2", &snap, snap.scanned_at).await;
        let observers = &h.state.dashboard.readers().sources;
        let target = key(201);
        let check = observers.checking(DEFAULT_TENANT, "u2", [(&target, None)].into_iter());
        let client = reader_client(&h).with_access(observers.track(ReaderAccess::new(
            h.db().clone(),
            DEFAULT_TENANT,
            "u2",
            std::iter::empty(),
            std::iter::empty(),
        )));
        for owner in [owner_first, !owner_first] {
            if owner {
                *github.private_mode.lock().unwrap() = Some("owner_rename");
                client
                    .enumerate_owners(&["acme".into()], &["alice".into()])
                    .await
                    .unwrap();
            } else {
                *github.private_mode.lock().unwrap() = Some("granted");
                let live = refresh::reread::assessment_sources(
                    &h.state,
                    &scope("u2"),
                    &snap,
                    &[target.clone()].into(),
                )
                .await
                .unwrap();
                assert_eq!(live.pull_requests[0].binding(), Some(42));
            }
        }
        let blocked = check.learn(
            Instant::now() + Duration::from_secs(600),
            [(&target, (42, "PRIVATE"))].into_iter(),
        );
        assert!(blocked.contains(&target));
        assert_reservation_revoked(&h, run, 0, "github:42").await;
    }
}

async fn assert_reservation_revoked(h: &Harness, run: RefreshId, floor: i64, marker: &str) {
    let dash = h.db().dashboard();
    let sources = db::repo::dashboard::SendSources {
        groups: [(floor, vec![marker.into()])].into(),
        ..Default::default()
    };
    assert_eq!(
        dash.reserve_sends(
            DEFAULT_TENANT,
            "u2",
            run,
            0,
            JudgeSend {
                private_sources: Some((&sources, &|| true)),
                job_id: JobId::new_random(),
                items: 1,
                sent_at: now(),
                day_start: now()
            },
            SendCaps {
                per_refresh: None,
                per_day: DAILY_CAP
            }
        )
        .await
        .unwrap(),
        SendReservation::SourcesChanged
    );
}

#[tokio::test]
async fn signed_replacement_fences_the_existing_sibling_import() {
    let (h, github, snap) = private_read_world().await;
    let mut single = snap.clone();
    single.pull_requests.truncate(1);
    publish_private(&h, &single).await;
    rank_reader(&h, &single).await;
    assert!(h.judgements("u2", &single).await.contains_key(&key(201)));
    let sibling = snap.pull_requests[1].item_ref();
    let access = crate::github::work::ReaderAccess::new(
        h.db().clone(),
        DEFAULT_TENANT,
        "u2",
        snap.pull_requests
            .iter()
            .map(|pr| (pr.item_ref(), pr.binding(), pr.binding_class())),
        [(sibling.clone(), 88)].into_iter(),
    );
    *github.private_mode.lock().unwrap() = Some("mixed_identity");
    reader_client(&h)
        .with_access(access)
        .reread_pulls(&[sibling])
        .await;
    assert!(h.judgements("u2", &single).await.is_empty());
    assert!(h.judgements("u1", &single).await.contains_key(&key(201)));
}

#[tokio::test]
async fn live_paid_partial_pull_survives_restart_and_renews_without_another_charge() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("partial.sqlite");
    let (mut h, _, mut snap) = private_world_in(Db::open(&path).await.unwrap()).await;
    snap.pull_requests.retain(|p| p.facts.number == 201);
    snap.pull_requests[0].repository_id = None;
    snap.pull_requests[0].private_observed_at = None;
    let run = h.rank_private("u2", &snap).await;
    assert_eq!(paid_ranking(&h, run).await.1, [key(201)]);
    let at = h.state.dashboard.now();
    h.state.db = Db::open(&path).await.unwrap();
    h.state.dashboard = DashboardHub::testing(
        Clock::starting_at(at),
        SCAN_LIMIT,
        Arc::new(JudgeRanker),
        Duration::ZERO,
    );
    assert!(h.judgements("u2", &snap).await.contains_key(&key(201)));
    let mut changed = snap.clone();
    changed.pull_requests[0].facts.title.push('!');
    assert!(h.judgements("u2", &changed).await.is_empty());
    changed = snap.clone();
    changed.pull_requests[0].denial_repository_id = Some(99);
    assert!(h.judgements("u2", &changed).await.is_empty());

    changed = snap.clone();
    changed.pull_requests[0].auto_judge_blocked = true;
    assert!(h.judgements("u2", &changed).await.is_empty());

    h.state.dashboard = DashboardHub::testing(
        Clock::starting_at(at + SignedDuration::from_secs(605)),
        SCAN_LIMIT,
        Arc::new(JudgeRanker),
        Duration::ZERO,
    );
    assert!(h.judgements("u2", &snap).await.is_empty());
    snap.scanned_at = h.state.dashboard.now();
    let rerun = h.rank_private("u2", &snap).await;
    assert!(paid_ranking(&h, rerun).await.1.is_empty());
    assert!(h.judgements("u2", &snap).await.contains_key(&key(201)));
    h.state.dashboard = DashboardHub::testing(
        Clock::starting_at(snap.scanned_at + SignedDuration::from_secs(605)),
        SCAN_LIMIT,
        Arc::new(JudgeRanker),
        Duration::ZERO,
    );
    assert!(h.judgements("u2", &snap).await.is_empty());
    assert!(
        !request_rejudge(&h.state, &scope("u2"), &key(201), true)
            .await
            .unwrap()
    );
    assert!(h.judgements("u2", &snap).await.contains_key(&key(201)));
    h.db()
        .queue_source_denials(DEFAULT_TENANT, "u2", ["github:42#201".to_owned()].into())
        .await
        .unwrap()
        .unwrap();
    assert!(h.judgements("u2", &snap).await.is_empty());
}

#[tokio::test]
async fn repository_denial_on_another_pr_fences_singleton_import_and_paid_publication() {
    for bound in [false, true] {
        check_partial_sibling("repo_denied", bound).await;
    }
    check_partial_sibling("partial", true).await;
}

async fn check_partial_sibling(mode: &'static str, bound: bool) {
    use crate::dashboard::plugin::PrKey;
    let (h, github, mut snap) = private_read_world().await;
    let mut single = snap.clone();
    single.pull_requests.retain(|pr| pr.facts.number == 201);
    publish_private(&h, &single).await;
    let original = publication(&h).await;
    set_watermark(&mut snap, original);
    // A renderable partial sibling from a legacy stored snapshot has no shareable identity.
    let partial = &mut snap.pull_requests[0];
    assert_eq!(partial.facts.number, 201);
    partial.denial_repository_id = bound.then_some(42);
    partial.repository_id = None;
    partial.private_observed_at = None;
    let id = h.stored_at("u2", &snap, snap.scanned_at).await;
    let item = &snap
        .pull_requests
        .iter()
        .find(|p| p.facts.number == 202)
        .unwrap()
        .facts;
    let changed = [PrKey::new(&item.repo, item.number)].into();
    *github.private_mode.lock().unwrap() = Some(mode);
    assert!(matches!(
        refresh::reread::reread(&h.state, &scope("u2"), &changed).await,
        Err(refresh::reread::RereadError::Incomplete { .. })
    ));
    if bound {
        *github.private_mode.lock().unwrap() = Some("granted");
    }
    h.rank_stored("u2", id, RankMode::Scan);
    let (status, keys) = paid_ranking(&h, id).await;
    let expected: Vec<_> = (mode == "partial").then(|| key(201)).into_iter().collect();
    assert_eq!(keys, expected);
    assert_eq!(status.reused, 0);
    assert_eq!(publication(&h).await, original);
}

#[tokio::test]
async fn repository_denial_fences_already_paid_sibling_only_publication_after_rename() {
    for mode in [
        "repo_denied",
        "signed_rename",
        "signed_internal",
        "signed_internal_private_flag",
    ] {
        let (h, github, mut snap) = private_read_world().await;
        let mut previous = snap.clone();
        previous.pull_requests.retain(|pr| pr.facts.number == 202);
        publish_private(&h, &previous).await;
        let watermark = publication(&h).await;
        set_watermark(&mut snap, watermark);
        let run = h.rank_private("u1", &snap).await;
        let (job, input) = h.claim_input("u1").await;
        assert_eq!(input.items.len(), 1);
        assert_eq!(input.items[0].key, key(201));
        *github.private_mode.lock().unwrap() = Some(mode);
        let repository = &snap.pull_requests[0].facts.repo;
        h.db()
            .repos()
            .upsert(DEFAULT_TENANT, repository, Some(42))
            .await
            .unwrap();
        let mut delivery = signal(ChangeKind::PullRequest, repo("renamed-wallet"), Some(202));
        delivery.action = Some("closed".into());
        delivery.repository.id = Some(42);
        let mut dispatcher = Dispatcher::default();
        let start = Instant::now();
        enqueue(&h, &mut dispatcher, start, delivery).await;
        flush(&h, &mut dispatcher, start + WINDOW).await;
        h.complete(&job, succeeded(neutral(&input))).await;
        let status = h.ranked("u1", run).await;
        assert_eq!(status.judged, 1);
        assert_eq!(publication(&h).await, watermark);
    }
}

#[tokio::test]
async fn source_denied_during_paid_job_keeps_the_payers_results_private() {
    for path in ["plugin", "event", "rename"] {
        let (h, github, snap) = private_read_world().await;
        let a = h.rank_private("u1", &snap).await;
        let (job, batch) = h.claim_input("u1").await;
        *github.private_mode.lock().unwrap() = Some("denied");
        missing_private_sibling(&h, "u1", path).await;
        h.complete(&job, succeeded(neutral(&batch))).await;
        assert_eq!(h.ranked("u1", a).await.judged, 2);
        assert_eq!(h.judgements("u1", &snap).await.len(), 2);
        assert_eq!(publication(&h).await, 0);
    }
}

#[tokio::test]
async fn independent_private_manifest_survives_another_alias_error() {
    for mode in [
        "partial",
        "partial_field",
        "timeout",
        "wrong_number",
        "unscoped",
        "plugin",
        "event",
        "rename",
    ] {
        let (h, github, mut snap) = private_read_world().await;
        for pr in &snap.pull_requests {
            let mut single = snap.clone();
            single.pull_requests = vec![pr.clone()];
            publish_private(&h, &single).await;
        }
        if matches!(mode, "plugin" | "event" | "rename") {
            let committed = publication(&h).await;
            set_watermark(&mut snap, committed);
        }
        let watermark = publication(&h).await;
        let b = rank_after_read(&h, &github, &snap, mode).await;
        let denied = matches!(mode, "partial" | "plugin" | "event" | "rename");
        let all_local = matches!(mode, "unscoped" | "timeout");
        let expected = if denied {
            vec![]
        } else if all_local {
            vec![key(201), key(202)]
        } else {
            vec![key(202)]
        };
        if mode == "timeout" {
            // The fake advances Tokio past the real GitHub deadline before the runner starts waiting.
            let started = std::time::Instant::now();
            while h.jobs(b).await.is_empty() {
                assert!(started.elapsed() < WAIT);
                tokio::task::yield_now().await;
            }
        }
        let (status, keys) = paid_ranking(&h, b).await;
        assert_eq!(keys, expected, "{mode}");
        assert_eq!(status.reused, u32::from(!all_local), "{mode}");
        assert_eq!(publication(&h).await, watermark, "{mode}");
    }
}

#[tokio::test]
async fn denied_localization_cannot_reenter_an_active_scan_through_its_watermark() {
    for scanning in [false, true] {
        let (h, github, mut snap) = private_read_world().await;
        publish_private(&h, &snap).await;
        h.language("u2", LlmLanguage::Pl).await;
        hide_fixture_todos(&h, &mut snap).await;
        let b = h.rank_private("u2", &snap).await;
        h.ranked("u2", b).await;
        // The existing English version of 201 also depends on 202. The reader only has points.
        h.language("u2", LlmLanguage::En).await;
        let watermark = publication(&h).await;
        let mut unrelated = pr(203, "Separate public PR");
        unrelated.facts.repo = repo("public");
        unrelated.repository_id = Some(99);
        let public = ItemKey::parse("acme~public~pr~203").unwrap();
        snap.pull_requests.push(unrelated);
        for pr in snap.pull_requests.iter_mut().filter(|p| p.private) {
            pr.private_watermark = Some(watermark);
        }
        let b = if scanning {
            h.scanning("u2", snap.scanned_at).await
        } else {
            h.rank_private("u2", &snap).await
        };
        let active = if scanning {
            None
        } else {
            Some(h.claim_for("u2").await)
        };
        *github.private_mode.lock().unwrap() = Some("partial");
        h.localize("u2", key(201)).await;
        check_retained_todos(&h, &snap).await;
        if scanning {
            // Q2 observed both PRs before the denied click on the previous snapshot. Only its store is delayed.
            h.db()
                .dashboard()
                .store_snapshot(DEFAULT_TENANT, "u2", b, &snap, now())
                .await
                .unwrap();
            h.rank_stored("u2", b, RankMode::Scan);
        }
        let mut active = active;
        let mut judged = HashSet::new();
        for _ in 0..2 {
            let job = match active.take() {
                Some(job) => job,
                None => h.claim_for("u2").await,
            };
            let input = JudgeWorkInput::from_prompt(&job.spec.prompt).unwrap();
            assert_eq!(input.items.len(), 1);
            judged.insert(input.items[0].key.clone());
            h.complete(&job, succeeded(neutral(&input))).await;
        }
        assert_eq!(judged, [key(201), public].into_iter().collect());
        h.ranked("u2", b).await;
        assert_eq!(h.jobs(b).await.len(), 2);
        assert_eq!(
            publication(&h).await,
            watermark + 1,
            "only the independent public job publishes"
        );
    }
}

async fn todo_visibility(h: &Harness, include_todos: bool) {
    let mut settings = crate::dashboard::settings::effective(h.db(), DEFAULT_TENANT, "u2")
        .await
        .unwrap();
    settings.include_todos = include_todos;
    h.db()
        .dashboard()
        .save_settings(DEFAULT_TENANT, "u2", &settings, now())
        .await
        .unwrap();
}

async fn hide_fixture_todos(h: &Harness, snap: &mut Snapshot) {
    snap.todos = vec![todo("Remember this TODO")];
    snap.checked.todo = 1;
    todo_visibility(h, false).await;
}

async fn check_retained_todos(h: &Harness, snap: &Snapshot) {
    todo_visibility(h, true).await;
    let (_, restored) = snapshot::load(&h.state, DEFAULT_TENANT, "u2")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored.todos, snap.todos);
    assert_eq!(restored.checked.todo, snap.checked.todo);
    assert_eq!(restored.todos_state, snap.todos_state);
    todo_visibility(h, false).await;
}

fn extra_private(snap: &Snapshot, number: u32) -> StoredPr {
    let mut pr = snap.pull_requests[0].clone();
    pr.facts.number = number;
    pr.node_id = Some(format!("PR_{number}"));
    pr.facts.title = format!("Changed pull request {number}");
    pr
}

async fn incomplete_private_read(
    h: &Harness,
    user: &str,
    snap: &Snapshot,
    expected: &[u32],
    displaced_repositories: &[i64],
    missing: Option<usize>,
) {
    use crate::dashboard::plugin::PrKey;
    let changed = snap
        .pull_requests
        .iter()
        .map(|p| PrKey::new(&p.facts.repo, p.facts.number))
        .collect();
    let before = read(h, user).await;
    let result = refresh::reread::reread(&h.state, &scope(user), &changed).await;
    if let Some(expected) = missing {
        assert!(
            matches!(result,Err(refresh::reread::RereadError::Incomplete{missing}) if missing==expected),
            "{result:?}"
        );
    } else {
        assert!(
            matches!(
                result,
                Err(refresh::reread::RereadError::Github(
                    crate::github::work::WorkError::PrimaryRateLimit { .. }
                ))
            ),
            "{result:?}"
        );
    }
    let denied = denials(h.db(), user).await;
    assert_eq!(
        denied,
        expected
            .iter()
            .flat_map(|&n| [key(n).as_str().to_owned(), format!("github:42#{n}")])
            .chain(
                displaced_repositories
                    .iter()
                    .map(|id| format!("github:{id}"))
            )
            .collect()
    );
    assert_eq!(
        read(h, user).await,
        before,
        "a partial reread keeps the displayed snapshot"
    );
}

#[tokio::test]
async fn incomplete_private_read_fences_changed_sources_and_keeps_independent_cache_hits() {
    for mode in [
        "mixed_title",
        "mixed_identity",
        "mixed_denied_page",
        "mixed_page",
        "mixed_closed",
        "mixed_partial",
    ] {
        let (h, github, mut snap) = private_read_world().await;
        publish_private(&h, &snap).await;
        let independent = extra_private(&snap, 204);
        let mut single = snap.clone();
        single.pull_requests = vec![independent.clone()];
        publish_private(&h, &single).await;
        if mode == "mixed_title" {
            let partial = &mut snap.pull_requests[1];
            partial.denial_repository_id = partial.repository_id.take();
        }
        let missing = extra_private(&snap, 203);
        snap.pull_requests.extend([missing, independent]);
        let committed = publication(&h).await;
        set_watermark(&mut snap, committed);
        let id = h.stored_at("u2", &snap, snap.scanned_at).await;
        *github.private_mode.lock().unwrap() = Some(mode);
        let changed = mode != "mixed_partial";
        let repository_changed = mode == "mixed_identity";
        incomplete_private_read(
            &h,
            "u2",
            &snap,
            if changed && !repository_changed {
                &[202, 203]
            } else {
                &[203]
            },
            if repository_changed { &[42, 88] } else { &[] },
            match mode {
                "mixed_denied_page" => Some(2),
                "mixed_page" => None,
                _ => Some(1),
            },
        )
        .await;
        h.rank_stored("u2", id, RankMode::Scan);
        let (status, keys) = paid_ranking(&h, id).await;
        let expected = if changed && !repository_changed {
            vec![key(201)]
        } else {
            vec![]
        };
        assert_eq!(keys, expected, "{mode}");
        assert_eq!(
            status.reused,
            if repository_changed {
                0
            } else if changed {
                1
            } else {
                3
            },
            "{mode}"
        );
    }
}

#[tokio::test]
async fn changed_private_sibling_blocks_in_flight_publication_on_incomplete_read() {
    let (h, github, mut snap) = private_read_world().await;
    let missing = extra_private(&snap, 203);
    let mut single = snap.clone();
    single.pull_requests = vec![missing.clone()];
    publish_private(&h, &single).await;
    let watermark = publication(&h).await;
    snap.pull_requests.push(missing);
    let id = h.rank_private("u1", &snap).await;
    let (job, input) = h.claim_input("u1").await;
    assert_eq!(
        input
            .items
            .iter()
            .map(|i| i.key.clone())
            .collect::<HashSet<_>>(),
        [key(201), key(202)].into()
    );
    *github.private_mode.lock().unwrap() = Some("mixed_denied_page");
    incomplete_private_read(&h, "u1", &snap, &[202, 203], &[], Some(2)).await;
    h.complete(&job, succeeded(neutral(&input))).await;
    assert_eq!(h.ranked("u1", id).await.judged, 2);
    assert_eq!(h.judgements("u1", &snap).await.len(), 3);
    assert_eq!(publication(&h).await, watermark);
}

#[tokio::test]
async fn source_access_publish_checks_all_public_batch_inputs() {
    let (h, github) = setup("alice", 1, 5000).await;
    let snap = snapshot(vec![pr(201, "Target"), pr(202, "Sibling")], vec![], vec![]);
    let refresh = h.rank("u1", &snap).await;
    let (job, input) = h.claim_input("u1").await;
    assert_eq!(input.items.len(), 2);
    *github.private_mode.lock().unwrap() = Some("partial");
    missing_private_sibling(&h, "u1", "plugin").await;
    h.complete(&job, succeeded(neutral(&input))).await;
    assert_eq!(h.ranked("u1", refresh).await.judged, 2);
    assert_eq!(h.judgements("u1", &snap).await.len(), 2);
    assert!(h.judgements("u2", &snap).await.is_empty());
}

#[tokio::test]
async fn source_access_reader_checks_public_shared_hits() {
    let (h, github) = setup("alice", 1, 5000).await;
    let snap = snapshot(vec![pr(201, "Target"), pr(202, "Sibling")], vec![], vec![]);
    h.rank_all("u1", &snap).await;
    h.stored("u2", &snap).await;
    *github.private_mode.lock().unwrap() = Some("partial");
    missing_private_sibling(&h, "u2", "plugin").await;
    let stale = read(&h, "u2").await;
    assert!(stale.pull_requests[0].confirmed_public);
    assert!(h.judgements("u2", &stale).await.is_empty());
    h.localize("u2", key(201)).await;
    let imported = h
        .db()
        .dashboard()
        .judgements(DEFAULT_TENANT, "u2", &[key(201)])
        .await
        .unwrap();
    assert!(imported.is_empty());
    assert!(h.judgements("u1", &snap).await.contains_key(&key(202)));
}

#[tokio::test]
async fn source_access_revocation_hides_a_previously_imported_public_answer() {
    let (h, github) = setup("alice", 1, 5000).await;
    let snap = snapshot(vec![pr(202, "Target")], vec![], vec![]);
    h.rank_all("u1", &snap).await;
    let refresh = h.rank("u2", &snap).await;
    assert_eq!(h.ranked("u2", refresh).await.reused, 1);
    let rows = h
        .db()
        .dashboard()
        .judgements(DEFAULT_TENANT, "u2", &[key(202)])
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].job_id.is_none());
    assert!(h.judgements("u2", &snap).await.contains_key(&key(202)));

    *github.private_mode.lock().unwrap() = Some("partial");
    missing_private_sibling(&h, "u2", "plugin").await;
    let stale = read(&h, "u2").await;
    assert!(stale.pull_requests[0].confirmed_public);
    assert!(h.judgements("u2", &stale).await.is_empty());
    assert!(h.localize("u2", key(202)).await.is_client_error());
    assert!(h.jobs(refresh).await.is_empty());
    assert!(h.judgements("u2", &stale).await.is_empty());
    assert!(h.judgements("u1", &snap).await.contains_key(&key(202)));
}

#[tokio::test]
async fn open_issue_event_keeps_unverified_legacy_membership_display_only() {
    for (node, repository) in [(None, Some(42)), (Some("I_1"), None), (None, None)] {
        let (h, _) = setup("alice", 1, 4000).await;
        let mut original = issue(1, "Discovered");
        original.node_id = node.map(str::to_owned);
        original.membership_repository_id = repository;
        original.access = None;
        let mut before = snapshot(vec![], vec![original], vec![]);
        before.checked.issue = 1;
        seed(&h, "u1", &before).await;
        let mut dispatcher = Dispatcher::default();
        let start = Instant::now();
        enqueue(
            &h,
            &mut dispatcher,
            start,
            signal(ChangeKind::Issue, repo("wallet-ui"), Some(1)),
        )
        .await;
        flush(&h, &mut dispatcher, start + WINDOW).await;
        let snapshot = read(&h, "u1").await;
        assert_eq!(snapshot.checked.issue, 1);
        assert_eq!(snapshot.issues[0].facts.title, "Discovered");
        assert!(snapshot.issues[0].access.is_none());
    }
}

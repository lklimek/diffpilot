use std::sync::Mutex;

use axum::{Json, Router, extract::State, http::HeaderMap, routing::post};
use db::repo::github::{ChangeKind, Effect, NewDelivery, Repository, WebhookChange};
use tokio::time::Instant;

use super::*;
use crate::auth::{lock_user, store_sign_in_tokens};
use crate::github::oauth::TokenGrant;
use crate::webhooks::dispatch::Dispatcher;

#[derive(Clone)]
struct Github {
    queries: Arc<Mutex<Vec<String>>>,
    private_mode: Arc<Mutex<Option<&'static str>>>,
    reviewer: &'static str,
    cost: u32,
    remaining: u32,
    throttle_once: Arc<Mutex<Option<Timestamp>>>,
    review_page_cost: Arc<Mutex<Option<u32>>>,
}

async fn answer(
    State(github): State<Github>,
    Json(body): Json<Value>,
) -> Result<(HeaderMap, Json<Value>), StatusCode> {
    let document = body["query"].as_str().unwrap();
    github.queries.lock().unwrap().push(document.to_owned());
    if *github.private_mode.lock().unwrap() == Some("split_timeout")
        && document.contains("pullRequest(number: 201)")
        && document.contains("pullRequest(number: 203)")
    {
        return Err(StatusCode::BAD_GATEWAY);
    }
    Ok(answer_query(&github, &body, document).await)
}

async fn answer_query(github: &Github, body: &Value, document: &str) -> (HeaderMap, Json<Value>) {
    let mut headers = HeaderMap::new();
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
    if document.contains("entries(first: 100, after:")
        && *github.private_mode.lock().unwrap() == Some("mixed_page")
    {
        return (
            headers,
            Json(
                json!({"data":null,"errors":[{"type":"RATE_LIMITED","message":"fixture stack limit"}]}),
            ),
        );
    }
    if !document.contains("a0: repository") {
        let cost = *github.review_page_cost.lock().unwrap();
        if let Some(cost) = cost {
            return (
                headers,
                Json(review_answer(document, &body["variables"], cost)),
            );
        }
        return (
            headers,
            Json(json!({"errors": [{"type": "NOT_FOUND", "message": "no review fixture"}]})),
        );
    }
    let mut data = json!({"rateLimit": {
        "cost": github.cost, "remaining": github.remaining, "resetAt": "2099-01-01T00:00:00Z"
    }});
    let fixtures: Vec<Value> = serde_json::from_str(include_str!(
        "../../../../../../fixtures/dashboard/github/pull-requests.json"
    ))
    .unwrap();
    let mode = *github.private_mode.lock().unwrap();
    if mode == Some("split_timeout") {
        tokio::time::pause();
        tokio::time::advance(crate::github::work::HTTP_TIMEOUT / 2 + Duration::from_secs(1)).await;
        tokio::time::resume();
        if document.contains("pullRequest(number: 203)") {
            std::future::pending::<()>().await;
        }
    }
    if mode == Some("timeout") {
        tokio::time::pause();
        tokio::time::advance(crate::github::work::HTTP_TIMEOUT + Duration::from_secs(1)).await;
        tokio::time::resume();
        std::future::pending::<()>().await;
    }
    if *github.private_mode.lock().unwrap() == Some("expire") {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(12)).await;
        tokio::time::resume();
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
            pr["baseRepository"] = json!({"nameWithOwner": "acme/wallet-ui", "isPrivate": false,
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
            if let Some(mode) = *github.private_mode.lock().unwrap() {
                if mode == "denied"
                    || (matches!(mode, "partial" | "split_timeout") && number == 202)
                {
                    data[format!("a{i}")] = Value::Null;
                    continue;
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
                pr["author"] = json!({"__typename":"User","login":"alice"});
                pr["milestone"] = Value::Null;
                pr["reviewRequests"] = json!({"totalCount":0,"nodes":[]});
                if mode.starts_with("mixed_") {
                    if number == 203 {
                        data[format!("a{i}")] = Value::Null;
                        continue;
                    }
                    if number == 201 && mode == "mixed_page" {
                        pr["stackEntry"] = json!({"position":1,"stack":{"id":"stack","baseRefName":"main","size":2,
                            "entries":{"nodes":[],"pageInfo":{"hasNextPage":true,"endCursor":"cursor"}}}});
                    }
                    if number == 202 {
                        match mode {
                            "mixed_closed" => pr["state"] = json!("CLOSED"),
                            "mixed_identity" => pr["baseRepository"]["fullDatabaseId"] = json!(88),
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
                if mode == "changed" && number == 202 {
                    pr["title"] = json!("Edited on GitHub");
                }
            }
            json!({"pullRequest": pr})
        } else {
            json!({"issue": {"state": "OPEN", "title": "Changed issue", "body": "new body",
                "author": {"login":"bob"}, "createdAt": "2026-11-01T00:00:00Z",
                "updatedAt": "2026-11-18T08:55:00Z", "labels": {"nodes": [{"name":"bug"}]},
                "assignees": {"nodes": []}, "comments": {"totalCount": 7},
                "milestone": null, "repository": {"isPrivate": true} }})
        };
        data[format!("a{i}")] = value;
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
    let github = Github {
        queries: Arc::default(),
        private_mode: Arc::default(),
        reviewer,
        cost,
        remaining,
        throttle_once: Arc::default(),
        review_page_cost: Arc::default(),
    };
    let app = Router::new()
        .route("/graphql", post(answer))
        .with_state(github.clone());
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", socket.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let h = harness_with_url(&url).await;
    h.db()
        .dashboard()
        .save_settings(
            DEFAULT_TENANT,
            "u1",
            &DashboardSettings {
                enumerate_owners: vec!["acme".into()],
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

async fn sign_in(h: &Harness, user: &str) {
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

async fn publish_private(h: &Harness, snap: &Snapshot) {
    let a = h.rank_private("u1", snap).await;
    h.serve(|i| succeeded(neutral(i))).await;
    h.ranked("u1", a).await;
}

async fn private_read_world() -> (Harness, Github, Snapshot) {
    let (h, github) = setup("alice", 1, 5000).await;
    *github.private_mode.lock().unwrap() = Some("granted");
    h.link_payer("u2").await;
    let mut snap = refresh::reread::assessment_sources(
        &h.state,
        &scope("u1"),
        &private_pair(h.state.dashboard.now()),
        &[key(201), key(202)].into_iter().collect(),
    )
    .await
    .unwrap()
    .current;
    assert_eq!(snap.pull_requests.len(), 2);
    snap.scanned_at = h.state.dashboard.now();
    for p in &mut snap.pull_requests {
        assert!(p.private);
        p.private_observed_at = Some(snap.scanned_at);
        p.private_watermark = Some(0);
    }
    (h, github, snap)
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
        let published = h.db().dashboard().assessment_watermark().await.unwrap();
        if !allowed {
            let (mine, batch) = h.claim_input("u2").await;
            assert_eq!(batch.items.len(), 2, "{mode}");
            assert!(h.judgements("u2", &reader).await.is_empty());
            h.complete(&mine, succeeded(neutral(&batch))).await;
        }
        let end = h.ranked("u2", b).await;
        assert_eq!(
            end.judged,
            if allowed { independent as u32 } else { 2 },
            "{mode}"
        );
        assert_eq!(end.reused, if allowed { 2 } else { 0 }, "{mode}");
        assert_eq!(
            h.db().dashboard().assessment_watermark().await.unwrap(),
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
    for mode in ["granted", "denied", "timeout", "rate", "partial_field"] {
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
        assert!(h.judgements("u2", &snap).await[&key(202)].missing_language);
        polish_single(&h, &snap, 202).await;
        *github.private_mode.lock().unwrap() = Some(mode);
        if mode == "rate" {
            *github.throttle_once.lock().unwrap() = Some(now() + SignedDuration::from_secs(60));
        }
        let generation = h.db().dashboard().denial_generation().await.unwrap();
        let before = github.queries.lock().unwrap().len();
        h.localize("u2", key(202)).await;
        assert_eq!(
            h.db().dashboard().denial_generation().await.unwrap() > generation,
            mode == "denied",
            "{mode}"
        );
        if !granted {
            let (mine, input) = h.claim_input("u2").await;
            h.complete(&mine, succeeded(neutral(&input))).await;
        }
        h.ranked("u2", b).await;
        assert_eq!(h.jobs(b).await.len(), usize::from(!granted));
        assert_eq!(github.queries.lock().unwrap().len() - before, 1);
        assert!(h.judgements("u2", &snap).await[&key(202)].text.is_some());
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
    for mode in ["partial", "expire", "plugin", "event", "rename"] {
        let (h, github, mut snap) = private_read_world().await;
        publish_private(&h, &snap).await;
        let before = h.db().dashboard().assessment_watermark().await.unwrap();
        polish_single(&h, &snap, 202).await;
        let published = h.db().dashboard().assessment_watermark().await.unwrap();
        if mode == "expire" {
            snap.scanned_at = h.state.dashboard.now() - SignedDuration::from_secs(590);
        }
        for p in &mut snap.pull_requests {
            p.private_observed_at = Some(snap.scanned_at);
            p.private_watermark = Some(before);
        }
        hide_fixture_todos(&h, &mut snap).await;
        let b = rank_after_read(&h, &github, &snap, mode).await;
        let (mine, input) = h.claim_input("u2").await;
        assert_eq!(input.items.len(), 2);
        assert!(h.judgements("u2", &snap).await.is_empty());
        h.complete(&mine, succeeded(neutral(&input))).await;
        assert_eq!(h.ranked("u2", b).await.reused, 0);
        check_retained_todos(&h, &snap).await;
        assert_eq!(
            h.db().dashboard().assessment_watermark().await.unwrap(),
            published
        );
    }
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
    let dashboard = h.db().dashboard();
    let denied = dashboard
        .denied_since(DEFAULT_TENANT, user, 0)
        .await
        .unwrap();
    assert_eq!(denied, [key(202).as_str().to_owned()].into());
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
        assert_eq!(h.db().dashboard().assessment_watermark().await.unwrap(), 0);
    }
}

#[tokio::test]
async fn independent_private_manifest_survives_another_alias_error() {
    for mode in [
        "partial",
        "partial_field",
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
            let committed = h.db().dashboard().assessment_watermark().await.unwrap();
            for pr in &mut snap.pull_requests {
                pr.private_watermark = Some(committed);
            }
        }
        let b = rank_after_read(&h, &github, &snap, mode).await;
        let (mine, input) = h.claim_input("u2").await;
        let expected = if mode == "unscoped" {
            vec![key(201), key(202)]
        } else {
            vec![key(202)]
        };
        let keys: Vec<_> = input.items.iter().map(|i| i.key.clone()).collect();
        assert_eq!(keys, expected, "{mode}");
        h.complete(&mine, succeeded(neutral(&input))).await;
        assert_eq!(
            h.ranked("u2", b).await.reused,
            u32::from(mode != "unscoped"),
            "{mode}"
        );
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
        let watermark = h.db().dashboard().assessment_watermark().await.unwrap();
        let mut unrelated = pr(203, "Separate public PR");
        unrelated.confirmed_public = true;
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
        assert_eq!(judged, [key(201), key(203)].into_iter().collect());
        h.ranked("u2", b).await;
        assert_eq!(h.jobs(b).await.len(), 2);
        assert_eq!(
            h.db().dashboard().assessment_watermark().await.unwrap(),
            watermark + 1,
            "only the independent public job publishes"
        );
    }
}

async fn todo_visibility(h: &Harness, include_todos: bool) {
    let settings = DashboardSettings {
        include_todos,
        ..Default::default()
    };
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
    pr.facts.title = format!("Changed pull request {number}");
    pr
}

#[tokio::test]
async fn private_recheck_keeps_completed_half_when_the_next_half_times_out() {
    let (h, github, mut snap) = private_read_world().await;
    snap.pull_requests = (201..=204)
        .map(|number| extra_private(&snap, number))
        .collect();
    let requested = (201..=204).map(key).collect();
    *github.private_mode.lock().unwrap() = Some("split_timeout");
    let before = github.queries.lock().unwrap().len();
    let read = refresh::reread::assessment_sources(&h.state, &scope("u2"), &snap, &requested)
        .await
        .unwrap();
    assert_eq!(github.queries.lock().unwrap().len() - before, 3);
    assert_eq!(
        read.current
            .pull_requests
            .iter()
            .map(|pr| pr.facts.number)
            .collect::<Vec<_>>(),
        [201]
    );
    assert_eq!(read.denied, [key(202)].into());
}

async fn incomplete_private_read(
    h: &Harness,
    user: &str,
    snap: &Snapshot,
    expected: &[u32],
    page_failure: bool,
) {
    use crate::dashboard::plugin::PrKey;
    let changed = snap
        .pull_requests
        .iter()
        .map(|p| PrKey::new(&p.facts.repo, p.facts.number))
        .collect();
    let before = read(h, user).await;
    let result = refresh::reread::reread(&h.state, &scope(user), &changed).await;
    if page_failure {
        assert!(
            matches!(
                result,
                Err(refresh::reread::RereadError::Github(
                    crate::github::work::WorkError::PrimaryRateLimit { .. }
                ))
            ),
            "{result:?}"
        );
    } else {
        assert!(
            matches!(
                result,
                Err(refresh::reread::RereadError::Incomplete { missing: 1 })
            ),
            "{result:?}"
        );
    }
    let denied = h
        .db()
        .dashboard()
        .denied_since(DEFAULT_TENANT, user, 0)
        .await
        .unwrap();
    assert_eq!(
        denied,
        expected
            .iter()
            .map(|&n| key(n).as_str().to_owned())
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
        let missing = extra_private(&snap, 203);
        snap.pull_requests.extend([missing, independent]);
        let committed = h.db().dashboard().assessment_watermark().await.unwrap();
        for p in &mut snap.pull_requests {
            p.private_watermark = Some(committed);
        }
        let id = h.stored_at("u2", &snap, snap.scanned_at).await;
        *github.private_mode.lock().unwrap() = Some(mode);
        let changed = mode != "mixed_partial";
        incomplete_private_read(
            &h,
            "u2",
            &snap,
            if changed { &[202, 203] } else { &[203] },
            mode == "mixed_page",
        )
        .await;
        h.rank_stored("u2", id, RankMode::Scan);
        let expected = if changed { 3 } else { 1 };
        let mut sends = 0;
        while sends < expected {
            let (job, input) = h.claim_input("u2").await;
            sends += input.items.len() as u32;
            assert!(input.items.iter().all(|i| i.key != key(204)));
            h.complete(&job, succeeded(neutral(&input))).await;
        }
        let status = h.ranked("u2", id).await;
        assert_eq!((status.judged, status.reused), (expected, 4 - expected));
    }
}

#[tokio::test]
async fn changed_private_sibling_blocks_in_flight_publication_on_incomplete_read() {
    let (h, github, mut snap) = private_read_world().await;
    let missing = extra_private(&snap, 203);
    let mut single = snap.clone();
    single.pull_requests = vec![missing.clone()];
    publish_private(&h, &single).await;
    let watermark = h.db().dashboard().assessment_watermark().await.unwrap();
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
    *github.private_mode.lock().unwrap() = Some("mixed_closed");
    incomplete_private_read(&h, "u1", &snap, &[202, 203], false).await;
    h.complete(&job, succeeded(neutral(&input))).await;
    assert_eq!(h.ranked("u1", id).await.judged, 2);
    assert_eq!(h.judgements("u1", &snap).await.len(), 3);
    assert_eq!(
        h.db().dashboard().assessment_watermark().await.unwrap(),
        watermark
    );
}

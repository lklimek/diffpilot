//! Dashboard plug-ins over the dashboard world (ADR-022): PR Hygiene statements on work items, the Ready to merge
//! cross-check (held, agreeing, uncovered, stale, off), whose move it is for Waiting on others, presence from
//! dashboard reads, and the targeted re-read of changed pull requests (details query only, no search), alone and
//! driven by the poller.

use std::collections::HashSet;

use contracts::api::dashboard::{AwaitingReason, PluginState};

use crate::dashboard::plugin::pr_hygiene::PrHygiene;
use crate::dashboard::plugin::{PluginHost, PrKey, Timing};
use crate::dashboard::refresh::reread::{Reread, reread};
use crate::dashboard::score::ReviewDecision;
use crate::dashboard::snapshot::{self, Snapshot};
use crate::test_support::pr_hygiene::{FakePrHygiene, record};

use super::*;

const NC_476: &str = "acme/node-client";

/// A fresh generation time on the world's clock.
const GENERATED: &str = "2026-11-18T08:59:00Z";

pub(super) fn with_plugin(w: &mut World, fake: &FakePrHygiene, timing: Timing) {
    w.state.plugins = PluginHost::new(
        vec![Arc::new(PrHygiene::new(fake.url.clone()).expect("plugin"))],
        timing,
    );
}

async fn raw_summary(w: &World) -> Value {
    let answer = w.send("GET", "/api/v1/dashboard", ALICE, &[]).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    answer.body
}

fn ready_ids(summary: &DashboardSummary) -> Vec<&str> {
    summary
        .snapshot
        .as_ref()
        .expect("snapshot")
        .ready_to_merge
        .iter()
        .map(|r| r.id.as_str())
        .collect()
}

/// The stored snapshot of alice, as written (TODOs and hidden mentions included).
pub(super) async fn stored(w: &World) -> (RefreshId, Snapshot) {
    let (record, document) = w
        .state
        .db
        .dashboard()
        .latest_snapshot::<Value>(DEFAULT_TENANT, "u1")
        .await
        .expect("read")
        .expect("snapshot");
    (record.id, snapshot::readable(document).expect("readable"))
}

pub(super) async fn write(w: &World, id: RefreshId, snapshot: &Snapshot) {
    w.state
        .db
        .dashboard()
        .replace_current_snapshot(DEFAULT_TENANT, "u1", id, snapshot)
        .await
        .expect("write");
}

pub(super) fn pr_mut<'a>(
    snapshot: &'a mut Snapshot,
    repo: &str,
    number: u32,
) -> &'a mut snapshot::StoredPr {
    snapshot
        .pull_requests
        .iter_mut()
        .find(|pr| {
            format!("{}/{}", pr.facts.repo.owner, pr.facts.repo.name) == repo
                && pr.facts.number == number
        })
        .expect("pull request")
}

pub(super) async fn github_log(w: &World) -> Vec<Value> {
    http()
        .get(format!("{}/_fake/dashboard/requests", w.github))
        .send()
        .await
        .expect("log")
        .json()
        .await
        .expect("json")
}

#[tokio::test]
async fn without_a_plugin_the_wire_and_ready_to_merge_are_unchanged_and_nobody_is_tracked() {
    let w = world().await;
    w.refreshed().await;
    let body = raw_summary(&w).await;
    assert!(body.get("plugins").is_none(), "{body}");
    let items = w.items("").await;
    assert!(items.items.iter().all(|i| i.plugin_notes.is_empty()));
    let page = w.send("GET", "/api/v1/dashboard/items", ALICE, &[]).await;
    assert!(
        page.body["items"]
            .as_array()
            .expect("items")
            .iter()
            .all(|i| i.get("plugin_notes").is_none())
    );
    assert!(w.state.plugins.active_users().is_empty());
}

#[tokio::test]
async fn a_current_statement_holds_a_pull_request_out_of_ready_to_merge_and_notes_its_work_item() {
    let mut w = world().await;
    w.refreshed().await;
    assert_eq!(ready_ids(&w.summary(ALICE).await), ["NC-476"]);
    let fake = FakePrHygiene::start(
        GENERATED,
        vec![record(
            NC_476,
            476,
            Some("waiting-self-review"),
            "Author must post /self-reviewed 1a2b3c",
        )],
    )
    .await;
    with_plugin(&mut w, &fake, Timing::default());
    let before = w.summary(ALICE).await;
    assert_eq!(before.plugins[0].state, PluginState::Waiting);
    assert_eq!(
        w.state.plugins.active_users(),
        [(DEFAULT_TENANT.to_owned(), "u1".to_owned())],
        "a summary read marks its reader active"
    );
    w.state.plugins.poll_once(w.state.dashboard.now()).await;

    let summary = w.summary(ALICE).await;
    assert_ne!(
        summary.revision, before.revision,
        "new statements change the revision"
    );
    assert_eq!(summary.plugins[0].state, PluginState::Current);
    let meta = summary.snapshot.as_ref().expect("snapshot");
    assert!(meta.ready_to_merge.is_empty(), "held back");
    assert!(
        meta.awaiting.iter().all(|a| a.id != "NC-476"),
        "ready to merge, held back: merging is the user's move, not waiting on others"
    );
    let items = w.items("").await;
    let noted: Vec<_> = items
        .items
        .iter()
        .filter(|i| !i.plugin_notes.is_empty())
        .map(|i| i.id.as_str())
        .collect();
    assert_eq!(noted, ["NC-476"], "only the covered pull request");
    let note = &items
        .items
        .iter()
        .find(|i| i.id == "NC-476")
        .expect("item")
        .plugin_notes[0];
    assert_eq!(
        (note.source.as_str(), note.summary.as_deref()),
        ("PR Hygiene", Some("Author must post /self-reviewed 1a2b3c"))
    );

    let mut prs = fake.prs();
    prs["prs"][0]["engine_state"] = json!("ready-to-merge");
    fake.set_prs(prs);
    w.state.plugins.poll_once(w.state.dashboard.now()).await;
    let agreed = w.summary(ALICE).await;
    assert_eq!(ready_ids(&agreed), ["NC-476"], "the engine agrees");

    fake.set_prs(json!({"generated_at": GENERATED, "stale_repos": [],
        "prs": [record("acme/node-client", 482, Some("waiting-author"), "Fix it")]}));
    w.state.plugins.poll_once(w.state.dashboard.now()).await;
    assert_eq!(ready_ids(&w.summary(ALICE).await), ["NC-476"], "uncovered");

    fake.set_prs(
        json!({"generated_at": GENERATED, "stale_repos": ["acme/node-client"],
        "prs": [record(NC_476, 476, Some("waiting-author"), "Fix it")]}),
    );
    w.state.plugins.poll_once(w.state.dashboard.now()).await;
    assert_eq!(
        ready_ids(&w.summary(ALICE).await),
        ["NC-476"],
        "stale repository"
    );

    fake.set_prs(
        json!({"generated_at": "2026-11-18T07:00:00Z", "stale_repos": [],
        "prs": [record(NC_476, 476, Some("waiting-author"), "Fix it")]}),
    );
    w.state.plugins.poll_once(w.state.dashboard.now()).await;
    let old = w.summary(ALICE).await;
    assert_eq!(ready_ids(&old), ["NC-476"], "data older than an hour");
    assert_eq!(old.plugins[0].state, PluginState::Stale);

    fake.set_prs(json!({"generated_at": GENERATED, "stale_repos": [],
        "prs": [record(NC_476, 476, Some("waiting-author"), "Fix it")]}));
    fake.set_status(Some(StatusCode::SERVICE_UNAVAILABLE));
    let timing = Timing {
        stale_after: Duration::from_millis(100),
        ..Timing::default()
    };
    with_plugin(&mut w, &fake, timing);
    w.state.plugins.poll_once(w.state.dashboard.now()).await;
    assert_eq!(
        ready_ids(&w.summary(ALICE).await),
        ["NC-476"],
        "a failing source"
    );
}

#[tokio::test]
async fn internal_repository_keeps_its_reader_milestone_score_across_rereads() {
    for internal_private_flag in [false, true] {
        check_internal_milestone_score(internal_private_flag).await;
    }
}

async fn reread_catalogue(w: &World, key: PrKey, missing_identity: bool) {
    let changed = HashSet::from([key]);
    if missing_identity {
        *w.gate.partial_q2.lock().unwrap() = Some("identity");
        reread(&w.state, &alice(), &changed).await.unwrap();
        *w.gate.partial_q2.lock().unwrap() = None;
    }
    reread(&w.state, &alice(), &changed).await.unwrap();
}

async fn check_internal_milestone_score(internal_private_flag: bool) {
    let w = world_with_fixture("repositories.json", |repos| {
        let repo = repos
            .iter_mut()
            .find(|r| r["nameWithOwner"] == "acme/platform")
            .unwrap();
        repo["visibility"] = json!("INTERNAL");
        repo["isPrivate"] = json!(internal_private_flag);
    })
    .await;
    w.refreshed().await;
    let (record, mut document) = snapshot::load(&w.state, DEFAULT_TENANT, "u1")
        .await
        .unwrap()
        .unwrap();
    let id = record.id;
    let rules = crate::dashboard::score::ScoreRules::new(&document.own_login, &document.settings);
    let at = document.scanned_at;
    let score = |pr: &snapshot::StoredPr| {
        crate::dashboard::score::score_pr(&rules, &pr.facts, None, at)
            .unwrap()
            .score
            .parts
            .into_iter()
            .find(|p| p.component == contracts::api::dashboard::ScoreComponent::MilestoneBonus)
            .unwrap()
            .points_tenths
    };
    let scanned = pr_mut(&mut document, "acme/platform", 1203);
    let catalogue = scanned.facts.milestone_context.clone();
    let points = score(scanned).expect("the authenticated catalogue maps the PR milestone");
    let original = document.clone();
    for ((old_internal, old_public, keep), gap) in [
        (Some(43), false, true),
        (Some(123), false, false),
        (None, false, false),
        (None, true, false),
    ]
    .into_iter()
    .flat_map(|case| [(case, false), (case, true)])
    {
        document = original.clone();
        let target = pr_mut(&mut document, "acme/platform", 1203);
        assert_eq!(target.internal_repository_id, Some(43));
        assert!(
            target.repository_id.is_none()
                && !target.confirmed_public
                && target.private_observed_at.is_none()
        );
        target.internal_repository_id = old_internal;
        target.confirmed_public = old_public;
        target.repository_id = old_public.then_some(43);
        target.facts.milestone_context = catalogue.clone();
        let key = PrKey::new(&target.facts.repo, 1203);
        assert_eq!(score(target), Some(points));
        write(&w, id, &document).await;
        reread_catalogue(&w, key, gap).await;
        document = stored(&w).await.1;
        if old_internal == Some(123) {
            assert!(
                !document
                    .pull_requests
                    .iter()
                    .any(|pr| pr.facts.number == 1203)
            );
        } else {
            let target = pr_mut(&mut document, "acme/platform", 1203);
            assert_eq!(score(target), keep.then_some(points));
        }
    }
}

#[tokio::test]
async fn reread_keeps_reader_catalogue_for_unchanged_identity_and_visibility() {
    let w = world().await;
    w.refreshed().await;
    let (id, mut document) = stored(&w).await;
    let item = PrKey::new(
        &RepoRef {
            owner: "acme".into(),
            name: "platform".into(),
        },
        1203,
    );
    let original = document.clone();
    for ((old_public, old_repo, source_id, keep), withheld, gap) in [
        (true, Some(43), Some(43), true),
        (false, Some(43), None, false),
        (true, Some(43), None, true),
        (true, Some(123), Some(123), false),
        (true, None, None, false),
    ]
    .into_iter()
    .flat_map(|case| {
        [
            (case, false, false),
            (case, true, false),
            (case, false, true),
            (case, true, true),
        ]
    }) {
        document = original.clone();
        let target = pr_mut(&mut document, "acme/platform", 1203);
        assert!(target.confirmed_public);
        target.confirmed_public = old_public && !withheld;
        target.private = !old_public;
        target.auto_judge_blocked = withheld;
        target.withheld_catalogue_repository_id = old_repo.filter(|_| withheld);
        target.repository_id = old_repo.filter(|_| !withheld);
        assert_eq!(target.binding(), target.repository_id);
        target.facts.milestone_context.public_repository_id = source_id;
        target.facts.milestone_context.milestone_titles = Some(vec!["old catalogue".into()]);
        write(&w, id, &document).await;
        reread_catalogue(&w, item.clone(), gap).await;
        document = stored(&w).await.1;
        if !withheld && old_repo == Some(123) {
            assert!(
                !document
                    .pull_requests
                    .iter()
                    .any(|pr| pr.facts.number == 1203)
            );
            continue;
        }
        let target = pr_mut(&mut document, "acme/platform", 1203);
        assert!(target.confirmed_public);
        assert_eq!(
            target.facts.milestone_context.milestone_titles.is_some(),
            keep
        );
        assert_eq!(
            target.facts.milestone_context.public_repository_id,
            source_id.filter(|_| keep)
        );
    }
}

#[tokio::test]
async fn a_change_signal_rereads_only_the_changed_pull_requests_with_the_details_query() {
    let w = world().await;
    w.refreshed().await;
    let (id, mut tampered) = stored(&w).await;
    pr_mut(&mut tampered, "acme/wallet-ui", 320).facts.title = "stale title".to_owned();
    pr_mut(&mut tampered, "acme/node-client", 482).facts.title = "stale too".to_owned();
    let mut merged = pr_mut(&mut tampered, "acme/wallet-ui", 320).clone();
    merged.facts.repo = RepoRef {
        owner: "acme".to_owned(),
        name: "platform".to_owned(),
    };
    merged.facts.number = 1190;
    tampered.pull_requests.push(merged);
    write(&w, id, &tampered).await;
    let relations = pr_mut(&mut tampered, "acme/wallet-ui", 320)
        .facts
        .relations
        .clone();
    let before = github_log(&w).await.len();
    let revision = w.summary(ALICE).await.revision;

    let changed = HashSet::from([
        PrKey::new(
            &RepoRef {
                owner: "ACME".to_owned(),
                name: "wallet-ui".to_owned(),
            },
            320,
        ),
        PrKey::new(
            &RepoRef {
                owner: "acme".to_owned(),
                name: "platform".to_owned(),
            },
            1190,
        ),
    ]);
    let done = reread(&w.state, &alice(), &changed).await.expect("reread");
    assert_eq!(
        done,
        Reread::Written {
            updated: 1,
            closed: 1
        }
    );

    let (same, mut after) = stored(&w).await;
    assert_eq!(same, id, "the same snapshot, written back");
    assert!(after.prs_reread_at.is_some());
    let reread_pr = pr_mut(&mut after, "acme/wallet-ui", 320);
    assert_eq!(
        reread_pr.facts.title,
        "fix(ui): restore the focus ring on tabs"
    );
    assert_eq!(
        reread_pr.facts.relations, relations,
        "relations kept from the scan"
    );
    assert_eq!(
        pr_mut(&mut after, "acme/node-client", 482).facts.title,
        "stale too"
    );
    assert!(
        !after.pull_requests.iter().any(|pr| pr.facts.number == 1190),
        "a merged pull request is dropped"
    );
    let log = github_log(&w).await;
    let new = &log[before..];
    assert!(!new.is_empty());
    assert!(
        new.iter().all(|r| r["on"] == "graphql"),
        "details only, no search: {new:?}"
    );
    let lookups: u64 = new.iter().filter_map(|r| r["pull_requests"].as_u64()).sum();
    assert_eq!(lookups, 2);
    let summary = w.summary(ALICE).await;
    assert_ne!(summary.revision, revision, "a re-read changes the revision");

    let none = HashSet::from([PrKey::new(
        &RepoRef {
            owner: "other".to_owned(),
            name: "repo".to_owned(),
        },
        1,
    )]);
    assert_eq!(
        reread(&w.state, &alice(), &none).await.expect("reread"),
        Reread::Skipped("none of the user's pull requests changed")
    );
    assert_eq!(github_log(&w).await.len(), log.len());
}

pub(super) fn awaiting_ids(summary: &DashboardSummary) -> Vec<&str> {
    summary
        .snapshot
        .as_ref()
        .expect("snapshot")
        .awaiting
        .iter()
        .map(|a| a.id.as_str())
        .collect()
}

fn plat_1176(summary: &DashboardSummary) -> &contracts::api::dashboard::AwaitingItem {
    summary
        .snapshot
        .as_ref()
        .expect("snapshot")
        .awaiting
        .iter()
        .find(|a| a.id == "PLAT-1176")
        .expect("PLAT-1176 waits")
}

/// K15 W3b: a current statement that the reviewers or maintainers have the move lists the user's PR under Waiting
/// on others with the approvers it asks for, also when GitHub's signals alone would rank it, and before the ready
/// label (owner, 2026-11-23; dashpay/platform#5949); the label is the fallback (whom: the requested reviewers); a
/// statement of the author's move adds nothing and vetoes nothing.
#[tokio::test]
async fn a_statement_of_whose_move_decides_waiting_on_others() {
    let mut w = world().await;
    w.refreshed().await;
    let (id, mut snapshot) = stored(&w).await;
    let facts = &mut pr_mut(&mut snapshot, "acme/platform", 1176).facts;
    facts.labels.clear();
    facts.review_decision = Some(ReviewDecision::Approved);
    write(&w, id, &snapshot).await;
    assert!(
        !awaiting_ids(&w.summary(ALICE).await).contains(&"PLAT-1176"),
        "approved, no label: the user's move by GitHub's signals"
    );

    let mut review = record(
        "acme/platform",
        1176,
        Some("ready-for-human"),
        "Human approval is required",
    );
    review["stage"] = json!("review");
    review["asks"] = json!([{"area": "core", "approvers": ["renata-s"]}]);
    let fake = FakePrHygiene::start(GENERATED, vec![review.clone()]).await;
    with_plugin(&mut w, &fake, Timing::default());
    w.state.plugins.poll_once(w.state.dashboard.now()).await;
    let summary = w.summary(ALICE).await;
    let item = plat_1176(&summary);
    assert_eq!(
        (item.id.as_str(), item.waiting_on.as_slice()),
        ("PLAT-1176", ["renata-s".to_owned()].as_slice())
    );
    assert_eq!(
        item.reason,
        AwaitingReason::Plugin {
            plugin: "pr-hygiene".to_owned(),
            source: "PR Hygiene".to_owned(),
            reason: "Human approval is required".to_owned(),
            url: format!("{}api/v1/prs/acme/platform/1176", fake.url),
        }
    );
    assert!(
        w.items("").await.items.iter().all(|i| i.id != "PLAT-1176"),
        "not ranked"
    );

    let facts = &mut pr_mut(&mut snapshot, "acme/platform", 1176).facts;
    facts.labels = vec!["ready-for-human".to_owned()];
    write(&w, id, &snapshot).await;
    let summary = w.summary(ALICE).await;
    let item = plat_1176(&summary);
    assert_eq!(
        (item.reason.clone(), item.waiting_on.as_slice()),
        (
            AwaitingReason::Plugin {
                plugin: "pr-hygiene".to_owned(),
                source: "PR Hygiene".to_owned(),
                reason: "Human approval is required".to_owned(),
                url: format!("{}api/v1/prs/acme/platform/1176", fake.url),
            },
            ["renata-s".to_owned()].as_slice()
        ),
        "the statement before the label; whom: its approvers"
    );

    let author = record(
        "acme/platform",
        1176,
        Some("waiting-self-review"),
        "Author must post /self-reviewed 1a2b3c",
    );
    fake.set_prs(json!({"generated_at": GENERATED, "stale_repos": [], "prs": [author]}));
    w.state.plugins.poll_once(w.state.dashboard.now()).await;
    let summary = w.summary(ALICE).await;
    assert_eq!(
        plat_1176(&summary).reason,
        AwaitingReason::ReadyLabel {
            label: "ready-for-human".to_owned()
        },
        "the author's move does not veto the label"
    );
    assert!(
        w.items("").await.items.iter().all(|i| i.id != "PLAT-1176"),
        "not ranked"
    );

    let facts = &mut pr_mut(&mut snapshot, "acme/platform", 1176).facts;
    facts.labels.clear();
    write(&w, id, &snapshot).await;
    assert!(
        !awaiting_ids(&w.summary(ALICE).await).contains(&"PLAT-1176"),
        "approved, no label: the user's move; the author's move adds nothing"
    );
    assert!(
        w.items("").await.items.iter().any(|i| i.id == "PLAT-1176"),
        "ranked with its note"
    );
}

#[tokio::test]
async fn no_reread_while_a_scan_runs() {
    let w = world().await;
    w.refreshed().await;
    let started = w.start_held().await;
    let changed = HashSet::from([PrKey::new(
        &RepoRef {
            owner: "acme".to_owned(),
            name: "wallet-ui".to_owned(),
        },
        320,
    )]);
    let requests = w.gate.requests();
    assert_eq!(
        reread(&w.state, &alice(), &changed).await.expect("reread"),
        Reread::Skipped("a scan runs")
    );
    assert_eq!(w.gate.requests(), requests);
    w.gate.open();
    w.settle(started.id).await;
}

#[tokio::test]
async fn the_poller_rereads_a_pull_request_whose_statement_changed_for_an_active_reader() {
    let mut w = world().await;
    w.refreshed().await;
    let fake = FakePrHygiene::start(
        GENERATED,
        vec![record(NC_476, 476, Some("waiting-author"), "Fix it")],
    )
    .await;
    let timing = Timing {
        interval: Duration::from_millis(50),
        ..Timing::default()
    };
    with_plugin(&mut w, &fake, timing);
    assert!(crate::dashboard::plugin::spawn(w.state.clone()));
    raw_summary(&w).await;
    tokio::time::timeout(WAIT, async {
        while fake.served().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first poll");
    let (id, mut tampered) = stored(&w).await;
    pr_mut(&mut tampered, NC_476, 476).facts.title = "stale title".to_owned();
    write(&w, id, &tampered).await;

    let mut prs = fake.prs();
    prs["prs"][0]["next_action"] = json!("Resolve the threads");
    fake.set_prs(prs);
    let reread = tokio::time::timeout(WAIT, async {
        loop {
            let (_, mut now) = stored(&w).await;
            if now.prs_reread_at.is_some() {
                return pr_mut(&mut now, NC_476, 476).facts.title.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("re-read");
    assert_eq!(reread, "fix(rpc): close idle connections");
    let _ = w.state.stopping.send(true);
}

/// Presence comes from a person using the dashboard in a browser session (owner, v1.2: "query only when the user
/// is active in the session"); an automated personal-access-token read must not start or prolong plug-in polling.
#[tokio::test]
async fn a_personal_access_token_read_does_not_mark_its_user_active() {
    use contracts::api::access_tokens::{AccessTokenId, TokenScope};
    use db::repo::access_tokens::NewAccessToken;
    let mut w = world().await;
    w.refreshed().await;
    let fake = FakePrHygiene::start(GENERATED, Vec::new()).await;
    with_plugin(&mut w, &fake, Timing::default());
    let secret = format!("srp_ABCDEFGH_{}", "a".repeat(43));
    w.state
        .db
        .access_tokens()
        .create(
            DEFAULT_TENANT,
            "u1",
            &NewAccessToken {
                id: AccessTokenId("ABCDEFGH".into()),
                name: "presence test".into(),
                token_hash: crate::secrets::sha256(secret.as_bytes()),
                scopes: vec![TokenScope::Read],
                expires_at: Timestamp::now() + SignedDuration::from_hours(24),
            },
            Timestamp::now(),
        )
        .await
        .expect("token");
    let bearer = format!("Bearer {secret}");
    for uri in ["/api/v1/dashboard", "/api/v1/dashboard/items"] {
        let read = w.send("GET", uri, "", &[("authorization", &bearer)]).await;
        assert_eq!(read.status, StatusCode::OK, "{}", read.body);
    }
    assert!(
        w.state.plugins.active_users().is_empty(),
        "a token read is not a user in the session"
    );
}

#[tokio::test]
async fn concurrent_targeted_rereads_keep_both_updates() {
    let w = world().await;
    w.refreshed().await;
    let (id, mut snapshot) = stored(&w).await;
    let a = pr_mut(&mut snapshot, "acme/wallet-ui", 320);
    a.facts.title = "stale A".into();
    pr_mut(&mut snapshot, "acme/node-client", 476).facts.title = "stale B".into();
    write(&w, id, &snapshot).await;
    w.gate.close();
    let state = w.state.clone();
    let first = tokio::spawn(async move {
        reread(
            &state,
            &alice(),
            &HashSet::from([PrKey::new(&repo("acme", "wallet-ui"), 320)]),
        )
        .await
    });
    w.gate.held().await;
    let state = w.state.clone();
    let second = tokio::spawn(async move {
        reread(
            &state,
            &alice(),
            &HashSet::from([PrKey::new(&repo("acme", "node-client"), 476)]),
        )
        .await
    });
    // A serialised reader waits for the first; an unguarded reader reaches GitHub with a stale snapshot.
    let _ = tokio::time::timeout(Duration::from_millis(100), w.gate.held()).await;
    w.gate.open();
    first.await.expect("first task").expect("reread");
    second.await.expect("plugin task").expect("reread");
    let (_, mut after) = stored(&w).await;
    assert_ne!(
        pr_mut(&mut after, "acme/wallet-ui", 320).facts.title,
        "stale A"
    );
    assert_ne!(
        pr_mut(&mut after, "acme/node-client", 476).facts.title,
        "stale B"
    );
}

#[tokio::test]
async fn replacement_pr_does_not_inherit_discovered_membership() {
    let w = world().await;
    w.refreshed().await;
    let (id, mut document) = stored(&w).await;
    let target = pr_mut(&mut document, "acme/platform", 1203);
    target.repository_id = Some(999);
    let key = PrKey::new(&target.facts.repo, 1203);
    write(&w, id, &document).await;
    reread(&w.state, &alice(), &HashSet::from([key]))
        .await
        .unwrap();
    let document = stored(&w).await.1;
    assert!(
        !document
            .pull_requests
            .iter()
            .any(|pr| pr.facts.number == 1203)
    );
}

use super::{key, paid_ranking, private_read_world};

#[tokio::test]
async fn reader_scoped_repair_requires_current_access() {
    use super::{
        ChangeKind, Dispatcher, Instant, JobFailureKind, JobOutcome, Usage, WINDOW, enqueue, flush,
        issue, neutral, now, read, repo, signal, snapshot, succeeded,
    };

    for (webhook, elapsed, event_visibility, live_response, repairs, public_catalogue) in [
        (true, 601, "internal", "omitted", 0, false),
        (false, 601, "internal", "omitted", 0, true),
        (false, 30, "internal", "omitted", 1, false),
        (true, 30, "internal", "omitted", 0, false),
        (true, 601, "internal", "internal", 1, false),
        (true, 601, "internal", "internal_private_flag", 1, false),
        (true, 601, "granted", "internal", 0, false),
    ] {
        let (h, github, mut snap) = private_read_world().await;
        snap.pull_requests.truncate(1);
        let target = &mut snap.pull_requests[0];
        target.private = false;
        if public_catalogue {
            target.confirmed_public = true;
            target.facts.milestone_context.reader_access =
                Some(super::catalogue_observed(snap.scanned_at));
            target.facts.milestone = crate::dashboard::score::Milestone::Assigned("Spring".into());
            target.facts.milestone_context.release_tags = Some(vec!["v1.2.3".into()]);
        } else {
            target.internal_repository_id = target.repository_id.take();
        }
        target.private_observed_at = None;
        // The issue is already judged and its webhook does not observe the queued pull request.
        snap.issues.push(issue(301, "Unrelated issue"));
        h.rank_all("u1", &snapshot(vec![], snap.issues.clone(), vec![]))
            .await;
        snap.scanned_at = h.state.dashboard.now();
        let run = h.rank_private("u1", &snap).await;
        let (first, input) = h.claim_input("u1").await;
        assert_eq!(input.items[0].key, key(201));
        let charged = h.sent_since(now()).await;
        h.state.dashboard.advance_seconds(elapsed);
        if webhook {
            *github.private_mode.lock().unwrap() = Some(event_visibility);
            let at = Instant::now();
            let mut dispatcher = Dispatcher::default();
            enqueue(
                &h,
                &mut dispatcher,
                at,
                signal(ChangeKind::Issue, repo("wallet-ui"), Some(301)),
            )
            .await;
            flush(&h, &mut dispatcher, at + WINDOW).await;
            let current = read(&h, "u1").await;
            assert!(current.last_event_at.unwrap() > snap.scanned_at);
            assert_eq!(current.pull_requests, snap.pull_requests);
            assert_eq!(
                super::denials(h.db(), "u1").await.contains("github:42"),
                event_visibility != "internal"
            );
        }
        *github.private_mode.lock().unwrap() = Some(live_response);
        h.complete_with_usage(
            &first,
            JobOutcome::Failed {
                kind: JobFailureKind::ProviderFailed,
                message: "provider failed".into(),
            },
            Some(Usage {
                input_tokens: 1,
                ..Usage::default()
            }),
            None,
        )
        .await;
        assert_eq!(
            h.serve_until_ended("u1", run, |i| succeeded(neutral(i)))
                .await,
            (repairs, repairs),
            "webhook={webhook}, elapsed={elapsed}, live={live_response}"
        );
        assert_eq!(h.sent_since(now()).await, charged + repairs);
    }
}

#[tokio::test]
async fn paid_scan_rechecks_targets_with_unknown_repository_visibility() {
    for (binding, response, checked, charged) in [
        ("unbound_public", "omitted", true, false),
        ("unbound_public", "repo_denied", true, false),
        ("unbound_public", "public_open", true, true),
        ("unbound_public", "public_no_id", true, false),
        ("unbound_public", "granted", true, false),
        ("legacy", "omitted", true, false),
        ("legacy", "repo_denied", true, false),
        ("legacy", "granted", true, true),
        ("unbound", "repo_denied", true, false),
        ("classified", "repo_denied", false, true),
        ("denial_only", "repo_denied", true, false),
        ("denial_only", "granted", true, true),
        ("no_current_visibility", "omitted", true, false),
        ("private", "repo_denied", false, true),
        ("internal", "repo_denied", false, true),
        ("public", "repo_denied", false, true),
    ] {
        let (h, github, mut snap) = private_read_world().await;
        snap.pull_requests.truncate(1);
        let pr = &mut snap.pull_requests[0];
        pr.private = !matches!(
            binding,
            "public" | "unbound_public" | "no_current_visibility"
        );
        pr.confirmed_public = matches!(binding, "public" | "unbound_public");
        pr.repository_id = matches!(binding, "private" | "public").then_some(42);
        pr.internal_repository_id = (binding == "internal").then_some(42);
        pr.partial_repository_id = (binding == "classified").then_some(42);
        pr.denial_repository_id = matches!(
            binding,
            "classified" | "denial_only" | "legacy" | "no_current_visibility"
        )
        .then_some(42);
        pr.denial_repository_class = matches!(
            binding,
            "classified" | "denial_only" | "no_current_visibility"
        )
        .then(|| "PRIVATE".into());
        pr.private_observed_at = (binding == "unbound_public")
            .then(|| snap.scanned_at - super::SignedDuration::from_secs(601));
        github.queries.lock().unwrap().clear();
        *github.private_mode.lock().unwrap() = Some(response);
        let run = h.rank_private("u2", &snap).await;
        let (_, keys) = paid_ranking(&h, run).await;
        assert_eq!(keys.contains(&key(201)), charged, "{binding} / {response}");
        let queries = github.queries.lock().unwrap();
        assert_eq!(
            queries
                .iter()
                .any(|q| q.contains("pullRequest(number: 201)")),
            checked,
            "{binding} / {response}"
        );
    }
}

#[tokio::test]
async fn incomplete_public_reread_fences_queued_terminal_pull() {
    use super::*;
    for mode in ["public_terminal_CLOSED", "public_terminal_MERGED"] {
        let (h, github, mut snap) = private_read_world().await;
        for pr in &mut snap.pull_requests {
            pr.private = false;
            pr.confirmed_public = true;
        }
        let candidates = runtime_candidates(&h.state, "u2", &snap, LlmLanguage::En)
            .await
            .unwrap();
        let target = candidates.iter().find(|c| c.item.key == key(201)).unwrap();
        let held = h
            .state
            .dashboard
            .readers()
            .assessment_slot(DEFAULT_TENANT, &target.neutral.as_ref().unwrap().family)
            .try_claim()
            .unwrap();
        let id = h.rank_private("u2", &snap).await;
        let (first, input) = h.claim_input("u2").await;
        assert_eq!(input.items[0].key, key(202));
        *github.private_mode.lock().unwrap() = Some(mode);
        let changed = snap
            .pull_requests
            .iter()
            .map(|pr| crate::dashboard::plugin::PrKey::new(&pr.facts.repo, pr.facts.number))
            .collect();
        assert!(matches!(
            refresh::reread::reread(&h.state, &scope("u2"), &changed).await,
            Err(refresh::reread::RereadError::Incomplete { .. })
        ));
        assert_eq!(read(&h, "u2").await.pull_requests, snap.pull_requests);
        drop(held);
        h.complete(&first, succeeded(neutral(&input))).await;
        tokio::select! {
            _ = h.ranked("u2", id) => {},
            (_, extra) = h.claim_input("u2") => panic!("terminal pull admitted: {:?}", extra.items[0].key),
        }
        assert_eq!(
            h.db()
                .dashboard()
                .sent_today(DEFAULT_TENANT, "u2", now())
                .await
                .unwrap(),
            1
        );
    }
}

#[tokio::test]
async fn overlapping_unbound_history_fences_paid_target() {
    overlapping_unbound_read("history_unbound", 201, "u2", true).await;
}

#[tokio::test]
async fn incomplete_observer_fences_overlapping_unbound_paid_target() {
    for (mode, number, reader, blocked) in [
        ("repo_denied", 202, "u2", true),
        ("denied", 201, "u2", true),
        ("denied", 202, "u2", false),
        ("repo_denied", 201, "u1", false),
        ("child", 201, "u2", false),
        ("internal", 201, "u2", true),
        ("internal_private_flag", 201, "u2", true),
    ] {
        overlapping_unbound_read(mode, number, reader, blocked).await;
    }
}

async fn overlapping_unbound_read(mode: &'static str, number: u32, user: &str, blocked: bool) {
    use super::*;
    use crate::github::work::{ItemRef, ReaderAccess};
    let (h, github, mut snap) = private_read_world().await;
    snap.pull_requests.truncate(1);
    let pr = &mut snap.pull_requests[0];
    pr.repository_id = None;
    pr.private_observed_at = None;
    *github.private_mode.lock().unwrap() = Some("scan_overlap");
    let id = h.rank_private("u2", &snap).await;
    tokio::time::timeout(WAIT, github.overlap.click_read.notified())
        .await
        .unwrap();
    {
        let source = ItemRef::new("acme", "wallet-ui", number).unwrap();
        let reader = ReaderAccess::new(
            h.db().clone(),
            DEFAULT_TENANT,
            user,
            std::iter::empty(),
            std::iter::empty(),
        );
        let client = crate::github::work::WorkClient::new(
            h.state.config.github.api_url.clone(),
            crate::github::work::UserTokens {
                state: h.state.clone(),
                user_id: user.into(),
            },
        )
        .unwrap()
        .with_access(h.state.dashboard.readers().sources.track(reader));
        *github.private_mode.lock().unwrap() = Some(mode);
        if mode == "history_unbound" {
            client
                .history_details(std::slice::from_ref(&source), &["alice".to_owned()])
                .await
                .unwrap();
        } else {
            client.reread_pulls(std::slice::from_ref(&source)).await;
            *github.private_mode.lock().unwrap() = Some("omitted");
            let incomplete = client.reread_pulls(std::slice::from_ref(&source)).await;
            assert!(incomplete.fetched.found.is_empty());
        }
    }
    github.overlap.return_click.notify_one();
    assert_eq!(
        paid_ranking(&h, id).await.1.is_empty(),
        blocked,
        "{mode} {number} {user}"
    );
    if mode == "repo_denied" && blocked {
        assert!(denials(h.db(), "u2").await.is_empty());
        *github.private_mode.lock().unwrap() = Some("granted");
        let later = h.rank_private("u2", &snap).await;
        assert_eq!(paid_ranking(&h, later).await.1, [key(201)]);
    }
}

#[tokio::test]
async fn unchanged_internal_visibility_with_nullable_database_id_preserves_access() {
    use super::*;
    use crate::github::work::{ItemRef, ReaderAccess};
    let (h, github, _) = private_read_world().await;
    let item = ItemRef::new("acme", "wallet-ui", 201).unwrap();
    let reader = ReaderAccess::new(
        h.db().clone(),
        DEFAULT_TENANT,
        "u2",
        [(item.clone(), Some(42), Some("INTERNAL"))].into_iter(),
        std::iter::empty(),
    );
    let client = reader_client(&h).with_access(reader);
    *github.private_mode.lock().unwrap() = Some("history_partial_internal");
    client
        .reach(std::slice::from_ref(&item.repo), &[])
        .await
        .unwrap();
    assert!(denials(h.db(), "u2").await.is_empty());
}

#[tokio::test]
async fn paid_repair_handoff_preserves_catalogue_and_reuses_the_sibling() {
    catalogue_handoff(false, false, false).await;
}

#[tokio::test]
async fn metered_handoff_keeps_the_catalogue_requirement_after_a_pause() {
    for requeued in [false, true] {
        catalogue_handoff(true, requeued, false).await;
    }
}

#[tokio::test]
async fn public_catalogue_denial_across_handoff_preserves_the_paid_budget() {
    for (metered, requeued) in [(false, false), (true, false), (true, true)] {
        catalogue_handoff(metered, requeued, true).await;
    }
}

async fn catalogue_handoff(metered: bool, requeued: bool, public: bool) {
    use super::{
        RankingState, SignedDuration, Timestamp, Usage, check_cancelled_usage, deny_catalogue,
        fail_paid, neutral, now, pause_after_usage, queued_job, require_catalogue, scope,
        succeeded,
    };
    let (h, _github, mut snap) = private_read_world().await;
    require_catalogue(&mut snap);
    if public {
        super::public_catalogue(&mut snap);
    }
    let run = h.rank_private("u1", &snap).await;
    let (first, input) = h.claim_input("u1").await;
    assert_eq!(input.items.len(), 2);
    let usage = Usage {
        input_tokens: u64::from(metered),
        ..Usage::default()
    };
    let cancelled = if metered {
        let resumes_at = pause_after_usage(&h, &first, usage).await;
        if requeued {
            // The job is queued again while the payer credential remains paused.
            assert_eq!(
                h.db().jobs().resume_paused(resumes_at).await.unwrap(),
                [first.id]
            );
        }
        first
    } else {
        fail_paid(&h, &first).await;
        let repair = queued_job(&h, run).await;
        assert_eq!(repair.generation, 1);
        h.db()
            .llm_credentials()
            .pause("u1", Timestamp::now() + SignedDuration::from_hours(1))
            .await
            .unwrap();
        repair
    };
    h.wait_until("u1", run, |s| {
        s.ranking
            .as_ref()
            .is_some_and(|r| r.state == RankingState::Paused)
    })
    .await;

    // Hold the next reservation until the paused payer has handed off its shared claim.
    let writer = h.state.dashboard.readers().writer(&scope("u1")).await;
    snap.pull_requests.retain(|p| p.facts.number == 202);
    let other = h.rank_private("u2", &snap).await;
    let (job, input) = h.claim_input("u2").await;
    check_cancelled_usage(&h, &cancelled, usage).await;
    deny_catalogue(&h).await;
    h.complete(&job, succeeded(neutral(&input))).await;
    assert_eq!(h.ranked("u2", other).await.judged, 1);
    h.db()
        .llm_credentials()
        .pause("u1", Timestamp::UNIX_EPOCH)
        .await
        .unwrap();
    drop(writer);

    assert_eq!(
        h.serve_until_ended("u1", run, |i| succeeded(neutral(i)))
            .await,
        (0, 0)
    );
    assert_eq!(h.ranked("u1", run).await.reused, 1);
    assert_eq!(h.jobs(run).await.len(), if metered { 1 } else { 2 });
    assert_eq!(h.sent_since(now()).await, 2);
}

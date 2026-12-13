use super::{key, paid_ranking, private_read_world};

#[tokio::test]
async fn reader_scoped_repair_requires_current_access() {
    use super::{
        ChangeKind, Dispatcher, Instant, JobFailureKind, JobOutcome, Usage, WINDOW, enqueue, flush,
        issue, neutral, now, read, repo, signal, snapshot, succeeded,
    };
    use std::time::Duration;

    for (webhook, elapsed, live_response, repairs, public_catalogue) in [
        (true, 601, "omitted", 0, false),
        (false, 601, "omitted", 0, true),
        (false, 30, "omitted", 1, false),
        (true, 30, "omitted", 0, false),
        (true, 601, "internal", 1, false),
    ] {
        let (h, github, mut snap) = private_read_world().await;
        snap.pull_requests.truncate(1);
        let target = &mut snap.pull_requests[0];
        target.private = false;
        if public_catalogue {
            target.confirmed_public = true;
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
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(elapsed)).await;
        tokio::time::resume();
        if webhook {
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
        ("legacy", "omitted", true, false),
        ("legacy", "repo_denied", true, false),
        ("legacy", "granted", true, true),
        ("unbound", "repo_denied", true, false),
        ("classified", "repo_denied", false, true),
        ("no_current_visibility", "omitted", true, false),
        ("private", "repo_denied", false, true),
        ("internal", "repo_denied", false, true),
        ("public", "repo_denied", false, true),
    ] {
        let (h, github, mut snap) = private_read_world().await;
        snap.pull_requests.truncate(1);
        let pr = &mut snap.pull_requests[0];
        pr.private = !matches!(binding, "public" | "no_current_visibility");
        pr.confirmed_public = binding == "public";
        pr.repository_id = matches!(binding, "private" | "public").then_some(42);
        pr.internal_repository_id = (binding == "internal").then_some(42);
        pr.denial_repository_id =
            matches!(binding, "classified" | "legacy" | "no_current_visibility").then_some(42);
        pr.denial_repository_class =
            matches!(binding, "classified" | "no_current_visibility").then(|| "PRIVATE".into());
        pr.private_observed_at = None;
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

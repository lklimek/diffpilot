use super::{key, paid_ranking, private_read_world};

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

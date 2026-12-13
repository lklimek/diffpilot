//! A refresh of the dashboard world ranked by the judge ranker end to end: scan, `judge_work` jobs answered by the
//! test in the runner's place (neutral answers, as the runner's fake provider), stored judgements, ranked items.

use std::sync::Mutex;

use contracts::agent::judge_work::{JudgeItem, JudgeWorkInput, part_values};
use contracts::api::dashboard::{ItemKey, PartStatus, ScoreComponent};
use contracts::job::result::{JobOutcome, JobResult};
use contracts::time::Timestamp;
use db::repo::jobs::ClaimParams;
use jiff::SignedDuration;

use super::*;
use crate::dashboard::judge::JudgeRanker;
use crate::dashboard::score::{EligibilityJudgement, Freshness, JudgedPart, Judgement};
use crate::dashboard::snapshot::{self, StoredLinkedIssue};
use db::repo::analyses::testing::CREDENTIAL as CREDENTIAL_ID;

/// The runner's fake-provider answer: every asked part 0 (defect 0 and 0), eligibility as computed.
fn neutral(input: &JudgeWorkInput) -> Value {
    let items: Vec<Value> = input
        .items
        .iter()
        .map(|item| {
            let defect = item
                .asks
                .contains(&ScoreComponent::DefectSeverity)
                .then(|| json!({"likelihood": 0, "impact": 0, "basis": "fake judgement"}));
            let parts: Vec<Value> = item
                .asks
                .iter()
                .filter(|c| part_values(**c).is_some())
                .map(|c| json!({"component": c, "points": 0, "basis": "fake judgement"}))
                .collect();
            let eligibility = item.asks_eligibility.then(
                || json!({"eligible": item.eligibility.eligible, "reason": "fake judgement"}),
            );
            json!({"key": item.key, "defect": defect, "parts": parts, "eligibility": eligibility,
                "also_keys": [], "alarm": null, "why": "Fake judgement.", "next": "Fake next step."})
        })
        .collect();
    json!({ "items": items })
}

/// The judgement the scorer applies for a neutral answer to `item`.
fn expected(item: &JudgeItem) -> ItemJudgement {
    let judgement = Judgement {
        parts: item
            .asks
            .iter()
            .map(|component| JudgedPart {
                component: *component,
                points: 0,
                basis: "fake judgement".to_owned(),
            })
            .collect(),
        eligibility: item.asks_eligibility.then(|| EligibilityJudgement {
            eligible: item.eligibility.eligible,
            reason: "fake judgement".to_owned(),
        }),
        alarm: false,
        also: Vec::new(),
        judged_at: now(),
        freshness: Freshness::Current,
    };
    ItemJudgement {
        missing_language: false,
        judgement,
        text: None,
        outdated_because: None,
        rejudge_requested: false,
    }
}

/// An answer the test runner gives to a judge job's input.
type Answer = Arc<dyn Fn(&JudgeWorkInput) -> Value + Send + Sync>;

/// Plays the runner until aborted: claims judge jobs and answers each neutrally; records the items it judged.
fn serve(state: AppState, judged: Arc<Mutex<Vec<JudgeItem>>>) -> tokio::task::JoinHandle<()> {
    serve_with(state, judged, Arc::new(neutral))
}

/// Plays the runner until aborted, answering each judge job with `answer`; records the items it judged.
fn serve_with(
    state: AppState,
    judged: Arc<Mutex<Vec<JudgeItem>>>,
    answer: Answer,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let now = state.dashboard.now();
            let job = state
                .db
                .jobs()
                .claim(ClaimParams {
                    payer_ids: &[CREDENTIAL_ID.to_owned()],
                    job_token_hash: b"hash",
                    lease_until: Timestamp::now() + SignedDuration::from_hours(1),
                    now,
                })
                .await
                .expect("claim");
            let Some(job) = job else {
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            };
            let input = JudgeWorkInput::from_prompt(&job.spec.prompt).expect("judge input");
            judged
                .lock()
                .expect("judged")
                .extend(input.items.iter().cloned());
            let result = JobResult {
                assessment: None,
                report: None,
                job_id: job.id,
                attempt: job.attempt,
                outcome: JobOutcome::Succeeded {
                    output: answer(&input),
                },
                session: None,
                usage: None,
                skills_commit: None,
                llm_call: None,
            };
            state
                .db
                .jobs()
                .complete(&result, Timestamp::now())
                .await
                .expect("complete");
        }
    })
}

/// The fixture world ranked by the judge ranker, with the runner's credential.
async fn judged_world() -> World {
    let w = world_with(Arc::new(JudgeRanker), Duration::from_secs(24 * 3600)).await;
    link_judge_payer(&w).await;
    w
}

async fn link_judge_payer(w: &World) {
    w.state
        .db
        .llm_credentials()
        .register(
            DEFAULT_TENANT,
            &contracts::ids::UserId(CREDENTIAL_ID.to_owned()),
            true,
            Timestamp::now(),
        )
        .await
        .expect("credential");
}

/// One refresh of the fixture world judged with `answer`: its status and the ranked page.
async fn ranked_with(answer: Answer) -> (RefreshStatus, ItemPage) {
    let w = judged_world().await;
    let runner = serve_with(w.state.clone(), Arc::new(Mutex::new(Vec::new())), answer);
    let done = w.refreshed().await;
    runner.abort();
    (done, w.items("?limit=500").await)
}

/// Neutral answers, with `edit` applied to the answer of the item `key` when it is in the batch.
fn neutral_but(key: &'static str, edit: fn(&mut Value)) -> Answer {
    Arc::new(move |input: &JudgeWorkInput| {
        let mut answer = neutral(input);
        if let Some(item) = answer["items"]
            .as_array_mut()
            .and_then(|items| items.iter_mut().find(|i| i["key"] == key))
        {
            edit(item);
        }
        answer
    })
}

fn order(page: &ItemPage) -> Vec<(&str, Tier, i32)> {
    page.items
        .iter()
        .map(|i| (i.id.as_str(), i.score.tier, i.score.total_tenths))
        .collect()
}

/// A judged urgency bonus of 30 lifts acme/docs-site#77 from P2 (63.1) to P1 (93.1), to the top.
#[tokio::test]
async fn an_answer_raises_an_items_tier() {
    let (done, page) = ranked_with(neutral_but("acme~docs-site~pr~77", |item| {
        for part in item["parts"].as_array_mut().into_iter().flatten() {
            if part["component"] == "urgency_bonus" {
                part["points"] = json!(30);
                part["basis"] = json!("Production outage reported in the description.");
            }
        }
    }))
    .await;
    assert_eq!(done.ranking.map(|r| r.state), Some(RankingState::Finished));
    assert_eq!(
        order(&page)[..5],
        [
            ("DOC-77", Tier::P1, 931),
            ("PLAT-1203", Tier::P1, 746),
            ("WUI-320", Tier::P1, 674),
            ("NC-482", Tier::P1, 660),
            ("WUI-311", Tier::P1, 651),
        ]
    );
}

/// A viewer-relative component cannot be set by a shared assessment. An invented component
/// fails validation and the dashboard keeps the observed or estimated local human-waiting score.
#[tokio::test]
async fn a_shared_answer_cannot_override_local_human_waiting() {
    let (done, page) = ranked_with(neutral_but("acme~node-client~pr~482", |item| {
        item["parts"].as_array_mut().expect("parts").push(json!({
            "component": "human_waiting", "points": 15, "basis": "Viewer-only detail."
        }));
    }))
    .await;
    assert_eq!(done.ranking.map(|r| r.state), Some(RankingState::Failed));
    let observed = page.items.iter().find(|i| i.id == "NC-482").unwrap();
    let waiting = observed
        .score
        .parts
        .iter()
        .find(|p| p.component == ScoreComponent::HumanWaiting)
        .unwrap();
    assert_eq!(
        (waiting.points_tenths, waiting.status),
        (Some(100), PartStatus::Computed)
    );
    assert!(observed.llm.is_none());
}

#[tokio::test]
async fn local_human_waiting_estimate_survives_a_shared_judgement() {
    let (_, page) = ranked_with(Arc::new(neutral)).await;
    let item = page.items.iter().find(|i| i.id == "WUI-311").unwrap();
    let waiting = item
        .score
        .parts
        .iter()
        .find(|p| p.component == ScoreComponent::HumanWaiting)
        .unwrap();
    assert_eq!(
        (waiting.points_tenths, waiting.status),
        (Some(0), PartStatus::Estimated)
    );
    assert!(item.llm.is_some());
}

/// Answers that are never valid leave the ranking failed and every item in its provisional order: the scorer's
/// estimates stand for the LLM parts (e.g. acme/wallet-ui#320 at 90.4 instead of 67.4 with neutral answers).
#[tokio::test]
async fn invalid_output_leaves_the_provisional_order() {
    let (done, page) = ranked_with(Arc::new(
        |_: &JudgeWorkInput| json!({"items": "not a list"}),
    ))
    .await;
    assert_eq!(done.state, RefreshState::Finished);
    assert_eq!(done.ranking.map(|r| r.state), Some(RankingState::Failed));
    assert!(
        page.items
            .iter()
            .all(|i| i.score.state == ScoreState::Unjudged && i.llm.is_none())
    );
    assert_eq!(
        order(&page),
        [
            ("PLAT-1203", Tier::P1, 976),
            ("WUI-320", Tier::P1, 904),
            ("NC-482", Tier::P1, 760),
            ("WUI-311", Tier::P1, 751),
            ("DOC-77", Tier::P1, 681),
            ("NC-476", Tier::P1, 678),
            ("CON-1534", Tier::P1, 654),
            ("OPS-14", Tier::P2, 550),
            ("PLAT-1199", Tier::P2, 461),
            ("PLAT-1187", Tier::P2, 429),
            ("WUI-298", Tier::P2, 376),
            ("NC-490", Tier::P2, 356),
            ("PLAT-1210", Tier::P3, 333),
            ("TODO-3fa91c2e", Tier::P3, 263),
            ("CON-1520", Tier::P3, 243),
            ("CON-1525", Tier::P3, 191),
            ("PLAT-1215", Tier::P3, 177),
            ("TODO-91bd0a44", Tier::P3, -10),
        ]
    );
}

#[tokio::test]
async fn paginated_catalogue_survives_snapshot_load() {
    let mut w = world_with_document("rest.json", |rest| {
        let releases = &mut rest["releases"]["acme/platform"];
        *releases = Value::Array(
            (0..101)
                .map(|i| {
                    let mut release = releases[1].clone();
                    release["tag_name"] = if i == 0 {
                        json!("v2.4.0")
                    } else {
                        json!(format!("v1.0.{i}"))
                    };
                    release
                })
                .collect(),
        );
        let milestones = &mut rest["milestones"]["acme/platform"];
        *milestones = Value::Array(
            (0..201)
                .map(|i| {
                    let mut milestone = milestones[0].clone();
                    milestone["number"] = json!(i + 1);
                    milestone["title"] = json!(format!("release-{i}"));
                    milestone
                })
                .collect(),
        );
    })
    .await;
    w.state.dashboard = DashboardHub::testing(
        Clock::starting_at(now()),
        Duration::from_secs(120),
        Arc::new(JudgeRanker),
        Duration::ZERO,
    );
    link_judge_payer(&w).await;
    let judged = Arc::new(Mutex::new(Vec::new()));
    let runner = serve(w.state.clone(), judged.clone());
    w.refreshed().await;
    runner.abort();
    let (_, mut loaded) = snapshot::load(&w.state, DEFAULT_TENANT, "u1")
        .await
        .unwrap()
        .unwrap();
    let rules = crate::dashboard::score::ScoreRules::new(&loaded.own_login, &loaded.settings);
    let at = loaded.scanned_at;
    let pr = super::plugin::pr_mut(&mut loaded, "acme/platform", 1203);
    let ctx = &pr.facts.milestone_context;
    assert_eq!(ctx.public_repository_id, Some(43));
    let proof = ctx.reader_access.unwrap();
    assert_eq!(proof.repository_id, 43);
    let tags = ctx.release_tags.as_ref().unwrap();
    let titles = ctx.milestone_titles.as_ref().unwrap();
    assert_eq!(tags.len(), 101);
    assert_eq!(titles.len(), 201);
    assert_eq!(tags.last().unwrap(), "v2.4.0");
    assert_eq!(titles.last().unwrap(), "release-200");
    let scored = crate::dashboard::score::score_pr(&rules, &pr.facts, None, at).unwrap();
    let bonus = scored
        .score
        .parts
        .iter()
        .find(|p| p.component == ScoreComponent::MilestoneBonus)
        .unwrap();
    assert_eq!(bonus.points_tenths, Some(200));
    let items = judged.lock().unwrap();
    let ambiguous = items
        .iter()
        .find(|item| item.key.as_str() == "acme~platform~pr~1199")
        .unwrap();
    let context = ambiguous.facts.release_context.as_ref().unwrap();
    assert!(context.contains("v1.0.100") && context.contains("release-0"));
}

#[tokio::test]
async fn logout_during_discovery_fences_later_private_reads() {
    let mut w = private_world().await;
    w.state.dashboard = DashboardHub::testing(
        Clock::starting_at(Timestamp::now()),
        Duration::from_secs(120),
        Arc::new(JudgeRanker),
        Duration::ZERO,
    );
    link_judge_payer(&w).await;
    let run = w.start_held().await;
    let logout = api::router(w.state.clone())
        .oneshot(
            Request::post("/auth/logout")
                .header("cookie", ALICE)
                .header("x-csrf-token", "csrf")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"everywhere":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::NO_CONTENT);
    assert!(w.state.db.user_tokens().get("u1").await.unwrap().is_none());
    assert!(w.reader_denials().await.contains("github:sign-in"));
    w.gate.open();

    let status = w
        .wait_until(run.id, |s| s.state != RefreshState::Scanning)
        .await;
    assert_eq!(
        status.failure.map(|f| f.code),
        Some(RefreshFailureCode::SignInRequired)
    );
    w.settle(run.id).await;
    assert!(
        w.state
            .db
            .jobs()
            .list_for_refresh(run.id, &[])
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        w.state
            .db
            .dashboard()
            .sent_today(DEFAULT_TENANT, "u1", run.started_at)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn full_scan_rejects_issue_closed_or_absent_in_discussion() {
    for result in ["closed issue", "null issue", "partial issue"] {
        let mut w = private_world().await;
        w.state.dashboard = DashboardHub::testing(
            Clock::starting_at(w.state.dashboard.now()),
            Duration::from_secs(120),
            Arc::new(JudgeRanker),
            Duration::ZERO,
        );
        link_judge_payer(&w).await;
        *w.gate.followup.lock().unwrap() = Some(("comments(last: 50)", result));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let runner = serve(w.state.clone(), sent.clone());
        let done = w.refreshed().await;
        runner.abort();
        assert_eq!(done.ranking.unwrap().state, RankingState::Finished);
        assert!(w.gate.followup.lock().unwrap().is_none());
        let (_, snap) = plugin::stored(&w).await;
        let granted = snap
            .issues
            .iter()
            .any(|issue| issue.facts.number == 1187 && issue.access.is_some());
        assert_eq!(granted, result == "partial issue", "{result}");
        assert_eq!(
            snap.issues.iter().any(|issue| issue.facts.number == 1187),
            result == "partial issue",
            "{result}"
        );
        let sent = sent.lock().unwrap();
        assert!(
            sent.iter()
                .any(|i| i.key.as_str() == "acme~platform~pr~1203")
        );
        assert_eq!(
            sent.iter()
                .any(|i| i.key.as_str() == "acme~platform~issue~1187"),
            granted
        );
    }
}

#[tokio::test]
async fn full_scan_charges_only_for_prs_still_authorized_after_reach() {
    const REACH: &str = "id isPrivate";
    const HISTORY: &str = "orderBy: {field: UPDATED_AT";
    const STATUS: &str = "state createdAt closedAt mergedAt author";
    for (partial, followup) in [
        (None, None),
        (None, Some((REACH, "denied"))),
        (Some("review"), None),
        (Some("review"), Some((REACH, "denied"))),
        (Some("review"), Some((STATUS, "replacement"))),
        (Some("identity"), None),
        (Some("identity"), Some((REACH, "denied"))),
        (Some("identity"), Some((REACH, "other"))),
        (Some("identity"), Some((REACH, "ambiguous"))),
        (Some("identity"), Some((HISTORY, "OPEN"))),
        (Some("identity"), Some((HISTORY, "MERGED"))),
        (Some("identity"), Some((HISTORY, "CLOSED"))),
        (None, Some((HISTORY, "PUBLIC CLOSED"))),
        (None, Some((HISTORY, "PUBLIC MERGED"))),
    ] {
        let history = matches!(followup, Some((HISTORY, _)));
        let deny = matches!(
            followup,
            Some((
                _,
                "denied" | "replacement" | "MERGED" | "CLOSED" | "PUBLIC CLOSED" | "PUBLIC MERGED"
            ))
        );
        // Every platform Q2, including the live recheck, lacks an immutable ID in this case.
        let has_identity = partial != Some("identity");
        let target_paid = has_identity && !deny;
        let replacement = matches!(followup, Some((_, "replacement")));
        let public = matches!(followup, Some((HISTORY, s)) if s.starts_with("PUBLIC "));
        let mut w = if public {
            world().await
        } else {
            private_world().await
        };
        if partial == Some("review") && !replacement {
            assert_eq!(w.refreshed().await.judged, 0);
        }
        *w.gate.partial_q2.lock().unwrap() = partial;
        w.state.dashboard = DashboardHub::testing(
            Clock::starting_at(w.state.dashboard.now() + SignedDuration::from_secs(1)),
            Duration::from_secs(120),
            Arc::new(JudgeRanker),
            Duration::ZERO,
        );
        link_judge_payer(&w).await;
        *w.gate.followup.lock().unwrap() = followup;
        let judged = Arc::new(Mutex::new(Vec::new()));
        let runner = serve(w.state.clone(), judged.clone());
        let done = w.refreshed().await;
        runner.abort();
        assert_eq!(done.ranking.unwrap().state, RankingState::Finished);
        let (_, snap) = plugin::stored(&w).await;
        let retained = snap
            .pull_requests
            .iter()
            .find(|p| p.facts.repo.name == "platform" && p.facts.number == 1203)
            .unwrap();
        assert_eq!(retained.repository_id.is_none(), partial.is_some() || deny);
        assert!(!retained.facts.body.is_empty());
        if history {
            assert!(w.gate.followup.lock().unwrap().is_none());
            assert_eq!(retained.facts.author.as_deref(), Some("mira-k"));
            assert!(retained.facts.review_requested_at.is_some());
            assert!(
                !snap
                    .history
                    .iter()
                    .any(|e| e.item_id == "acme/platform#1203")
            );
        }
        if partial == Some("identity") || replacement {
            let markers = w.reader_denials().await;
            assert_eq!(markers.contains("github:43"), replacement);
            assert!(!markers.contains("acme~platform~pr~1203"));
            assert_eq!(markers.contains("github:43#1203"), history && deny);
        }
        let paid = w
            .state
            .db
            .dashboard()
            .sent_today(DEFAULT_TENANT, "u1", now() - SignedDuration::from_hours(1))
            .await
            .unwrap();
        let jobs = judged.lock().unwrap();
        let contains = |repo: &str| {
            jobs.iter().any(|i| matches!(i.key.target(), contracts::api::dashboard::ItemTarget::PullRequest {repo:r,..} if r.name==repo))
        };
        assert_eq!(
            jobs.iter()
                .any(|i| i.key.as_str() == "acme~platform~pr~1203"),
            target_paid,
            "partial={partial:?} followup={followup:?}"
        );
        assert_eq!(retained.auto_judge_blocked, deny);
        if history {
            let excerpt = retained.facts.body.lines().next().unwrap();
            assert_eq!(
                jobs.iter().any(|i| i.facts.text.contains(excerpt)),
                target_paid
            );
            assert_eq!(
                jobs.iter().any(|i| i.facts.title == retained.facts.title),
                target_paid
            );
            assert_eq!(
                jobs.iter()
                    .any(|i| i.key.as_str() == "acme~platform~pr~1199"),
                has_identity
            );
        }
        assert_eq!(contains("platform"), has_identity && (!deny || history));
        assert!(contains("wallet-ui"));
        assert_eq!(usize::try_from(paid).unwrap(), jobs.len());
        assert_eq!(usize::try_from(done.judged).unwrap(), jobs.len());
    }
}

#[tokio::test]
async fn judged_refresh_ranks_the_fixture_world_as_the_scorer_expects() {
    let w = judged_world().await;
    let judged = Arc::new(Mutex::new(Vec::new()));
    let runner = serve(w.state.clone(), Arc::clone(&judged));
    let done = w.refreshed().await;
    let ranking = done.ranking.clone().expect("ranking");
    assert_eq!(ranking.state, RankingState::Finished, "{done:?}");
    let items: Vec<JudgeItem> = judged.lock().expect("judged").clone();
    let count = u32::try_from(items.len()).expect("count");
    assert!(count > 0);
    assert_eq!(
        (done.judged, done.reused, done.left_provisional),
        (count, 0, 0)
    );
    assert_eq!((ranking.judged, ranking.total), (count, count));

    let summary = w.summary(ALICE).await;
    let meta = summary.snapshot.expect("snapshot");
    assert_eq!(meta.item_counts.not_judged, 0);
    assert_eq!(summary.older_prompt_judgements, 0);
    let page = w.items("?limit=500").await;
    let (_, stored) = snapshot::load(&w.state, DEFAULT_TENANT, "u1")
        .await
        .expect("load")
        .expect("snapshot");
    // Plan §B.2: the scan keeps the issues a pull request closes (the judge input maps them, `judge::tests`).
    let fix = stored
        .pull_requests
        .iter()
        .find(|p| p.facts.repo.name == "platform" && p.facts.number == 1203)
        .expect("acme/platform#1203 scanned");
    assert_eq!(
        fix.linked_issues,
        vec![StoredLinkedIssue {
            number: 1187,
            title: "Block sync stalls after the 2.4 upgrade on three nodes".to_owned(),
        }]
    );
    let local = snapshot::build(&stored, &HashMap::new(), None, &Default::default(), None);
    let applied: HashMap<ItemKey, ItemJudgement> = items
        .iter()
        .map(|i| {
            let mut answer = expected(i);
            if i.kind == contracts::api::dashboard::ItemKind::Pr {
                let item = local
                    .items
                    .iter()
                    .find(|row| row.item.key == i.key)
                    .expect("local PR");
                answer.judgement.parts.retain(|p| {
                    item.item.score.parts.iter().any(|local_part| {
                        local_part.component == p.component
                            && matches!(
                                local_part.status,
                                PartStatus::Pending | PartStatus::Estimated
                            )
                    })
                });
            }
            (i.key.clone(), answer)
        })
        .collect();
    let view = snapshot::build(&stored, &applied, None, &Default::default(), None);
    let want: Vec<(&str, Tier, i32)> = view
        .items
        .iter()
        .map(|i| {
            (
                i.item.id.as_str(),
                i.item.score.tier,
                i.item.score.total_tenths,
            )
        })
        .collect();
    let got: Vec<(&str, Tier, i32)> = page
        .items
        .iter()
        .map(|i| (i.id.as_str(), i.score.tier, i.score.total_tenths))
        .collect();
    assert_eq!(got, want);
    assert!(page.items.iter().all(|i| {
        i.score.state != ScoreState::Unjudged
            && i.llm
                .as_ref()
                .is_some_and(|t| t.why == "Fake judgement." && !t.inherited)
    }));

    // Nothing changed: the next refresh reuses every judgement and creates no job.
    let again = w.refreshed().await;
    runner.abort();
    assert_eq!(again.ranking.map(|r| r.state), Some(RankingState::Finished));
    assert_eq!((again.judged, again.reused), (0, count));
    let jobs = w
        .state
        .db
        .jobs()
        .list_for_refresh(again.id, &[])
        .await
        .expect("jobs");
    assert!(jobs.is_empty());
    assert_eq!(judged.lock().expect("judged").len(), items.len());
}

#[tokio::test]
async fn refresh_with_rejudge_outdated_replaces_only_stale_answers() {
    use contracts::api::dashboard::{JudgementState, OutdatedBecause};

    let w = judged_world().await;
    let served = Arc::new(Mutex::new(Vec::new()));
    let runner = serve(w.state.clone(), Arc::clone(&served));
    w.refreshed().await;
    let key = w
        .items("?limit=500")
        .await
        .items
        .into_iter()
        .find(|item| item.llm.is_some())
        .expect("judged item")
        .key;
    let previous = w.summary(ALICE).await.revision;
    served.lock().expect("served").clear();
    let dashboard = w.state.db.dashboard();
    let mut stored = dashboard
        .judgements(DEFAULT_TENANT, "u1", std::slice::from_ref(&key))
        .await
        .expect("stored");
    stored[0].prompt_version -= 1;
    dashboard
        .save_judgements(DEFAULT_TENANT, "u1", &stored)
        .await
        .expect("age judgement");
    let initial = w.summary(ALICE).await;
    assert_eq!(initial.status_counts.outdated, 1);
    assert_ne!(initial.revision, previous);
    let page = w.items("?limit=500").await;
    let item = page
        .items
        .iter()
        .find(|item| item.key == key)
        .expect("item");
    let judgement = item.judgement.expect("judgement");
    assert_eq!(judgement.state, JudgementState::Outdated);
    assert_eq!(
        judgement.outdated_because,
        Some(OutdatedBecause::PromptChanged)
    );
    assert!(
        served.lock().expect("served").is_empty(),
        "reading My work starts no work"
    );

    let response = api::router(w.state.clone())
        .oneshot(
            Request::post("/api/v1/dashboard/refreshes")
                .header("cookie", ALICE)
                .header("x-csrf-token", "csrf")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"rejudge_outdated":true}"#))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let started: RefreshStatus = serde_json::from_slice(&bytes).expect("status");
    assert_eq!(w.settle(started.id).await.judged, 1);
    runner.abort();
    let served = served
        .lock()
        .expect("served")
        .iter()
        .map(|item| item.key.clone())
        .collect::<Vec<_>>();
    assert_eq!(served, [key]);
    assert_eq!(w.summary(ALICE).await.status_counts.outdated, 0);
}

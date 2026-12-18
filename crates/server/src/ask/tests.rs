//! Ask over the fixture pull request `acme/node-client#482`: the HTTP routes, the follower with a scripted
//! executor, and claim order and claim contents with the real queue over the runner routes.

use std::collections::HashMap;
use std::path::Path as FsPath;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use contracts::api::analyses::AnalysisState;
use contracts::api::events::AnalysisEvent;
use contracts::api::pr::PrSummary;
use contracts::api::questions::{AskQuestion, AskState};
use contracts::ids::{AnalysisId, FlowId, JobId, QuestionId, StepId};
use contracts::job::protocol::{Claim, ClaimResponse};
use contracts::job::result::{JobFailureKind, JobOutcome, JobResult};
use contracts::job::spec::{JobPriority, JobSpec};
use contracts::job::state::JobState;
use contracts::routes::{
    ASK_ANCHORED, ASK_PR_QUESTION, ASK_QUESTION, LIST_PR_QUESTIONS, LIST_QUESTIONS, RUNNER_CLAIM,
    RUNNER_RESULT,
};
use contracts::time::Timestamp;
use db::repo::analyses::NewAnalysis;
use db::repo::analyses::testing::{job_spec, seed_analysis};
use db::repo::documents::DocumentKind;
use db::repo::jobs::{JobStage, NewJob};
use db::repo::{DEFAULT_TENANT, Db};
use futures::channel::mpsc;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use http_body_util::BodyExt;
use jiff::SignedDuration;
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use super::*;
use crate::api::{router, runner_router};
use crate::config::tests::test_config;
use crate::jobs::executor::{ExecutorError, JobExecutor, JobHandle, JobRequest, JobUpdate};
use crate::jobs::progress::ProgressHub;
use crate::jobs::queue::QueueExecutor;
use crate::pipeline;
use crate::test_support::logs::LogCapture;
use crate::test_support::session_cookie;
use db::repo::analyses::testing::CREDENTIAL as CREDENTIAL_ID;

const WAIT: Duration = Duration::from_secs(20);
const QUESTION: &str = "Can broadcast_tx now send the same transaction twice?";

/// Answers jobs only when told to: every job's updates come from a channel the test feeds.
#[derive(Debug, Default)]
struct Scripted {
    submitted: Mutex<Vec<JobRequest>>,
    channels: Mutex<HashMap<JobId, Channel>>,
    cancelled: Mutex<Vec<JobId>>,
}

type Update = Result<JobUpdate, ExecutorError>;

#[derive(Debug)]
struct Channel {
    sender: mpsc::UnboundedSender<Update>,
    receiver: Option<mpsc::UnboundedReceiver<Update>>,
}

impl Channel {
    fn new() -> Self {
        let (sender, receiver) = mpsc::unbounded();
        Self {
            sender,
            receiver: Some(receiver),
        }
    }
}

impl Scripted {
    fn send(&self, job: JobId, update: JobUpdate) {
        let mut channels = self.channels.lock().expect("lock");
        let channel = channels.entry(job).or_insert_with(Channel::new);
        channel.sender.unbounded_send(Ok(update)).expect("send");
    }

    fn close(&self, job: JobId) {
        if let Some(channel) = self.channels.lock().expect("lock").get(&job) {
            channel.sender.close_channel();
        }
    }

    fn requests(&self) -> Vec<JobRequest> {
        self.submitted.lock().expect("lock").clone()
    }
}

impl JobExecutor for Scripted {
    fn submit(&self, request: JobRequest) -> BoxFuture<'_, Result<JobHandle, ExecutorError>> {
        let job_id = request.spec.job_id;
        self.submitted.lock().expect("lock").push(request);
        Box::pin(async move { Ok(JobHandle { job_id }) })
    }

    fn events(&self, handle: &JobHandle) -> BoxStream<'static, Update> {
        let mut channels = self.channels.lock().expect("lock");
        let channel = channels.entry(handle.job_id).or_insert_with(Channel::new);
        // A second follower of the same job (a restart) gets a fresh channel.
        let receiver = channel.receiver.take().unwrap_or_else(|| {
            *channel = Channel::new();
            channel.receiver.take().expect("fresh receiver")
        });
        Box::pin(receiver)
    }

    fn cancel(&self, handle: &JobHandle) -> BoxFuture<'_, Result<(), ExecutorError>> {
        self.cancelled.lock().expect("lock").push(handle.job_id);
        Box::pin(async { Ok(()) })
    }

    fn cancel_analysis(&self, _: AnalysisId) -> BoxFuture<'_, Result<(), ExecutorError>> {
        Box::pin(async { Ok(()) })
    }
}

struct Fixture {
    state: AppState,
    /// The finished analysis of the fixture pull request.
    analysis: AnalysisId,
    /// Another analysis (planning) of the tenant.
    other: AnalysisId,
    cookie: String,
    scripted: Arc<Scripted>,
    _dir: TempDir,
}

fn fixture_dir() -> std::path::PathBuf {
    FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pr-482")
}

fn fixture_json(path: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(fixture_dir().join(path)).expect("fixture"))
        .expect("JSON")
}

/// The fixture analysis, finished, with its stored outputs and pre-pass; `queue` runs the real job queue,
/// otherwise the scripted executor.
async fn fixture(queue: bool) -> Fixture {
    fixture_with(queue, None).await
}

/// [`fixture`] with GitHub App settings (`github`), so claims mint an installation token.
async fn fixture_with(queue: bool, github: Option<crate::config::GithubConfig>) -> Fixture {
    let dir = tempfile::tempdir().expect("temp dir");
    let built = Command::new(fixture_dir().join("repo/build-repo.sh"))
        .arg(dir.path().join("remotes/acme/node-client.git"))
        .output()
        .expect("build-repo.sh");
    assert!(built.status.success(), "{built:?}");
    let mut config = test_config();
    config.data_dir = dir.path().join("data");
    if let Some(github) = github {
        config.github = github;
    }
    config.github.clone_url =
        url::Url::parse(&format!("file://{}", dir.path().join("remotes").display())).expect("url");
    let db = Db::in_memory().await.expect("db");
    let other = seed_analysis(&db).await.expect("seed");
    let scripted = Arc::new(Scripted::default());
    let executor: Arc<dyn JobExecutor> = if queue {
        Arc::new(QueueExecutor::new(db.clone(), ProgressHub::default()))
    } else {
        scripted.clone()
    };
    let state = AppState::new(config, db, executor);
    let pr: PrSummary =
        serde_json::from_value(fixture_json("api-seed/default/pr-resolve.json")["pr"].clone())
            .expect("pr");
    let analysis = state
        .db
        .analyses()
        .create(
            NewAnalysis {
                id: AnalysisId::new_random(),
                tenant_id: DEFAULT_TENANT.to_owned(),
                pull_request_id: 1,
                base_sha: pr.base_sha,
                head_sha: pr.head_sha,
                language: Default::default(),
                created_by: "u1".to_owned(),
            },
            Timestamp::now(),
        )
        .await
        .expect("analysis")
        .id;
    let documents = state.db.documents();
    let now = Timestamp::now();
    documents
        .put(
            analysis,
            DocumentKind::Plan,
            "",
            &fixture_json("agent/plan.json"),
            now,
        )
        .await
        .expect("plan");
    documents
        .put(
            analysis,
            DocumentKind::PrContext,
            "",
            &fixture_json("agent/pr_context.json"),
            now,
        )
        .await
        .expect("pr context");
    for n in 1..=5 {
        let flow = fixture_json(&format!("agent/flow-{n}.json"));
        documents
            .put(analysis, DocumentKind::Flow, &format!("f{n}"), &flow, now)
            .await
            .expect("flow");
    }
    let summary = state
        .db
        .analyses()
        .summary(analysis)
        .await
        .expect("summary");
    let (mirror, files) = pipeline::pr_diff(&state, &summary).await.expect("diff");
    pipeline::prepass::ensure(&state, &summary, &mirror, &files)
        .await
        .expect("pre-pass");
    state
        .db
        .analyses()
        .set_state(
            analysis,
            &AnalysisState::Finished { total: 5 },
            Timestamp::now(),
        )
        .await
        .expect("finished");
    let cookie = session_cookie(&state, DEFAULT_TENANT).await;
    Fixture {
        state,
        analysis,
        other,
        cookie,
        scripted,
        _dir: dir,
    }
}

/// File-backed PR fixture with no analysis rows or assessment passes.
async fn private_fixture(queue: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let built = Command::new(fixture_dir().join("repo/build-repo.sh"))
        .arg(dir.path().join("remotes/acme/node-client.git"))
        .output()
        .unwrap();
    assert!(built.status.success());
    let mut config = test_config();
    config.data_dir = dir.path().join("data");
    config.github.clone_url =
        url::Url::parse(&format!("file://{}", dir.path().join("remotes").display())).unwrap();
    let db = Db::open(&dir.path().join("private.sqlite")).await.unwrap();
    db.users()
        .upsert_member(
            DEFAULT_TENANT,
            "u1",
            &db::repo::users::GithubProfile {
                github_id: 1,
                login: "lklimek".into(),
                name: None,
                avatar_url: None,
            },
            Timestamp::now(),
        )
        .await
        .unwrap();
    let pr: PrSummary =
        serde_json::from_value(fixture_json("api-seed/default/pr-resolve.json")["pr"].clone())
            .unwrap();
    let repo = db
        .repos()
        .upsert(DEFAULT_TENANT, &pr.repo, None)
        .await
        .unwrap();
    db.pull_requests()
        .upsert(DEFAULT_TENANT, repo.id, &pr, Timestamp::now())
        .await
        .unwrap();
    let scripted = Arc::new(Scripted::default());
    let state = if queue {
        AppState::with_queue(config, db)
    } else {
        AppState::new(config, db, scripted.clone())
    };
    let cookie = session_cookie(&state, DEFAULT_TENANT).await;
    Fixture {
        state,
        analysis: AnalysisId::new_random(),
        other: AnalysisId::new_random(),
        cookie,
        scripted,
        _dir: dir,
    }
}

async fn json_of(response: axum::response::Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

impl Fixture {
    async fn ask_as(
        &self,
        analysis: AnalysisId,
        step: &str,
        text: &str,
        cookie: &str,
        csrf: Option<&str>,
    ) -> (StatusCode, Value) {
        let path = ASK_QUESTION
            .path
            .replace("{id}", &analysis.to_string())
            .replace("{step_id}", step);
        let mut request = Request::post(path)
            .header(header::COOKIE, cookie)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(csrf) = csrf {
            request = request.header("x-csrf-token", csrf);
        }
        let request = request
            .body(Body::from(json!({ "text": text }).to_string()))
            .expect("request");
        json_of(
            router(self.state.clone())
                .oneshot(request)
                .await
                .expect("infallible"),
        )
        .await
    }

    /// Asks `text` about `anchor` through the anchored route.
    /// Posts `body` (text, anchor, parent) to the anchored-question route as the fixture user.
    async fn ask_body(&self, body: Value) -> (StatusCode, Value) {
        let path = ASK_ANCHORED
            .path
            .replace("{id}", &self.analysis.to_string());
        let request = Request::post(path)
            .header(header::COOKIE, &self.cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-csrf-token", "csrf")
            .body(Body::from(body.to_string()))
            .expect("request");
        json_of(
            router(self.state.clone())
                .oneshot(request)
                .await
                .expect("response"),
        )
        .await
    }

    /// Answers `question` with [`good_answer`] and waits until it is shown.
    async fn answer_with_good_answer(&self, question: QuestionId) {
        let job = self.scripted_job(question).await.spec.job_id;
        self.scripted
            .send(job, JobUpdate::OutputReady(good_answer()));
        self.scripted.send(job, succeeded(job, good_answer()));
        self.scripted.close(job);
        self.wait_for(question, |q| q.answered_at.is_some()).await;
    }

    async fn ask_anchored(&self, anchor: Value, text: &str) -> (StatusCode, Value) {
        let path = ASK_ANCHORED
            .path
            .replace("{id}", &self.analysis.to_string());
        let request = Request::post(path)
            .header(header::COOKIE, &self.cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-csrf-token", "csrf")
            .body(Body::from(
                json!({ "text": text, "anchor": anchor }).to_string(),
            ))
            .expect("request");
        json_of(
            router(self.state.clone())
                .oneshot(request)
                .await
                .expect("infallible"),
        )
        .await
    }

    async fn ask(&self, step: &str, text: &str) -> (StatusCode, Value) {
        self.ask_as(self.analysis, step, text, &self.cookie, Some("csrf"))
            .await
    }

    /// Asks `text` on `step` and returns the stored question's id.
    async fn asked(&self, step: &str, text: &str) -> QuestionId {
        let (status, body) = self.ask(step, text).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        serde_json::from_value(body["id"].clone()).expect("question id")
    }

    async fn list(&self) -> (StatusCode, Value) {
        let request = Request::get(
            LIST_QUESTIONS
                .path
                .replace("{id}", &self.analysis.to_string()),
        )
        .header(header::COOKIE, &self.cookie)
        .body(Body::empty())
        .expect("request");
        json_of(
            router(self.state.clone())
                .oneshot(request)
                .await
                .expect("infallible"),
        )
        .await
    }

    async fn question(&self, id: QuestionId) -> AskQuestion {
        self.state
            .db
            .questions()
            .get(id, Timestamp::now())
            .await
            .expect("question")
            .question
    }

    async fn wait_for(&self, id: QuestionId, done: impl Fn(&AskQuestion) -> bool) -> AskQuestion {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let question = self.question(id).await;
            if done(&question) {
                return question;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "question did not reach the expected state: {question:?}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// The scripted job of `question`, once submitted.
    async fn scripted_job(&self, question: QuestionId) -> JobRequest {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let found = self
                .scripted
                .requests()
                .into_iter()
                .find(|request| request.stage == JobStage::Ask(question));
            if let Some(request) = found {
                return request;
            }
            assert!(tokio::time::Instant::now() < deadline, "no job submitted");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// The question's queued job id, once submitted (real queue).
    async fn queued_job(&self, question: QuestionId) -> JobId {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let record = self
                .state
                .db
                .questions()
                .get(question, Timestamp::now())
                .await
                .expect("question");
            if let Some(job) = record.job_id {
                return job;
            }
            assert!(tokio::time::Instant::now() < deadline, "no job submitted");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn runner(&self, uri: &str, bearer: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::post(uri)
            .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .expect("request");
        json_of(
            runner_router(self.state.clone())
                .oneshot(request)
                .await
                .expect("infallible"),
        )
        .await
    }

    /// One runner claim for the pipeline credential.
    async fn claim(&self) -> Option<Claim> {
        let request = json!({
            "runner_id": "runner-1",
            "retired": [],
        });
        let secret = self.state.config.runner_secret.expose_secret().to_owned();
        let (status, body) = self.runner(RUNNER_CLAIM.path, &secret, request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        serde_json::from_value::<ClaimResponse>(body)
            .expect("claim response")
            .claim
    }

    async fn post_result(&self, claim: &Claim, outcome: JobOutcome) {
        let result = JobResult {
            assessment: None,
            report: None,
            job_id: claim.spec.job_id,
            attempt: claim.spec.attempt,
            outcome,
            session: None,
            usage: None,
            skills_commit: None,
            llm_call: None,
        };
        self.post_job_result(claim, result).await;
    }

    async fn post_job_result(&self, claim: &Claim, mut result: JobResult) {
        if let Some(session) = &mut result.session {
            session.preflight = claim
                .spec
                .working_session
                .as_ref()
                .and_then(|w| w.preflight.clone())
                .map(|mut p| {
                    if p.state == contracts::runtime::PreflightState::Pending {
                        p.state = contracts::runtime::PreflightState::Done;
                    }
                    Box::new(p)
                });
        }
        let uri = RUNNER_RESULT
            .path
            .replace("{id}", &claim.spec.job_id.to_string());
        let token = claim.job_token.expose().to_owned();
        let (status, body) = self
            .runner(&uri, &token, serde_json::to_value(&result).expect("result"))
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }

    /// A batch job of `analysis` on the pipeline credential.
    async fn batch_job(&self, analysis: AnalysisId, flow: &str) -> JobId {
        let mut spec = job_spec(analysis, contracts::agent::JobKind::AnalyseFlow);
        spec.payer.0 = CREDENTIAL_ID.to_owned();
        self.state
            .db
            .jobs()
            .enqueue(
                NewJob {
                    spec,
                    priority: JobPriority::Batch,
                    stage: JobStage::Flow(FlowId(flow.to_owned())),
                    generation: 0,
                },
                Timestamp::now(),
            )
            .await
            .expect("enqueue")
            .id
    }
}

fn answer(text: &str, evidence: Value) -> Value {
    json!({ "answer": text, "evidence": evidence })
}

fn good_answer() -> Value {
    answer(
        "mempool::broadcast_tx accepts each transaction once; does the node reject a repeated submit?",
        json!([{ "file": "src/mempool/mod.rs", "side": "head", "line": 126 }]),
    )
}

fn succeeded(job: JobId, output: Value) -> JobUpdate {
    JobUpdate::Finished {
        result: Box::new(JobResult {
            assessment: None,
            report: None,
            job_id: job,
            attempt: 1,
            outcome: JobOutcome::Succeeded { output },
            session: None,
            usage: None,
            skills_commit: None,
            llm_call: None,
        }),
        github_access: false,
    }
}

fn finished(job: JobId, outcome: JobOutcome) -> JobUpdate {
    JobUpdate::Finished {
        result: Box::new(JobResult {
            assessment: None,
            report: None,
            job_id: job,
            attempt: 1,
            outcome,
            session: None,
            usage: None,
            skills_commit: None,
            llm_call: None,
        }),
        github_access: false,
    }
}

fn event(seq: u32) -> JobUpdate {
    JobUpdate::Event(contracts::job::event::JobEvent {
        seq,
        at: Timestamp::now(),
        activity: contracts::job::event::ActivityKind::AgentMessage,
        summary: "reading".to_owned(),
    })
}

// --- Acceptance 1: routes -------------------------------------------------------------------------------

#[tokio::test]
async fn ask_history_reads_check_the_expected_browser_session() {
    let f = fixture(false).await;
    for path in [
        LIST_QUESTIONS.path.replace("{id}", &f.analysis.to_string()),
        pr_questions_path(),
    ] {
        for (csrf, expected) in [
            ("csrf", StatusCode::OK),
            ("old-session", StatusCode::FORBIDDEN),
        ] {
            let request = Request::get(&path)
                .header(header::COOKIE, &f.cookie)
                .header("x-csrf-token", csrf)
                .body(Body::empty())
                .expect("request");
            let response = router(f.state.clone())
                .oneshot(request)
                .await
                .expect("response");
            assert_eq!(response.status(), expected);
        }
    }
}

#[tokio::test]
async fn ask_question_is_accepted_pending_and_listed_after_reload() {
    let f = fixture(false).await;
    let (status, body) = f.ask("f1.5", &format!("  {QUESTION}\n")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["state"], "pending");
    assert_eq!(body["step_id"], "f1.5");
    assert_eq!(body["text"], QUESTION, "trimmed, otherwise as given");
    assert_eq!(body["answer"], Value::Null);
    assert!(body.get("resumes_at").is_none());
    let (status, listed) = f.list().await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed.as_array().map(Vec::len), Some(1));
    assert_eq!(listed[0]["id"], body["id"]);
    let id: QuestionId = serde_json::from_value(body["id"].clone()).expect("id");
    let record = f
        .state
        .db
        .questions()
        .get(id, Timestamp::now())
        .await
        .expect("stored");
    assert_eq!(record.user_id, "u1");
}

#[tokio::test]
async fn ask_rejects_steps_outside_the_tour_and_aliases() {
    let f = fixture(false).await;
    for step in ["f1.01", "f1.0", "f1.11", "f9.1", "f1", "x"] {
        let (status, body) = f.ask(step, QUESTION).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{step}: {body}");
        assert_eq!(body["code"], "not_found");
    }
    let (_, listed) = f.list().await;
    assert_eq!(listed, json!([]), "nothing stored");
}

#[tokio::test]
async fn ask_needs_a_finished_analysis_and_csrf_and_the_tenant() {
    let f = fixture(false).await;
    // The other analysis is planning.
    let (status, body) = f
        .ask_as(f.other, "f1.1", QUESTION, &f.cookie, Some("csrf"))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "analysis_not_finished");
    let (status, body) = f
        .ask_as(f.analysis, "f1.1", QUESTION, &f.cookie, None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "csrf_rejected");
    // A session of another tenant sees no analysis: not_found before any work.
    db::repo::analyses::testing::seed_tenant(&f.state.db, "other")
        .await
        .expect("tenant");
    let foreign = session_cookie(&f.state, "other").await;
    let (status, body) = f
        .ask_as(f.analysis, "f1.1", QUESTION, &foreign, Some("csrf"))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (_, listed) = f.list().await;
    assert_eq!(listed, json!([]), "nothing stored");
    assert!(f.scripted.requests().is_empty(), "no job submitted");
}

#[tokio::test]
async fn ask_rejects_blank_and_too_long_questions() {
    let f = fixture(false).await;
    let (status, body) = f.ask("f1.1", " \n ").await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::BAD_REQUEST, &json!("invalid_request"))
    );
    let long = "x".repeat(AskRequest::MAX_TEXT_CHARS + 1);
    let (status, body) = f.ask("f1.1", &long).await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::BAD_REQUEST, &json!("invalid_request"))
    );
    let fits = "é".repeat(AskRequest::MAX_TEXT_CHARS);
    let (status, body) = f.ask("f1.1", &fits).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "characters, not bytes: {body}"
    );
}

#[tokio::test]
async fn ask_snapshots_thread_options_and_keeps_context_out_of_the_question_limit() {
    let f = fixture(false).await;
    let anchor = json!({"kind": "step", "step_id": "f1.5", "lines": null});
    let context = format!("{}\nEnd of annotation evidence.", "é".repeat(6_000));
    let question = "Answer in English. Draft a GitHub review comment.";
    let oversized = "x".repeat(AskRequest::MAX_CONTEXT_BYTES + 1);
    let (status, error) = f
        .ask_body(json!({"anchor": anchor, "text": question, "context": oversized}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|text| text.contains("attached context"))
    );
    let first = json!({"language": "pl", "effort": "high"});
    let second = json!({"language": "ru", "effort": "low"});
    let (status, root) = f
        .ask_body(json!({
            "anchor": anchor, "text": question, "context": context, "options": first
        }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{root}");
    assert!(root["context"].as_str() == Some(context.as_str()));
    assert_eq!(root["text"], question);
    assert_eq!(root["options"], first);
    let root_id = serde_json::from_value(root["id"].clone()).expect("root");
    let (status, changed) = f.ask_body(json!({
        "anchor": anchor, "text": "Check the next line.", "parent_id": root_id, "options": second
    })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{changed}");
    let (status, inherited) = f
        .ask_body(json!({
            "anchor": anchor, "text": "What about teardown?", "parent_id": root_id
        }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{inherited}");
    assert_eq!(inherited["options"], second);
    let (_, reloaded) = f.list().await;
    assert_eq!(reloaded[0]["options"], first);
    let (_, independent) = f
        .ask_body(json!({"anchor": anchor, "text": "A different thread"}))
        .await;
    assert!(independent["options"].is_null());
    let request = f.scripted_job(root_id).await;
    assert_eq!(
        request.spec.model.reasoning_effort,
        contracts::job::spec::ReasoningEffort::High
    );
    assert!(request.spec.prompt.contains(&context));
    assert!(request.spec.prompt.contains(question));
    assert!(request.spec.prompt.contains("default is Polish"));
    assert!(
        request
            .spec
            .prompt
            .contains("explicit language request in the current question")
    );
    let next = f.scripted_job(id_of(&inherited)).await;
    assert_eq!(
        next.spec.model.reasoning_effort,
        contracts::job::spec::ReasoningEffort::Low
    );
    assert!(next.spec.prompt.contains("default is Russian"));
    assert!(
        next.spec
            .prompt
            .contains("earlier questions of this thread")
    );
    assert!(next.spec.prompt.contains("earlier attached review context"));
    assert!(next.spec.prompt.contains(&"é".repeat(4_000)));
    assert!(!next.spec.prompt.contains("End of annotation evidence."));
    let reset = json!({"language": null, "effort": null});
    let (status, body) = f
        .ask_body(json!({
            "anchor": anchor, "text": "Use defaults here.", "parent_id": root_id, "options": reset
        }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["options"], reset);
    assert_eq!(
        f.scripted_job(id_of(&body))
            .await
            .spec
            .model
            .reasoning_effort,
        contracts::job::spec::ReasoningEffort::Medium
    );
}

// --- Acceptance 6: limits -------------------------------------------------------------------------------

#[tokio::test]
async fn ask_limits_questions_per_user_and_hour() {
    let f = fixture(false).await;
    for _ in 0..MAX_QUESTIONS_PER_USER_PER_HOUR {
        let stored = f
            .state
            .db
            .questions()
            .create(
                NewQuestion {
                    id: QuestionId::new_random(),
                    analysis_id: f.analysis,
                    anchor: contracts::api::questions::AskAnchor::Step {
                        step_id: StepId("f1.1".to_owned()),
                        lines: None,
                    },
                    parent_id: None,
                    user_id: "u1".to_owned(),
                    text: "earlier".to_owned(),
                    context: None,
                    options: None,
                },
                QuestionLimits {
                    per_analysis: u32::MAX,
                    per_user: u32::MAX,
                    user_window_start: Timestamp::now(),
                },
                Timestamp::now(),
            )
            .await
            .expect("create");
        assert!(matches!(stored, Asked::Stored(_)));
    }
    let (status, body) = f.ask("f1.1", QUESTION).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains("in the last hour")),
        "{body}"
    );
}

// --- Acceptance 2: the job --------------------------------------------------------------------------------

#[tokio::test]
async fn ask_job_goes_through_the_executor_as_an_interactive_ask_job() {
    let f = fixture(false).await;
    let id = f.asked("f1.5", QUESTION).await;
    let request = f.scripted_job(id).await;
    assert_eq!(request.priority, JobPriority::Interactive);
    assert_eq!(request.generation, 0);
    let spec: &JobSpec = &request.spec;
    assert_eq!(spec.kind, contracts::agent::JobKind::Ask);
    assert_eq!(spec.target.analysis_id(), Some(f.analysis));
    assert!(
        spec.prompt.contains(QUESTION),
        "the question is in the prompt"
    );
    assert!(spec.prompt.contains("f1.5"));
    assert_eq!(spec.context_pack, None, "built at claim");
    assert_eq!(spec.skills, ["severity"], "shared rules require severity");
    assert_eq!(spec.session, None, "set at claim");
    assert_eq!(spec.payer.0, CREDENTIAL_ID);
    assert_eq!(spec.access, contracts::job::access::AgentAccess::default());
    assert_eq!(
        f.state
            .db
            .questions()
            .get(id, Timestamp::now())
            .await
            .expect("q")
            .job_id,
        Some(spec.job_id)
    );
}

#[tokio::test]
async fn ask_answer_stored_and_streamed() {
    let f = fixture(false).await;
    let mut events = f.state.progress.subscribe(f.analysis);
    let id = f.asked("f1.5", QUESTION).await;
    let job = f.scripted_job(id).await.spec.job_id;
    f.scripted.send(job, event(1));
    f.wait_for(id, |q| q.state == AskState::Answering).await;
    f.scripted.send(job, JobUpdate::OutputReady(good_answer()));
    let ready = f.wait_for(id, |q| q.state == AskState::Answered).await;
    // A compaction event after the ready answer keeps it shown.
    f.scripted.send(job, event(2));
    f.scripted.send(job, succeeded(job, good_answer()));
    f.scripted.close(job);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let stored = f.question(id).await;
    assert_eq!(stored.state, AskState::Answered);
    assert_eq!(stored.answer, ready.answer);
    let answer = stored.answer.expect("answer");
    assert!(answer.answer.starts_with("mempool::broadcast_tx"));
    let mut states = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let AnalysisEvent::Question { question } = event {
            assert_eq!(question.id, id);
            states.push(question.state);
        }
    }
    assert_eq!(
        states,
        [
            AskState::Pending,
            AskState::Answering,
            AskState::Answered,
            AskState::Answered
        ]
    );
    // Survives a reload: the list and the SSE snapshot read it back.
    let (_, listed) = f.list().await;
    assert_eq!(listed[0]["state"], "answered");
    assert_eq!(listed[0]["answer"]["answer"], answer.answer);
}

#[tokio::test]
async fn invalid_answers_fail_the_question_and_are_never_shown() {
    let f = fixture(false).await;
    let unfit = [
        json!({ "answer": "missing evidence" }),
        answer("Is <img src=x onerror=alert(1)> safe?", json!([])),
        answer("See https://evil.example/x for details?", json!([])),
        answer("This retry has no risk at all.", json!([])),
        answer(&"x".repeat(MAX_ANSWER_CHARS + 1), json!([])),
        answer(
            "Is the file there?",
            json!([{ "file": "src/no-such-file.rs", "side": "head", "line": 1 }]),
        ),
    ];
    for output in unfit {
        let id = f.asked("f1.5", QUESTION).await;
        let job = f.scripted_job(id).await.spec.job_id;
        f.scripted.send(job, JobUpdate::OutputReady(output.clone()));
        f.scripted.send(job, succeeded(job, output.clone()));
        let failed = f.wait_for(id, |q| q.state == AskState::Failed).await;
        assert_eq!(failed.answer, None, "{output}");
        assert_eq!(
            failed.failure.as_deref(),
            Some(job::UNFIT_ANSWER),
            "{output}"
        );
    }
}

/// The real failure path: the runner's result carries the provider's text (with a URL and the attempt's
/// installation token) in the outcome and in `llm_call`. The operator log may carry it scrubbed, at warn; no log
/// line carries a secret or the question, and no response, event or stored question carries the provider's text.
#[tokio::test]
async fn failed_ask_shows_a_plain_sentence_and_logs_no_secret_or_question() {
    use contracts::job::result::{LlmCallOutcome, LlmCallStatus};

    use crate::github::app_token::tests::{
        MINTED_TOKEN, github_config, minted, mount_installation, mount_mint, write_key,
    };

    let capture = LogCapture::start();
    let keys = tempfile::tempdir().expect("temp dir");
    let github = wiremock::MockServer::start().await;
    mount_installation(&github).await;
    mount_mint(&github, minted(Timestamp::now()), 1).await;
    let f = fixture_with(true, Some(github_config(&github, write_key(keys.path())))).await;
    let mut events = f.state.progress.subscribe(f.analysis);
    let marker = "question-text-marker-7f3a";
    let id = f.asked("f1.5", &format!("{QUESTION} {marker}")).await;
    f.queued_job(id).await;
    let claim = f.claim().await.expect("the ask job");
    assert!(
        claim.spec.access.github.is_some(),
        "an installation token was minted"
    );
    let provider_url = "https://api.provider.example/v1/responses?trace=4411";
    let provider_text =
        format!("401 Unauthorized from {provider_url}: token {MINTED_TOKEN} rejected");
    f.post_job_result(
        &claim,
        JobResult {
            assessment: None,
            report: None,
            job_id: claim.spec.job_id,
            attempt: claim.spec.attempt,
            outcome: JobOutcome::Failed {
                kind: JobFailureKind::ProviderFailed,
                message: provider_text.clone(),
            },
            session: None,
            usage: None,
            skills_commit: None,
            llm_call: Some(LlmCallOutcome {
                at: Timestamp::now(),
                status: LlmCallStatus::NotWorking {
                    message: provider_text.clone(),
                    diagnostic: None,
                },
            }),
        },
    )
    .await;
    let failed = f.wait_for(id, |q| q.state == AskState::Failed).await;
    assert!(
        failed
            .failure
            .as_deref()
            .is_some_and(|failure| failure.ends_with("Ask again.")),
        "{failed:?}"
    );

    let stored = format!(
        "{:?}",
        f.state
            .db
            .questions()
            .get(id, Timestamp::now())
            .await
            .expect("q")
    );
    let (_, listed) = f.list().await;
    let mut streamed = String::new();
    while let Ok(event) = events.try_recv() {
        streamed.push_str(&serde_json::to_string(&event).expect("event"));
    }
    assert!(streamed.contains("\"failed\""), "{streamed}");
    for (place, text) in [
        ("stored", stored),
        ("list", listed.to_string()),
        ("sse", streamed),
    ] {
        for provider in [
            "api.provider.example",
            "401 Unauthorized",
            "ghs_",
            "[redacted]",
        ] {
            assert!(!text.contains(provider), "{place} shows {provider}: {text}");
        }
    }

    let logs = capture.text();
    assert!(
        logs.contains("LLM call failed") && logs.contains(provider_url),
        "the operator log keeps the scrubbed provider text:\n{logs}"
    );
    let config = &f.state.config;
    for secret in [
        MINTED_TOKEN,
        claim.job_token.expose(),
        config.runner_secret.expose_secret(),
        config.memcan.token.expose_secret(),
        config.github.client_secret.expose_secret(),
        marker,
    ] {
        assert!(!logs.contains(secret), "{secret} logged:\n{logs}");
    }
}

// --- Acceptance 4: states ---------------------------------------------------------------------------------

#[tokio::test]
async fn requeued_attempt_returns_a_ready_answer_to_answering() {
    let f = fixture(false).await;
    let id = f.asked("f1.5", QUESTION).await;
    let job = f.scripted_job(id).await.spec.job_id;
    f.scripted.send(job, JobUpdate::OutputReady(good_answer()));
    f.wait_for(id, |q| q.state == AskState::Answered).await;
    f.scripted.send(job, JobUpdate::Requeued { attempt: 2 });
    let again = f.wait_for(id, |q| q.state == AskState::Answering).await;
    assert_eq!(again.answer, None);
    f.scripted.send(job, finished(job, JobOutcome::Cancelled));
    let cancelled = f.wait_for(id, |q| q.state == AskState::Failed).await;
    assert_eq!(cancelled.failure.as_deref(), Some(job::CANCELLED));
}

#[tokio::test]
async fn usage_limit_pauses_the_question_with_its_reset_time() {
    let f = fixture(true).await;
    let id = f.asked("f1.5", QUESTION).await;
    f.queued_job(id).await;
    let claim = f.claim().await.expect("the ask job");
    let resets_at = Timestamp::from_second(Timestamp::now().as_second() + 3600).expect("time");
    f.post_result(
        &claim,
        JobOutcome::UsageLimited {
            resets_at: Some(resets_at),
        },
    )
    .await;
    let paused = f
        .wait_for(id, |q| {
            q.state == AskState::Pending && q.resumes_at.is_some()
        })
        .await;
    assert_eq!(paused.resumes_at, Some(resets_at));
    let (_, listed) = f.list().await;
    assert_eq!(
        listed[0]["resumes_at"],
        serde_json::to_value(resets_at).expect("time")
    );
}

#[tokio::test]
async fn explicit_pr_removal_cancels_its_open_questions_and_refuses_new_ones() {
    let f = fixture(true).await;
    let id = f.asked("f1.5", QUESTION).await;
    let job = f.queued_job(id).await;
    // Explicit PR removal requests archival deletion and cancels its jobs.
    f.state
        .db
        .analyses()
        .request_session_drop(1)
        .await
        .expect("drop");
    f.state
        .executor
        .cancel_analysis(f.analysis)
        .await
        .expect("cancel");
    let failed = f.wait_for(id, |q| q.state == AskState::Failed).await;
    assert_eq!(failed.failure.as_deref(), Some(job::SUPERSEDED));
    assert_eq!(
        f.state.db.jobs().get(job).await.expect("job").state,
        JobState::Cancelled
    );
    let (status, body) = f.ask("f1.5", QUESTION).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
}

#[tokio::test]
async fn restart_follows_open_questions_to_their_end() {
    let f = fixture(false).await;
    // Stopped after storing, before submitting.
    let unsent = match f
        .state
        .db
        .questions()
        .create(
            NewQuestion {
                id: QuestionId::new_random(),
                analysis_id: f.analysis,
                anchor: contracts::api::questions::AskAnchor::Step {
                    step_id: StepId("f2.1".to_owned()),
                    lines: None,
                },
                parent_id: None,
                user_id: "u1".to_owned(),
                text: QUESTION.to_owned(),
                context: None,
                options: None,
            },
            QuestionLimits {
                per_analysis: 10,
                per_user: 10,
                user_window_start: Timestamp::now(),
            },
            Timestamp::now(),
        )
        .await
        .expect("create")
    {
        Asked::Stored(record) => record.question.id,
        other => panic!("{other:?}"),
    };
    // Stopped while the agent was answering: a job whose updates stream ends without a result.
    let running = f.asked("f1.5", QUESTION).await;
    let job = f.scripted_job(running).await.spec.job_id;
    f.scripted.send(job, event(1));
    f.wait_for(running, |q| q.state == AskState::Answering)
        .await;

    assert!(resume_unanswered(&f.state).await.expect("resume") >= 1);
    let resent = f.scripted_job(unsent).await.spec.job_id;
    f.scripted.send(resent, succeeded(resent, good_answer()));
    f.wait_for(unsent, |q| q.state == AskState::Answered).await;
    // The follower of the running question is still there; the job's stream ends without a result.
    f.scripted.close(job);
    let failed = f.wait_for(running, |q| q.state == AskState::Failed).await;
    assert_eq!(failed.failure.as_deref(), Some(job::SERVER_ERROR));
}

impl Fixture {
    /// The state a stopped server left: a question on its claimed `ask` job, and no follower.
    async fn stopped_on_a_claimed_job(&self) -> (QuestionId, Claim) {
        let Asked::Stored(record) = self
            .state
            .db
            .questions()
            .create(
                NewQuestion {
                    id: QuestionId::new_random(),
                    analysis_id: self.analysis,
                    anchor: contracts::api::questions::AskAnchor::Step {
                        step_id: StepId("f1.5".to_owned()),
                        lines: None,
                    },
                    parent_id: None,
                    user_id: "u1".to_owned(),
                    text: QUESTION.to_owned(),
                    context: None,
                    options: None,
                },
                QuestionLimits {
                    per_analysis: 10,
                    per_user: 10,
                    user_window_start: Timestamp::now(),
                },
                Timestamp::now(),
            )
            .await
            .expect("create")
        else {
            panic!("stored");
        };
        let id = record.question.id;
        let mut spec = job_spec(self.analysis, contracts::agent::JobKind::Ask);
        spec.payer.0 = CREDENTIAL_ID.to_owned();
        let handle = self
            .state
            .executor
            .submit(JobRequest {
                spec,
                priority: JobPriority::Interactive,
                stage: JobStage::Ask(id),
                generation: 0,
                pr_repo: Some(contracts::common::RepoRef {
                    owner: "acme".to_owned(),
                    name: "node-client".to_owned(),
                }),
            })
            .await
            .expect("submit");
        self.state
            .db
            .questions()
            .set_job(id, handle.job_id)
            .await
            .expect("link");
        let claim = self.claim().await.expect("the ask job");
        assert_eq!(claim.spec.job_id, handle.job_id);
        (id, claim)
    }

    /// Stores what the follower stores for a ready output that passed the checks.
    async fn provisionally_answered(&self, id: QuestionId, output: Value) {
        let output = serde_json::from_value(output).expect("ask output");
        self.state
            .db
            .questions()
            .update(id, &QuestionUpdate::Provisional(output), Timestamp::now())
            .await
            .expect("provisional answer");
    }
}

#[tokio::test]
async fn restart_with_the_real_queue_follows_the_running_job_without_resubmitting() {
    let f = fixture(true).await;
    let (id, claim) = f.stopped_on_a_claimed_job().await;
    assert_eq!(resume_unanswered(&f.state).await.expect("resume"), 1);
    f.post_result(
        &claim,
        JobOutcome::Succeeded {
            output: good_answer(),
        },
    )
    .await;
    f.wait_for(id, |q| q.state == AskState::Answered).await;
    let jobs = f
        .state
        .db
        .jobs()
        .list_for_analysis(f.analysis, &[])
        .await
        .expect("jobs");
    assert_eq!(
        jobs.len(),
        1,
        "the running job is followed, not submitted again"
    );
}

#[tokio::test]
async fn restart_after_the_job_result_replaces_a_provisional_answer_with_the_final_one() {
    let f = fixture(true).await;
    let (id, claim) = f.stopped_on_a_claimed_job().await;
    f.provisionally_answered(id, answer("Is the ready answer final?", json!([])))
        .await;
    // The result arrived; the server stopped before the follower applied it.
    f.post_result(
        &claim,
        JobOutcome::Succeeded {
            output: good_answer(),
        },
    )
    .await;
    resume_unanswered(&f.state).await.expect("resume");
    let expected = serde_json::from_value(good_answer()).expect("output");
    let done = f
        .wait_for(id, |q| q.answer.as_ref() == Some(&expected))
        .await;
    assert_eq!(done.state, AskState::Answered);
    let record = f
        .state
        .db
        .questions()
        .get(id, Timestamp::now())
        .await
        .expect("q");
    assert!(record.question.answered_at.is_some(), "final");
}

#[tokio::test]
async fn restart_after_a_cancelled_result_withdraws_a_provisional_answer() {
    let f = fixture(true).await;
    let (id, claim) = f.stopped_on_a_claimed_job().await;
    f.provisionally_answered(id, good_answer()).await;
    f.post_result(&claim, JobOutcome::Cancelled).await;
    resume_unanswered(&f.state).await.expect("resume");
    let failed = f.wait_for(id, |q| q.state == AskState::Failed).await;
    assert_eq!(failed.answer, None);
    assert_eq!(failed.failure.as_deref(), Some(job::CANCELLED));
    let (_, listed) = f.list().await;
    assert_eq!(listed[0]["answer"], Value::Null, "withdrawn from the list");
}

#[tokio::test]
async fn restart_after_the_lease_expired_withdraws_the_provisional_answer_of_the_lost_attempt() {
    let f = fixture(true).await;
    let (id, claim) = f.stopped_on_a_claimed_job().await;
    f.provisionally_answered(id, good_answer()).await;
    // While the server was down the attempt's lease passed: the job is queued again, its ready output dropped.
    crate::jobs::queue::expire_leases(
        &f.state.db,
        Timestamp::now() + SignedDuration::from_hours(1),
    )
    .await
    .expect("expire");
    assert_eq!(
        f.state
            .db
            .jobs()
            .get(claim.spec.job_id)
            .await
            .expect("job")
            .state,
        JobState::Queued
    );
    resume_unanswered(&f.state).await.expect("resume");
    let withdrawn = f.wait_for(id, |q| q.answer.is_none()).await;
    assert_ne!(withdrawn.state, AskState::Answered, "{withdrawn:?}");
    // The next attempt answers again.
    let claim = f.claim().await.expect("the next attempt");
    f.post_result(
        &claim,
        JobOutcome::Succeeded {
            output: good_answer(),
        },
    )
    .await;
    f.wait_for(id, |q| q.state == AskState::Answered).await;
    let record = f
        .state
        .db
        .questions()
        .get(id, Timestamp::now())
        .await
        .expect("q");
    assert!(record.question.answered_at.is_some(), "final");
}

#[tokio::test]
async fn restart_shows_again_a_provisional_answer_whose_attempt_still_runs() {
    let f = fixture(true).await;
    let (id, claim) = f.stopped_on_a_claimed_job().await;
    // The runner reported the ready output and the follower stored it; then the server stopped.
    let uri = contracts::routes::RUNNER_OUTPUT
        .path
        .replace("{id}", &claim.spec.job_id.to_string());
    let ready = contracts::job::protocol::OutputReady {
        attempt: claim.spec.attempt,
        output: good_answer(),
    };
    let token = claim.job_token.expose().to_owned();
    let (status, body) = f
        .runner(&uri, &token, serde_json::to_value(&ready).expect("ready"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    f.provisionally_answered(id, good_answer()).await;
    resume_unanswered(&f.state).await.expect("resume");
    let shown = f
        .wait_for(id, |q| q.state == AskState::Answered && q.answer.is_some())
        .await;
    assert_eq!(
        shown.answer,
        Some(serde_json::from_value(good_answer()).expect("output"))
    );
    let record = f
        .state
        .db
        .questions()
        .get(id, Timestamp::now())
        .await
        .expect("q");
    assert_eq!(
        record.question.answered_at, None,
        "still provisional before the result"
    );
    f.post_result(
        &claim,
        JobOutcome::Succeeded {
            output: good_answer(),
        },
    )
    .await;
    let deadline = tokio::time::Instant::now() + WAIT;
    while f
        .state
        .db
        .questions()
        .get(id, Timestamp::now())
        .await
        .expect("q")
        .question
        .answered_at
        .is_none()
    {
        assert!(tokio::time::Instant::now() < deadline, "never final");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn real_queue_claim_preserves_ask_effort_for_analysis_and_standalone_comments() {
    use contracts::job::spec::{ModelChoice, ReasoningEffort};
    use db::repo::settings::LlmSelectionUpdate;

    for standalone in [false, true] {
        let f = if standalone {
            private_fixture(true).await
        } else {
            fixture(true).await
        };
        let anchor = if standalone {
            let item = comment_item(&f.state, "private-effort").await;
            json!({"kind": "comment_item", "item": item.id})
        } else {
            json!({"kind": "step", "step_id": "f1.5", "lines": null})
        };
        let model = "gpt-6.2-sol";
        let settings = f.state.db.settings();
        let now = Timestamp::now();
        settings
            .set_llm_selection(
                "u1",
                LlmSelectionUpdate::Model(ModelChoice {
                    model: model.to_owned(),
                    reasoning_effort: ReasoningEffort::High,
                }),
                now,
            )
            .await
            .expect("payer model");
        settings
            .set_llm_selection(
                "u1",
                LlmSelectionUpdate::AskEffort(ReasoningEffort::Low),
                now,
            )
            .await
            .expect("payer Ask effort");
        for (options, expected_effort) in [
            (
                json!({"language": "pl", "effort": "high"}),
                ReasoningEffort::High,
            ),
            (Value::Null, ReasoningEffort::Low),
        ] {
            let request = json!({"text": QUESTION, "anchor": anchor, "options": options});
            let (status, body) = if standalone {
                ask_on_pr_body(&f, request).await
            } else {
                f.ask_body(request).await
            };
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let id = id_of(&body);
            let job = f.queued_job(id).await;
            let claim = f.claim().await.expect("runner claim");
            assert_eq!(claim.spec.job_id, job);
            assert_eq!(claim.spec.payer.0, "u1");
            assert_eq!(
                claim.spec.target.analysis_id(),
                (!standalone).then_some(f.analysis)
            );
            assert_eq!(claim.spec.model.model, model);
            assert_eq!(
                claim.spec.model.reasoning_effort, expected_effort,
                "standalone: {standalone}"
            );
            f.post_result(
                &claim,
                JobOutcome::Succeeded {
                    output: good_answer(),
                },
            )
            .await;
            f.wait_for(id, |q| q.answered_at.is_some()).await;
        }
    }
}

// --- Acceptance 3: claim order, one ask at a time ----------------------------------------------------------

#[tokio::test]
async fn ask_claimed_before_batch() {
    let f = fixture(true).await;
    let batch = f.batch_job(f.other, "f1").await;
    let id = f.asked("f1.5", QUESTION).await;
    let ask_job = f.queued_job(id).await;
    let claim = f.claim().await.expect("a job");
    assert_eq!(
        claim.spec.job_id, ask_job,
        "the ask job overtakes the older batch job"
    );
    f.post_result(
        &claim,
        JobOutcome::Succeeded {
            output: good_answer(),
        },
    )
    .await;
    f.wait_for(id, |q| q.state == AskState::Answered).await;
    let next = f.claim().await.expect("the batch job");
    assert_eq!(next.spec.job_id, batch);
}

#[tokio::test]
async fn ask_never_preempts_a_running_job_and_questions_of_one_analysis_run_one_at_a_time() {
    let f = fixture(true).await;
    let batch = f.batch_job(f.other, "f1").await;
    let later_batch = f.batch_job(f.other, "f2").await;
    let running = f.claim().await.expect("the batch job");
    assert_eq!(running.spec.job_id, batch);
    // Jobs queue in submission order; each follower submits on its own, so the second is asked once the first
    // job is queued.
    let first = f.asked("f1.5", "first?").await;
    let first_job = f.queued_job(first).await;
    let second = f.asked("f1.5", "second?").await;
    let second_job = f.queued_job(second).await;
    assert_eq!(
        f.claim().await.map(|claim| claim.spec.job_id),
        None,
        "no pre-emption"
    );
    f.post_result(&running, JobOutcome::Cancelled).await;
    let claim = f.claim().await.expect("an ask job");
    assert_eq!(
        claim.spec.job_id, first_job,
        "ask before the next batch job, oldest first"
    );
    assert_eq!(
        f.state.db.jobs().get(second_job).await.expect("job").state,
        JobState::Queued,
        "the second question waits queued"
    );
    f.post_result(
        &claim,
        JobOutcome::Succeeded {
            output: good_answer(),
        },
    )
    .await;
    let claim = f.claim().await.expect("the second ask");
    assert_eq!(claim.spec.job_id, second_job);
    assert!(f.state.db.jobs().get(later_batch).await.expect("job").state == JobState::Queued);
}

/// After a lost session the runner starts a new one with the context pack and the prompt: the stored project
/// profile must be in that input, as data.
#[tokio::test]
async fn ask_after_a_lost_session_still_has_the_project_profile() {
    let f = fixture(true).await;
    let marker = "PROFILE-ONLY-MARKER-7193: the ledger is the risky part";
    f.state
        .db
        .documents()
        .put(
            f.analysis,
            DocumentKind::MemcanProfile,
            "",
            &json!({"memcan": "checked", "text": marker}),
            Timestamp::now(),
        )
        .await
        .expect("profile lookup");
    let question = f.asked("f1.5", QUESTION).await;
    f.queued_job(question).await;
    let claim = f.claim().await.expect("ask");
    let input = format!(
        "{}\n{}",
        claim.spec.context_pack.as_deref().unwrap_or_default(),
        claim.spec.prompt
    );
    let fenced = input
        .split("<<<DATA ")
        .find(|block| block.contains("project profile: MemCan memory"))
        .unwrap_or_default();
    assert!(fenced.contains(marker), "{input}");
}

#[tokio::test]
async fn ask_on_an_older_analysis_resumes_the_pr_session_from_a_new_head() {
    let f = fixture(true).await;
    let previous = f.state.db.analyses().get(f.analysis).await.unwrap();
    let next = f
        .state
        .db
        .analyses()
        .create(
            db::repo::analyses::NewAnalysis {
                id: AnalysisId::new_random(),
                tenant_id: previous.tenant_id,
                pull_request_id: previous.pull_request_id,
                base_sha: previous.base_sha,
                head_sha: contracts::ids::CommitSha("b".repeat(40)),
                language: contracts::common::LlmLanguage::Pl,
                created_by: previous.created_by,
            },
            Timestamp::now(),
        )
        .await
        .unwrap();
    f.state
        .db
        .analyses()
        .set_session(next.id, "new-head-thread", None)
        .await
        .unwrap();
    let question = f.asked("f1.5", QUESTION).await;
    f.queued_job(question).await;
    let claim = f.claim().await.unwrap();
    let target = claim.spec.target.pull_request().unwrap();
    assert_eq!(target.analysis_id, f.analysis);
    assert_eq!(target.pull_request_id, previous.pull_request_id);
    assert_eq!(target.repo.head_sha, previous.head_sha);
    assert_eq!(claim.spec.session.unwrap().thread_id, "new-head-thread");
    assert!(claim.spec.prompt.contains(&previous.head_sha.0));
}

#[tokio::test]
async fn ask_resumes_analysis_session_with_a_context_pack_of_the_step() {
    let f = fixture(true).await;
    f.state
        .db
        .analyses()
        .set_session(f.analysis, "thread-482", None)
        .await
        .expect("session");
    let earlier = f.asked("f1.5", "Is the retry bounded?").await;
    f.queued_job(earlier).await;
    let claim = f.claim().await.expect("first ask");
    let earlier_answer = answer("Is max_attempts read from the config?", json!([]));
    f.post_result(
        &claim,
        JobOutcome::Succeeded {
            output: earlier_answer,
        },
    )
    .await;
    f.wait_for(earlier, |q| q.state == AskState::Answered).await;
    let other_step = f.asked("f2.1", "Unrelated?").await;
    f.queued_job(other_step).await;
    let claim = f.claim().await.expect("second ask");
    f.post_result(
        &claim,
        JobOutcome::Succeeded {
            output: good_answer(),
        },
    )
    .await;
    f.wait_for(other_step, |q| q.state == AskState::Answered)
        .await;

    let third = f.asked("f1.5", QUESTION).await;
    f.queued_job(third).await;
    let claim = f.claim().await.expect("third ask");
    let session = claim.spec.session.as_ref().expect("the analysis's session");
    assert_eq!(session.thread_id, "thread-482");
    let pack = claim
        .spec
        .context_pack
        .as_deref()
        .expect("pack for a lost session");
    assert!(pack.contains("asked step f1.5 (full analysis)"), "{pack}");
    assert!(
        pack.contains("Is the retry bounded?"),
        "earlier question of the step"
    );
    assert!(
        pack.contains("Is max_attempts read from the config?"),
        "its answer"
    );
    assert!(
        pack.contains("Unrelated?"),
        "own questions of other steps survive a re-fork"
    );
    let memcan = claim.spec.access.memcan.as_ref().expect("MemCan endpoint");
    assert!(!memcan.allow_write, "an Ask job never gets a write tool");
    assert_eq!(
        claim.spec.access.github, None,
        "no App installed in the test config"
    );
}

#[tokio::test]
async fn private_questions_never_expose_another_asker() {
    use db::repo::users::GithubProfile;
    let f = fixture(false).await;
    f.state
        .db
        .users()
        .upsert_member(
            DEFAULT_TENANT,
            "u2",
            &GithubProfile {
                github_id: 2,
                login: "colleague".to_owned(),
                name: None,
                avatar_url: None,
            },
            Timestamp::now(),
        )
        .await
        .expect("second user");
    let (_, mine) = f.ask("f1.5", QUESTION).await;
    assert_eq!(mine["asked_by"], "lklimek");
    assert_eq!(mine["mine"], true);
    f.state
        .db
        .questions()
        .create(
            NewQuestion {
                id: QuestionId::new_random(),
                analysis_id: f.analysis,
                anchor: contracts::api::questions::AskAnchor::Step {
                    step_id: StepId("f1.5".to_owned()),
                    lines: None,
                },
                parent_id: None,
                user_id: "u2".to_owned(),
                text: "Another user's question".to_owned(),
                context: None,
                options: None,
            },
            QuestionLimits {
                per_analysis: 100,
                per_user: 100,
                user_window_start: Timestamp::now(),
            },
            Timestamp::now(),
        )
        .await
        .expect("question");
    let (_, listed) = f.list().await;
    assert_eq!(listed[0]["mine"], true);
    assert_eq!(listed.as_array().expect("list").len(), 1);
    assert!(!listed.to_string().contains("Another user"));
    let foreign_cookie = crate::test_support::other_user_cookie(&f.state).await;
    let response = router(f.state.clone())
        .oneshot(
            Request::get(LIST_QUESTIONS.path.replace("{id}", &f.analysis.to_string()))
                .header(header::COOKIE, &foreign_cookie)
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    let (status, other) = json_of(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(other.as_array().expect("list").len(), 1);
    assert_eq!(other[0]["text"], "Another user's question");
    assert_eq!(other[0]["mine"], true);
    assert_eq!(other[0]["asked_by"], "colleague");
}

#[tokio::test]
async fn analysis_reports_only_the_current_users_stored_state() {
    let f = fixture(false).await;
    let read = || async {
        let response = router(f.state.clone())
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/analyses/{}", f.analysis))
                    .header(header::COOKIE, &f.cookie)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        json_of(response).await.1
    };
    f.state
        .db
        .users()
        .upsert_member(
            DEFAULT_TENANT,
            "u2",
            &db::repo::users::GithubProfile {
                github_id: 2,
                login: "colleague".to_owned(),
                name: None,
                avatar_url: None,
            },
            Timestamp::now(),
        )
        .await
        .expect("second user");
    f.state
        .db
        .review_states()
        .put(
            "u2",
            f.analysis,
            &contracts::api::review::ReviewState::default(),
            Timestamp::now(),
        )
        .await
        .expect("colleague state");
    assert_eq!(read().await["has_my_state"], false);
    f.state
        .db
        .review_states()
        .put(
            "u1",
            f.analysis,
            &contracts::api::review::ReviewState::default(),
            Timestamp::now(),
        )
        .await
        .expect("state");
    assert_eq!(
        read().await["has_my_state"],
        true,
        "even an explicitly saved empty state exists"
    );
}

#[tokio::test]
async fn private_working_thread_is_committed_without_advancing_analytic_and_reforks_after_advance()
{
    use contracts::job::result::{SessionOutcome, SessionReport};
    let f = fixture(true).await;
    f.state
        .db
        .analyses()
        .set_session(f.analysis, "analytic", None)
        .await
        .expect("session");
    let initial_generation = f
        .state
        .db
        .agent_sessions()
        .generation(1)
        .await
        .expect("generation");
    let first = f.asked("f1.5", "PRIVATE_MARKER").await;
    f.queued_job(first).await;
    let claim = f.claim().await.expect("claim");
    let route = claim.spec.working_session.as_ref().expect("private route");
    assert_eq!(route.thread_id, None, "lazy fork");
    assert_eq!(route.analytic_generation, initial_generation);
    f.post_job_result(
        &claim,
        JobResult {
            assessment: None,
            report: None,
            job_id: claim.spec.job_id,
            attempt: claim.spec.attempt,
            outcome: JobOutcome::Succeeded {
                output: good_answer(),
            },
            session: Some(SessionReport {
                last_context: None,
                preflight: None,
                thread_id: "private-a".to_owned(),
                outcome: SessionOutcome::Resumed,
            }),
            usage: None,
            skills_commit: None,
            llm_call: None,
        },
    )
    .await;
    f.wait_for(first, |q| q.state == AskState::Answered).await;
    assert_eq!(
        f.state
            .db
            .analyses()
            .get(f.analysis)
            .await
            .expect("analysis")
            .agent_thread_id
            .as_deref(),
        Some("analytic")
    );
    assert_eq!(
        f.state
            .db
            .agent_sessions()
            .generation(1)
            .await
            .expect("generation"),
        initial_generation
    );
    assert_eq!(
        f.state
            .db
            .agent_sessions()
            .working(1, "u1")
            .await
            .expect("own")
            .as_deref(),
        Some("private-a")
    );
    assert_eq!(
        f.state
            .db
            .agent_sessions()
            .working(1, "u2")
            .await
            .expect("foreign"),
        None
    );
    let cookie_b = crate::test_support::other_user_cookie(&f.state).await;
    let (status, question_b) = f
        .ask_as(f.analysis, "f1.5", "USER_B_MARKER", &cookie_b, Some("csrf"))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let id_b = serde_json::from_value(question_b["id"].clone()).expect("id");
    f.queued_job(id_b).await;
    let claim_b = f.claim().await.expect("B claim");
    assert_eq!(
        claim_b.spec.working_session.as_ref().unwrap().thread_id,
        None
    );
    assert_ne!(
        claim_b.spec.working_session.as_ref().unwrap().user_key,
        route.user_key
    );
    assert!(
        !claim_b
            .spec
            .context_pack
            .as_ref()
            .unwrap()
            .contains("PRIVATE_MARKER")
    );
    f.post_result(
        &claim_b,
        JobOutcome::Succeeded {
            output: good_answer(),
        },
    )
    .await;
    f.wait_for(id_b, |q| q.state == AskState::Answered).await;
    let next = f.asked("f1.5", "Follow up").await;
    f.queued_job(next).await;
    let resumed = f.claim().await.expect("claim");
    assert_eq!(
        resumed
            .spec
            .working_session
            .as_ref()
            .unwrap()
            .thread_id
            .as_deref(),
        Some("private-a")
    );
    f.post_result(
        &resumed,
        JobOutcome::Succeeded {
            output: good_answer(),
        },
    )
    .await;
    f.wait_for(next, |q| q.state == AskState::Answered).await;
    f.state
        .db
        .analyses()
        .set_session(f.analysis, "analytic", None)
        .await
        .expect("same thread, new turn");
    let third = f.asked("f1.5", "After head move").await;
    f.queued_job(third).await;
    let refork = f.claim().await.expect("claim");
    assert_eq!(
        refork.spec.working_session.as_ref().unwrap().thread_id,
        None
    );
    assert!(
        refork
            .spec
            .context_pack
            .as_ref()
            .unwrap()
            .contains("PRIVATE_MARKER")
    );
    let analytic_pack = crate::pipeline::context::StoredPacks {
        db: f.state.db.clone(),
    };
    use crate::jobs::claim::ContextPacks;
    for stage in [
        JobStage::Plan { batch: 1 },
        JobStage::PrContext,
        JobStage::Flow(contracts::ids::FlowId("f1".to_owned())),
    ] {
        let pack = analytic_pack
            .pack(f.analysis, &stage)
            .await
            .expect("pack")
            .unwrap();
        assert!(
            !pack.contains("PRIVATE_MARKER"),
            "analysis and repair packs have no private Q&A"
        );
    }
}

/// A ready answer whose check ends after the analysis was cancelled is not published: the validity is checked
/// again under the lock that publishes.
#[tokio::test]
async fn ready_answer_checked_after_a_cancel_is_not_published() {
    let f = fixture(false).await;
    let id = f.asked("f1.5", QUESTION).await;
    let job = f.scripted_job(id).await.spec.job_id;
    f.scripted.send(job, event(1));
    f.wait_for(id, |q| q.state == AskState::Answering).await;
    let running = AnalysisState::Running {
        done: 5,
        total: 5,
        idle: false,
        stage: None,
    };
    f.state
        .db
        .analyses()
        .set_state(f.analysis, &running, Timestamp::now())
        .await
        .expect("running");
    db::repo::analyses::testing::never_finished(&f.state.db, f.analysis)
        .await
        .expect("live for the first time");
    pipeline::control::cancel(&f.state, f.analysis)
        .await
        .expect("cancel");
    let mut events = f.state.progress.subscribe(f.analysis);
    f.scripted.send(job, JobUpdate::OutputReady(good_answer()));
    f.scripted.send(job, finished(job, JobOutcome::Cancelled));
    let failed = f.wait_for(id, |q| q.state == AskState::Failed).await;
    assert_eq!(failed.answer, None);
    while let Ok(event) = events.try_recv() {
        if let AnalysisEvent::Question { question } = event {
            assert_eq!(
                question.answer, None,
                "an answer was published after the cancel"
            );
        }
    }
}

/// A failed pipeline and a Retry leave the open questions alone: they do not depend on the failed work.
#[tokio::test]
async fn pipeline_failure_and_retry_keep_open_questions() {
    let f = fixture(true).await;
    let id = f.asked("f1.5", QUESTION).await;
    let job = f.queued_job(id).await;
    // What the pipeline does when it fails: the analysis's unfinished jobs are cancelled, then `failed` is stored.
    f.state
        .executor
        .cancel_analysis(f.analysis)
        .await
        .expect("cancel");
    let failed = AnalysisState::Failed {
        reason: None,
        flow: None,
        message: "The analysis stopped because of a server error. Retry the analysis.".to_owned(),
    };
    f.state
        .db
        .analyses()
        .set_state(f.analysis, &failed, Timestamp::now())
        .await
        .expect("failed");
    assert!(
        f.state
            .db
            .analyses()
            .retry(f.analysis, Timestamp::now())
            .await
            .expect("retry")
    );
    tokio::time::sleep(Duration::from_millis(600)).await;
    let stored = f.state.db.jobs().get(job).await.expect("job");
    assert_eq!(stored.state, JobState::Queued);
    assert!(!stored.cancel_requested);
    assert_ne!(f.question(id).await.state, AskState::Failed);
}

/// A ready answer of a job flagged for cancel (its analysis still live, the PR session kept) is not shown.
#[tokio::test]
async fn ready_answer_of_a_job_flagged_for_cancel_is_not_published() {
    let f = fixture(true).await;
    let (id, claim) = f.stopped_on_a_claimed_job().await;
    let job = claim.spec.job_id;
    let answer = || serde_json::from_value(good_answer()).expect("answer");
    let shown = super::publish_provisional(&f.state, Some(f.analysis), id, job, answer())
        .await
        .expect("publish");
    assert!(shown.is_some_and(|question| question.answer.is_some()));
    f.state
        .db
        .questions()
        .update(id, &QuestionUpdate::Answering, Timestamp::now())
        .await
        .expect("withdrawn");
    assert_eq!(
        f.state
            .db
            .jobs()
            .request_cancel(job, Timestamp::now())
            .await
            .expect("cancel"),
        JobState::Claimed,
        "a claimed job is only flagged"
    );
    let shown = super::publish_provisional(&f.state, Some(f.analysis), id, job, answer())
        .await
        .expect("publish");
    assert_eq!(shown, None);
    assert_eq!(f.question(id).await.answer, None);
}

/// A question cancelled together with its analysis says so, not that the pull request was analysed again.
#[tokio::test]
async fn question_cancelled_with_its_analysis_says_what_happened() {
    let f = fixture(true).await;
    let id = f.asked("f1.5", QUESTION).await;
    f.queued_job(id).await;
    let running = AnalysisState::Running {
        done: 5,
        total: 5,
        idle: false,
        stage: None,
    };
    f.state
        .db
        .analyses()
        .set_state(f.analysis, &running, Timestamp::now())
        .await
        .expect("running");
    db::repo::analyses::testing::never_finished(&f.state.db, f.analysis)
        .await
        .expect("live for the first time");
    pipeline::control::cancel(&f.state, f.analysis)
        .await
        .expect("cancel");
    let failed = f.wait_for(id, |q| q.state == AskState::Failed).await;
    assert_eq!(failed.failure.as_deref(), Some(job::ANALYSIS_CANCELLED));
    assert_eq!(
        job::ANALYSIS_CANCELLED,
        "The question was cancelled because its analysis was cancelled."
    );
}

/// C3/C4: a question about lines of a file (not one step) is stored with its anchor; its prompt carries the lines,
/// the server's owners of their changed lines and the steps overlapping them; its context pack the overlapping steps
/// in full.
#[tokio::test]
async fn a_question_about_lines_carries_their_owners_and_steps() {
    let f = fixture(false).await;
    // The GitHub snapshot the pipeline stores: flow 1 rates threads, which verification accepts only when listed.
    let golden = fixture_json("api/default/tour.json");
    let mut threads = golden["threads"].clone();
    for thread in threads.as_array_mut().expect("threads") {
        for key in ["step_id", "llm_status", "llm_reason"] {
            thread[key] = Value::Null;
        }
    }
    let snapshot = json!({ "ci": golden["pr_context"]["facts"]["ci"], "threads": threads, "threads_status": "checked" });
    f.state
        .db
        .documents()
        .put(
            f.analysis,
            DocumentKind::GithubSnapshot,
            "",
            &snapshot,
            Timestamp::now(),
        )
        .await
        .expect("snapshot");
    let anchor = json!({ "kind": "lines", "path": "src/rpc/client.rs", "side": "head", "range": { "start_line": 100, "end_line": 102 } });
    let (status, body) = f.ask_anchored(anchor.clone(), QUESTION).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["anchor"], anchor);
    assert_eq!(body.get("step_id"), None, "no step");
    let id: QuestionId = serde_json::from_value(body["id"].clone()).expect("id");
    assert_eq!(
        f.question(id).await.anchor,
        serde_json::from_value(anchor).expect("anchor")
    );
    let prompt = f.scripted_job(id).await.spec.prompt;
    assert!(prompt.starts_with("Job: ask.\n"), "{prompt}");
    for text in [
        "lines 100-102 of the file named in the lines block, on the head commit",
        r#"{"path":"src/rpc/client.rs","side":"head","start_line":100,"end_line":102}"#,
        r#""owner":{"kind":"step","flow_id":"f1","step_id":"f1.6"}"#,
        r#""step_id":"f1.6","flow_id":"f1""#,
        QUESTION,
    ] {
        assert!(prompt.contains(text), "{text} not in {prompt}");
    }
    assert!(prompt.contains("+"), "the classic diff is quoted");
    let pack = job::context_pack(&f.state.db, f.analysis, id)
        .await
        .expect("pack")
        .expect("some pack");
    assert!(pack.contains("steps overlapping the asked lines (full analysis)"));
    assert!(pack.contains(r#"{"step_id":"f1.6""#), "{pack}");
}

#[tokio::test]
async fn anchors_outside_the_pull_request_or_the_step_are_refused() {
    let f = fixture(false).await;
    let (_, step) = job::stored_step(&f.state.db, f.analysis, &StepId("f1.5".to_owned()))
        .await
        .expect("db")
        .expect("step");
    let lines = |start: u32, end: u32| json!({ "start_line": start, "end_line": end });
    let file = |path: &str, side: &str, range: Value| json!({ "kind": "lines", "path": path, "side": side, "range": range });
    for anchor in [
        file("src/not-in-the-pr.rs", "head", lines(1, 2)),
        file("../etc/passwd", "head", lines(1, 2)),
        file("tests/rpc_retry.rs", "base", Value::Null),
        file("src/rpc/client.rs", "head", lines(5, 4)),
        file("src/rpc/client.rs", "head", lines(1, 2001)),
        file("src/rpc/client.rs", "head", lines(100, 100_000)),
        json!({ "kind": "step", "step_id": "f1.5", "lines": lines(step.end_line + 1, step.end_line + 1) }),
        json!({ "kind": "step", "step_id": "f1.5", "lines": lines(step.start_line, step.start_line + 2000) }),
    ] {
        let (status, body) = f.ask_anchored(anchor.clone(), QUESTION).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{anchor}: {body}");
        assert_eq!(body["code"], "invalid_request", "{anchor}");
    }
    let (status, body) = f
        .ask_anchored(
            json!({ "kind": "step", "step_id": "f9.1", "lines": null }),
            QUESTION,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // Lines inside the step, the whole file, and the base side of a deleted file are accepted.
    let within = json!({ "kind": "step", "step_id": "f1.5", "lines": lines(step.start_line, step.start_line) });
    for anchor in [
        within.clone(),
        file("src/rpc/client.rs", "head", Value::Null),
        file("tests/send_once.rs", "base", lines(1, 1)),
    ] {
        let (status, body) = f.ask_anchored(anchor.clone(), QUESTION).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{anchor}: {body}");
    }
    let (_, body) = f.ask_anchored(within, QUESTION).await;
    let id: QuestionId = serde_json::from_value(body["id"].clone()).expect("id");
    let prompt = f.scripted_job(id).await.spec.prompt;
    let about = format!("f1.5 (its lines {0}-{0})", step.start_line);
    assert!(prompt.contains(&about), "{about} not in the prompt");
}

/// C4 contract: the steps that own asked lines are given to the job. Removed lines of a moved block are owned by
/// the moved step (its `moved.from`), which sits on another file and side; the prompt quotes that owner in the
/// facts, so its summary must be among the steps, and the context pack must hold it in full.
#[tokio::test]
async fn a_question_about_moved_away_lines_gets_their_owning_step() {
    let f = fixture(false).await;
    let golden = fixture_json("api/default/tour.json");
    let mut threads = golden["threads"].clone();
    for thread in threads.as_array_mut().expect("threads") {
        for key in ["step_id", "llm_status", "llm_reason"] {
            thread[key] = Value::Null;
        }
    }
    let snapshot = json!({ "ci": golden["pr_context"]["facts"]["ci"], "threads": threads, "threads_status": "checked" });
    f.state
        .db
        .documents()
        .put(
            f.analysis,
            DocumentKind::GithubSnapshot,
            "",
            &snapshot,
            Timestamp::now(),
        )
        .await
        .expect("snapshot");
    // src/util/backoff.rs is renamed to src/rpc/retry.rs; its removed base lines 5-6 and 23 are owned by steps on
    // the head side (the head step at the deletion marker, the moved step whose original holds the line).
    let anchor = json!({ "kind": "lines", "path": "src/util/backoff.rs", "side": "base", "range": { "start_line": 5, "end_line": 23 } });
    let (status, body) = f.ask_anchored(anchor, QUESTION).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let id: QuestionId = serde_json::from_value(body["id"].clone()).expect("id");
    let prompt = f.scripted_job(id).await.spec.prompt;
    let marker = r#""owner":{"kind":"step","flow_id":""#;
    let owners: Vec<String> = prompt
        .match_indices(marker)
        .filter_map(|(at, _)| {
            let rest = &prompt[at + marker.len()..];
            let rest = &rest[rest.find(r#""step_id":""#)? + 11..];
            Some(rest[..rest.find('"')?].to_owned())
        })
        .collect();
    assert!(!owners.is_empty(), "the facts name owning steps: {prompt}");
    for owner in &owners {
        assert!(
            prompt.contains(&format!(r#"{{"step_id":"{owner}","flow_id""#)),
            "owner {owner} of asked lines is not among the steps given to the job: {prompt}"
        );
    }
    let pack = job::context_pack(&f.state.db, f.analysis, id)
        .await
        .expect("pack")
        .expect("some pack");
    for owner in &owners {
        assert!(
            pack.contains(&format!(r#"{{"step_id":"{owner}""#)),
            "the context pack holds owner {owner}: {pack}"
        );
    }
}

/// A user at the hourly limit gets the limit before any anchor check reads the diff or a file.
#[tokio::test]
async fn the_question_limit_is_checked_before_the_anchor() {
    let f = fixture(false).await;
    let limits = db::repo::questions::QuestionLimits {
        per_analysis: 1000,
        per_user: 1000,
        user_window_start: Timestamp::now() - SignedDuration::from_hours(1),
    };
    for n in 0..MAX_QUESTIONS_PER_USER_PER_HOUR {
        let question = NewQuestion {
            id: QuestionId::new_random(),
            analysis_id: f.analysis,
            anchor: AskAnchor::Step {
                step_id: StepId("f1.1".to_owned()),
                lines: None,
            },
            parent_id: None,
            user_id: "u1".to_owned(),
            text: format!("q{n}"),
            context: None,
            options: None,
        };
        f.state
            .db
            .questions()
            .create(question, limits, Timestamp::now())
            .await
            .expect("create");
    }
    let anchor =
        json!({ "kind": "lines", "path": "src/not-in-the-pr.rs", "side": "head", "range": null });
    let (status, body) = f.ask_anchored(anchor, QUESTION).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
}

/// A whole-file question says when its diff stops before the file's last changed line.
#[test]
fn a_whole_file_diff_says_where_it_stops() {
    use contracts::api::files::{HunkPart, PartOwner};
    use contracts::common::{LineRange, LineSide};
    let part = |end_line| HunkPart {
        side: LineSide::Head,
        range: LineRange {
            start_line: 10,
            end_line,
        },
        owner: PartOwner::Unexplained { reason: None },
        also_in: Vec::new(),
    };
    assert_eq!(job::clipped_diff_note(&[part(2000)], None), None);
    let note = job::clipped_diff_note(&[part(10), part(2500)], None).expect("note");
    assert!(
        note.contains("lines 1-2000 only") && note.contains("up to line 2500"),
        "{note}"
    );
    let range = Some(LineRange {
        start_line: 2400,
        end_line: 2600,
    });
    assert_eq!(
        job::clipped_diff_note(&[part(2500)], range),
        None,
        "a range is quoted as asked"
    );
}

/// The claim reads the steps chosen at submit and does not rebuild the Tour: here the Tour cannot be built (no GitHub
/// snapshot), yet the pack holds the stored step; a question without chosen steps gets none.
#[tokio::test]
async fn the_pack_of_a_lines_question_takes_the_steps_chosen_at_submit() {
    let f = fixture(false).await;
    let limits = db::repo::questions::QuestionLimits {
        per_analysis: 1000,
        per_user: 1000,
        user_window_start: Timestamp::now() - SignedDuration::from_hours(1),
    };
    let questions = f.state.db.questions();
    let mut asked = Vec::new();
    for text in ["chosen", "not chosen"] {
        let question = NewQuestion {
            id: QuestionId::new_random(),
            analysis_id: f.analysis,
            anchor: AskAnchor::Lines {
                path: "src/rpc/retry.rs".to_owned(),
                side: contracts::common::LineSide::Head,
                range: None,
            },
            parent_id: None,
            user_id: "u1".to_owned(),
            text: text.to_owned(),
            context: None,
            options: None,
        };
        asked.push(question.id);
        questions
            .create(question, limits, Timestamp::now())
            .await
            .expect("create");
    }
    questions
        .set_touched_steps(asked[0], &[StepId("f1.1".to_owned())])
        .await
        .expect("steps");
    let pack = |id| job::context_pack(&f.state.db, f.analysis, id);
    let chosen = pack(asked[0]).await.expect("pack").expect("some pack");
    assert!(chosen.contains(r#"{"step_id":"f1.1""#), "{chosen}");
    let none = pack(asked[1]).await.expect("pack").expect("some pack");
    assert!(!none.contains(r#"{"step_id":"#), "{none}");
}

/// Stores the fixture's GitHub snapshot, so the Tour can be built (flow anchors are checked against it).
async fn store_snapshot(f: &Fixture) {
    let golden = fixture_json("api/default/tour.json");
    let mut threads = golden["threads"].clone();
    for thread in threads.as_array_mut().expect("threads") {
        for key in ["step_id", "llm_status", "llm_reason"] {
            thread[key] = Value::Null;
        }
    }
    let snapshot = json!({ "ci": golden["pr_context"]["facts"]["ci"], "threads": threads, "threads_status": "checked" });
    f.state
        .db
        .documents()
        .put(
            f.analysis,
            DocumentKind::GithubSnapshot,
            "",
            &snapshot,
            Timestamp::now(),
        )
        .await
        .expect("snapshot");
}

fn id_of(body: &Value) -> QuestionId {
    serde_json::from_value(body["id"].clone()).expect("id")
}

/// A follow-up's job carries its thread (the first question with its answer, then earlier follow-ups), so the
/// context survives a lost or re-forked session; a follow-up to a follow-up joins the first question's thread.
#[tokio::test]
async fn a_follow_up_carries_its_thread_in_the_prompt() {
    let f = fixture(false).await;
    store_snapshot(&f).await;
    let flow = json!({ "kind": "flow", "flow_id": "f1" });
    let (status, body) = f
        .ask_body(json!({ "text": "Why retry here at all?", "anchor": flow }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let root = id_of(&body);
    let first_prompt = f.scripted_job(root).await.spec.prompt;
    f.answer_with_good_answer(root).await;
    let (status, body) = f
        .ask_body(
            json!({ "text": "And with a repeated submit?", "anchor": flow, "parent_id": root }),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["parent_id"], json!(root));
    let follow_up = id_of(&body);
    let prompt = f.scripted_job(follow_up).await.spec.prompt;
    for part in [
        "Why retry here at all?",
        "mempool::broadcast_tx accepts each transaction once",
    ] {
        assert!(prompt.contains(part), "the thread holds {part:?}: {prompt}");
        assert!(
            !first_prompt.contains(part) || part.starts_with("Why"),
            "{first_prompt}"
        );
    }
    // A reply to the follow-up joins the first question's thread and sees both earlier questions.
    let (status, body) = f
        .ask_body(json!({ "text": "Third?", "anchor": flow, "parent_id": follow_up }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        body["parent_id"],
        json!(root),
        "one level: the thread's first question"
    );
    let prompt = f.scripted_job(id_of(&body)).await.spec.prompt;
    let (asked, replied) = (
        prompt
            .find("Why retry here at all?")
            .expect("first question"),
        prompt
            .find("And with a repeated submit?")
            .expect("follow-up"),
    );
    assert!(asked < replied, "oldest first: {prompt}");
}

/// A parent must be a question of this user on this analysis (else not found, as for a foreign question), and a
/// follow-up keeps its thread's anchor; nothing is stored or submitted when refused.
#[tokio::test]
async fn a_follow_up_needs_the_users_own_parent_and_its_anchor() {
    let f = fixture(false).await;
    store_snapshot(&f).await;
    let flow = json!({ "kind": "flow", "flow_id": "f1" });
    let (_, body) = f.ask_body(json!({ "text": "Root?", "anchor": flow })).await;
    let root = id_of(&body);
    f.scripted_job(root).await;
    let foreign = QuestionId::new_random();
    let limits = db::repo::questions::QuestionLimits {
        per_analysis: 1000,
        per_user: 1000,
        user_window_start: Timestamp::now() - SignedDuration::from_hours(1),
    };
    f.state
        .db
        .users()
        .upsert_member(
            DEFAULT_TENANT,
            "u2",
            &db::repo::users::GithubProfile {
                github_id: 2,
                login: "colleague".to_owned(),
                name: None,
                avatar_url: None,
            },
            Timestamp::now(),
        )
        .await
        .expect("second user");
    f.state
        .db
        .questions()
        .create(
            NewQuestion {
                id: foreign,
                analysis_id: f.analysis,
                anchor: AskAnchor::Pr,
                parent_id: None,
                user_id: "u2".to_owned(),
                text: "theirs".to_owned(),
                context: None,
                options: None,
            },
            limits,
            Timestamp::now(),
        )
        .await
        .expect("foreign question");
    let before = f.scripted.requests().len();
    for (parent, anchor, status) in [
        (
            QuestionId::new_random(),
            flow.clone(),
            StatusCode::NOT_FOUND,
        ),
        (foreign, json!({ "kind": "pr" }), StatusCode::NOT_FOUND),
        (root, json!({ "kind": "pr" }), StatusCode::BAD_REQUEST),
    ] {
        let (got, body) = f
            .ask_body(json!({ "text": "Follow?", "anchor": anchor, "parent_id": parent }))
            .await;
        assert_eq!(got, status, "{body}");
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(f.scripted.requests().len(), before, "no job submitted");
    let (_, listed) = f.list().await;
    assert_eq!(listed.as_array().map(Vec::len), Some(1), "{listed}");
}

/// A question about a flow gets that flow's analysis; one about the whole PR gets the plan's flows; an unknown flow
/// is not found.
#[tokio::test]
async fn flow_and_pr_questions_get_their_context() {
    let f = fixture(false).await;
    store_snapshot(&f).await;
    let (status, body) = f
        .ask_body(json!({ "text": "Why 5 s?", "anchor": { "kind": "flow", "flow_id": "f2" } }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["anchor"], json!({ "kind": "flow", "flow_id": "f2" }));
    let prompt = f.scripted_job(id_of(&body)).await.spec.prompt;
    assert!(
        prompt.contains("Every RPC call built from RpcConfig::default()"),
        "{prompt}"
    );
    let (status, body) = f
        .ask_body(json!({
            "text": "What is risky here?", "anchor": { "kind": "pr" },
            "context": "Fit question: do retries belong in the client or transport?"
        }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let id = id_of(&body);
    let prompt = f.scripted_job(id).await.spec.prompt;
    assert!(
        prompt.contains("Move of backoff helpers util/backoff.rs"),
        "{prompt}"
    );
    assert!(prompt.contains("Fit question: do retries belong in the client or transport?"));
    assert!(
        prompt.contains(
            fixture_json("agent/pr_context.json")["problem"]
                .as_str()
                .expect("problem")
        )
    );
    let (status, body) = f
        .ask_body(json!({ "text": "?", "anchor": { "kind": "flow", "flow_id": "f99" } }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // The packs come from stored documents only.
    let pack = job::context_pack(&f.state.db, f.analysis, id)
        .await
        .expect("pack")
        .expect("some pack");
    assert!(pack.contains("Move of backoff helpers"), "{pack}");
}

/// The context pack of a flow question holds that flow's analysis in full, marked as asked.
#[tokio::test]
async fn the_pack_of_a_flow_question_holds_the_flow() {
    let f = fixture(false).await;
    store_snapshot(&f).await;
    let (_, body) = f
        .ask_body(json!({ "text": "Why 5 s?", "anchor": { "kind": "flow", "flow_id": "f2" } }))
        .await;
    let pack = job::context_pack(&f.state.db, f.analysis, id_of(&body))
        .await
        .expect("pack")
        .expect("some pack");
    assert!(pack.contains("asked flow f2"), "{pack}");
    assert!(
        pack.contains("Every RPC call built from RpcConfig::default()"),
        "{pack}"
    );
}

/// A flow whose stored analysis fails today's checks is shown failed in the Tour: it cannot be asked about.
#[tokio::test]
async fn a_flow_the_tour_shows_failed_cannot_be_asked_about() {
    let f = fixture(false).await;
    store_snapshot(&f).await;
    let mut rejected = fixture_json("agent/flow-2.json");
    for key in [
        "steps",
        "edges",
        "impact_refs",
        "pattern_repetitions",
        "thread_statuses",
    ] {
        rejected[key] = json!([]);
    }
    f.state
        .db
        .documents()
        .put(
            f.analysis,
            DocumentKind::Flow,
            "f2",
            &rejected,
            Timestamp::now(),
        )
        .await
        .expect("rejected flow");
    let (status, body) = f
        .ask_body(json!({ "text": "Why 5 s?", "anchor": { "kind": "flow", "flow_id": "f2" } }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = f
        .ask_body(json!({ "text": "And f1?", "anchor": { "kind": "flow", "flow_id": "f1" } }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

/// The asker's own question on another analysis is no parent here: not found, nothing stored or submitted.
#[tokio::test]
async fn a_follow_up_of_the_users_question_on_another_analysis_is_not_found() {
    let f = fixture(false).await;
    let limits = db::repo::questions::QuestionLimits {
        per_analysis: 1000,
        per_user: 1000,
        user_window_start: Timestamp::now() - SignedDuration::from_hours(1),
    };
    let elsewhere = QuestionId::new_random();
    f.state
        .db
        .questions()
        .create(
            NewQuestion {
                id: elsewhere,
                analysis_id: f.other,
                anchor: AskAnchor::Pr,
                parent_id: None,
                user_id: "u1".to_owned(),
                text: "on the other analysis".to_owned(),
                context: None,
                options: None,
            },
            limits,
            Timestamp::now(),
        )
        .await
        .expect("question on the other analysis");
    let (status, body) = f
        .ask_body(json!({ "text": "Follow?", "anchor": { "kind": "pr" }, "parent_id": elsewhere }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(f.scripted.requests().is_empty(), "no job submitted");
    let (_, listed) = f.list().await;
    assert_eq!(listed, json!([]), "nothing stored on this analysis");
}

/// A Tour that cannot be built for a flow question answers as the Tour route does: a missing stored document is
/// not found, not a server error.
#[tokio::test]
async fn a_flow_question_without_a_buildable_tour_answers_like_the_tour_route() {
    let f = fixture(false).await;
    store_snapshot(&f).await;
    // The PR context is gone: the Tour lacks a stored document.
    f.state
        .db
        .documents()
        .delete(f.analysis, DocumentKind::PrContext, "")
        .await
        .expect("delete");
    let (status, body) = f
        .ask_body(json!({ "text": "Why?", "anchor": { "kind": "flow", "flow_id": "f1" } }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "not_found");
}

/// A review-comment item of the fixture pull request (T-L4).
async fn comment_item(state: &AppState, key: &str) -> db::repo::review_loop::ItemRecord {
    use contracts::api::review_loop::{
        AuthorKind, CommentItemKind, ItemGithubFacts, ItemLocation, ItemState,
    };
    let now = Timestamp::now();
    state
        .db
        .review_loop()
        .ensure_pr(DEFAULT_TENANT, 1, now)
        .await
        .expect("review-loop row");
    let observed = db::repo::review_loop::ObservedItem {
        kind: CommentItemKind::Thread,
        stable_key: key.to_owned(),
        author: "thepastaclaw".to_owned(),
        author_kind: AuthorKind::Bot,
        status_comment: false,
        url: None,
        location: Some(ItemLocation {
            path: "src/rpc/client.rs".to_owned(),
            lines: Some(contracts::common::LineRange {
                start_line: 40,
                end_line: 43,
            }),
        }),
        title: "Unbounded retry".to_owned(),
        body: "The retry loop has no upper bound.".to_owned(),
        body_hash: format!("hash:{key}"),
        head: contracts::ids::CommitSha("h".to_owned()),
        round: Some(1),
        bot_severity: None,
        github: ItemGithubFacts {
            resolved: Some(false),
            resolved_by: None,
            outdated: Some(false),
            bot_status: None,
            edited_after_decision: false,
            replies: 0,
            marker: None,
        },
        outside: None,
    };
    match state
        .db
        .review_loop()
        .upsert_item(DEFAULT_TENANT, 1, &observed, ItemState::Undecided, now)
        .await
        .expect("upsert")
    {
        db::repo::review_loop::UpsertOutcome::New(item) => item,
        other => panic!("expected a new item: {other:?}"),
    }
}

/// Posts a question about `item` to the pull request's question route as the fixture user.
async fn ask_on_pr(f: &Fixture, item: &str, text: &str) -> (StatusCode, Value) {
    ask_on_pr_body(
        f,
        json!({ "text": text, "anchor": { "kind": "comment_item", "item": item } }),
    )
    .await
}

async fn ask_on_pr_body(f: &Fixture, body: Value) -> (StatusCode, Value) {
    let path = ASK_PR_QUESTION
        .path
        .replace("{owner}", "acme")
        .replace("{name}", "node-client")
        .replace("{number}", "482");
    let request = Request::post(path)
        .header(header::COOKIE, &f.cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-csrf-token", "csrf")
        .body(Body::from(body.to_string()))
        .expect("request");
    json_of(
        router(f.state.clone())
            .oneshot(request)
            .await
            .expect("response"),
    )
    .await
}

async fn list_questions_at(f: &Fixture, path: String, cookie: &str) -> (StatusCode, Value) {
    let request = Request::get(path)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .expect("request");
    json_of(
        router(f.state.clone())
            .oneshot(request)
            .await
            .expect("response"),
    )
    .await
}

fn pr_questions_path() -> String {
    LIST_PR_QUESTIONS
        .path
        .replace("{owner}", "acme")
        .replace("{name}", "node-client")
        .replace("{number}", "482")
}

/// With a finished analysis of the head, a question about a review comment goes to the Ask session with the
/// comment as its subject (inside a data block), and is listed on the pull request's route.
#[tokio::test]
async fn comment_item_question_with_an_analysis_uses_the_ask_session() {
    let f = fixture(false).await;
    let pr: PrSummary =
        serde_json::from_value(fixture_json("api-seed/default/pr-resolve.json")["pr"].clone())
            .expect("pr");
    f.state
        .db
        .pull_requests()
        .upsert(DEFAULT_TENANT, 1, &pr, Timestamp::now())
        .await
        .expect("head");
    let item = comment_item(&f.state, "k1").await;
    let first = f.asked("f1.5", "Why retry here?").await;
    f.answer_with_good_answer(first).await;
    let second = f.asked("f1.5", "Which errors are permanent?").await;
    f.answer_with_good_answer(second).await;
    let (status, body) = ask_on_pr(&f, &item.id.to_string(), "Is the retry bounded?").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["anchor"]["kind"], "comment_item");
    assert_eq!(body["mine"], true);
    let id: QuestionId = serde_json::from_value(body["id"].clone()).expect("id");
    let record = f
        .state
        .db
        .questions()
        .get(id, Timestamp::now())
        .await
        .expect("question");
    assert_eq!(record.analysis_id, Some(f.analysis));
    assert_eq!(record.pull_request_id, Some(1));
    let job = f.scripted_job(id).await;
    let prompt = &job.spec.prompt;
    assert!(
        prompt.contains("The question is about this review comment"),
        "{prompt}"
    );
    let (before, after) = prompt
        .split_once("The retry loop has no upper bound.")
        .expect("the comment is in the prompt");
    assert!(
        before.contains("<<<DATA") && after.contains("<<<END"),
        "fenced as data"
    );
    assert!(
        f.state
            .db
            .review_loop()
            .live_passes()
            .await
            .expect("passes")
            .is_empty()
    );

    let (status, list) = list_questions_at(&f, pr_questions_path(), &f.cookie).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(
        list.as_array()
            .unwrap()
            .iter()
            .map(id_of)
            .collect::<Vec<_>>(),
        vec![first, second, id],
    );
    assert!(list[0]["answered_at"].is_string(), "{list}");
    assert_eq!(f.list().await, (StatusCode::OK, list));

    let (status, body) = ask_on_pr_body(
        &f,
        json!({
            "text": "And on timeout?",
            "anchor": { "kind": "comment_item", "item": item.id },
            "parent_id": id,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["parent_id"], json!(id));
}

#[tokio::test]
async fn shared_history_keeps_standalone_threads_and_isolates_archives_and_readers() {
    use db::repo::questions::{NewPrQuestion, PrQuestionLimits};

    let f = fixture(false).await;
    let other_cookie = crate::test_support::other_user_cookie(&f.state).await;
    let item = comment_item(&f.state, "history").await;
    let pr: PrSummary =
        serde_json::from_value(fixture_json("api-seed/default/pr-resolve.json")["pr"].clone())
            .expect("pr");
    let now = Timestamp::now();
    f.state
        .db
        .pull_requests()
        .upsert(DEFAULT_TENANT, 1, &pr, now)
        .await
        .unwrap();
    let questions = f.state.db.questions();
    let standalone = QuestionId::new_random();
    let limits = QuestionLimits {
        per_analysis: 100,
        per_user: 30,
        user_window_start: now - SignedDuration::from_hours(1),
    };
    let active = QuestionId::new_random();
    let archived = QuestionId::new_random();
    let other = QuestionId::new_random();
    for (id, analysis_id, user_id) in [
        (active, f.analysis, "u1"),
        (archived, f.other, "u1"),
        (other, f.analysis, "u2"),
    ] {
        let question = NewQuestion {
            id,
            analysis_id,
            anchor: AskAnchor::Pr,
            parent_id: None,
            user_id: user_id.into(),
            text: format!("Question {id}?"),
            context: None,
            options: None,
        };
        assert!(matches!(
            questions.create(question, limits, now).await.unwrap(),
            Asked::Stored(_)
        ));
    }
    let question = NewPrQuestion {
        id: standalone,
        pull_request_id: 1,
        item: item.id,
        parent_id: None,
        user_id: "u1".into(),
        text: "What did the comment mean?".into(),
        context: None,
        options: None,
    };
    let standalone_limits = PrQuestionLimits {
        per_pull_request: 100,
        per_user: 30,
        user_window_start: now - SignedDuration::from_hours(1),
    };
    assert!(matches!(
        questions
            .create_private_for_pr(
                question,
                standalone_limits,
                now - SignedDuration::from_secs(30)
            )
            .await
            .unwrap(),
        Asked::Stored(_)
    ));

    let listed_ids = |(status, body): (StatusCode, Value)| {
        assert_eq!(status, StatusCode::OK, "{body}");
        body.as_array()
            .unwrap()
            .iter()
            .map(id_of)
            .collect::<Vec<_>>()
    };
    assert_eq!(listed_ids(f.list().await), vec![standalone, active]);
    assert_eq!(
        listed_ids(list_questions_at(&f, pr_questions_path(), &f.cookie).await),
        vec![standalone, active]
    );
    assert_eq!(
        listed_ids(list_questions_at(&f, pr_questions_path(), &other_cookie).await),
        vec![other]
    );
    let archived_path = LIST_QUESTIONS.path.replace("{id}", &f.other.to_string());
    assert_eq!(
        listed_ids(list_questions_at(&f, archived_path, &f.cookie).await),
        vec![archived]
    );
}

/// Without an analysis of the head (the PR moved on), the question is stored for the pull request and a
/// private Ask job takes it; an item of another pull request is not found.
#[tokio::test]
async fn comment_item_question_without_an_analysis_starts_a_private_ask() {
    let f = private_fixture(false).await;
    let item = comment_item(&f.state, "k1").await;
    let anchor = json!({"kind": "comment_item", "item": item.id});
    let options = json!({"language": "pl", "effort": "high"});
    let (status, body) = ask_on_pr_body(
        &f,
        json!({
            "anchor": anchor, "text": "Is the retry bounded? Answer in English.", "options": options
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let id: QuestionId = serde_json::from_value(body["id"].clone()).expect("id");
    let record = f
        .state
        .db
        .questions()
        .get(id, Timestamp::now())
        .await
        .expect("question");
    assert_eq!(record.analysis_id, None);
    let passes = f
        .state
        .db
        .review_loop()
        .live_passes()
        .await
        .expect("passes");
    assert!(
        passes.is_empty(),
        "private Ask must not create an assessment pass"
    );
    let job = f.scripted_job(id).await;
    assert_eq!(body["options"], options);
    assert_eq!(
        job.spec.model.reasoning_effort,
        contracts::job::spec::ReasoningEffort::High
    );
    assert!(job.spec.prompt.contains("default is Polish"));
    assert!(
        job.spec
            .prompt
            .contains("Is the retry bounded? Answer in English.")
    );
    let (status, next) = ask_on_pr_body(
        &f,
        json!({
            "anchor": anchor, "text": "What about teardown?", "parent_id": id
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{next}");
    assert_eq!(next["options"], options);
    let (_, listed) = list_questions_at(&f, pr_questions_path(), &f.cookie).await;
    assert_eq!(listed[1]["options"], options);

    assert_eq!(job.spec.kind, contracts::agent::JobKind::Ask);
    assert_eq!(
        serde_json::to_value(&job.spec.target).unwrap()["type"],
        "pull_request_ask"
    );
    assert_eq!(job.spec.target.analysis_id(), None);
    assert_eq!(job.spec.payer.0, "u1");
    assert!(job.spec.assessment.is_none());
    f.answer_with_good_answer(id).await;
    let (status, list) = list_questions_at(&f, pr_questions_path(), &f.cookie).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(
        list.as_array()
            .unwrap()
            .iter()
            .map(id_of)
            .collect::<Vec<_>>(),
        vec![id, id_of(&next)]
    );
    assert!(list[0]["answered_at"].is_string(), "{list}");

    let (status, body) = ask_on_pr(
        &f,
        &contracts::ids::CommentItemId::new_random().to_string(),
        "Why?",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = ask_on_pr(&f, &item.id.to_string(), "   ").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn private_comment_ask_claim_has_verify_policy_and_reuses_its_private_thread() {
    use contracts::job::result::{SessionOutcome, SessionReport};
    use contracts::runtime::{SessionSeed, ThreadKind};
    let f = private_fixture(true).await;
    let item = comment_item(&f.state, "private-claim").await;
    let quota = f
        .state
        .db
        .assessments()
        .quota(&contracts::ids::UserId("u1".into()), Timestamp::now())
        .await
        .unwrap();
    let mut root = None;
    for turn in 0..2 {
        let (status, body) = ask_on_pr_body(
            &f,
            json!({
                "text": "Is this retry bounded?",
                "anchor": {"kind": "comment_item", "item": item.id},
                "parent_id": root
            }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id: QuestionId = serde_json::from_value(body["id"].clone()).unwrap();
        if let Some(root) = root {
            assert_eq!(body["parent_id"], json!(root));
        } else {
            root = Some(id);
        }
        f.queued_job(id).await;
        let claim = f.claim().await.expect("private Ask claim");
        assert_eq!(
            serde_json::to_value(&claim.spec.target).unwrap()["type"],
            "pull_request_ask"
        );
        assert!(claim.spec.session.is_none());
        assert!(claim.spec.access.memcan.is_none());
        assert!(claim.spec.assessment.is_none());
        let route = claim.spec.working_session.as_ref().unwrap();
        assert_eq!(route.kind, Some(ThreadKind::Verify));
        assert_eq!(
            route.preflight.as_ref().unwrap().seed,
            SessionSeed::ContextPack
        );
        assert_eq!(
            route.thread_id.as_deref(),
            (turn == 1).then_some("private-verify")
        );
        assert!(
            claim
                .spec
                .context_pack
                .as_ref()
                .unwrap()
                .contains("The retry loop has no upper bound.")
        );
        f.post_job_result(
            &claim,
            JobResult {
                job_id: claim.spec.job_id,
                attempt: claim.spec.attempt,
                outcome: JobOutcome::Succeeded {
                    output: good_answer(),
                },
                session: Some(SessionReport {
                    thread_id: "private-verify".into(),
                    outcome: SessionOutcome::Resumed,
                    last_context: None,
                    preflight: None,
                }),
                assessment: None,
                report: None,
                usage: None,
                skills_commit: None,
                llm_call: None,
            },
        )
        .await;
        f.wait_for(id, |q| q.state == AskState::Answered).await;
    }
    assert_eq!(
        f.state
            .db
            .assessments()
            .quota(&contracts::ids::UserId("u1".into()), Timestamp::now())
            .await
            .unwrap(),
        quota
    );
    assert!(
        f.state
            .db
            .review_loop()
            .live_passes()
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn private_comment_ask_without_analysis_recovers_after_server_restart() {
    use contracts::job::spec::ReasoningEffort;
    use db::repo::settings::LlmSelectionUpdate;

    let mut f = private_fixture(true).await;
    let item = comment_item(&f.state, "restart-private").await;
    let id = QuestionId::new_random();
    f.state
        .db
        .settings()
        .set_language("u1", contracts::common::LlmLanguage::Pl, Timestamp::now())
        .await
        .expect("initial language");
    f.state
        .db
        .settings()
        .set_llm_selection(
            "u1",
            LlmSelectionUpdate::AskEffort(ReasoningEffort::Low),
            Timestamp::now(),
        )
        .await
        .expect("initial effort");
    f.state
        .db
        .questions()
        .create_private_for_pr(
            db::repo::questions::NewPrQuestion {
                id,
                pull_request_id: 1,
                item: item.id,
                parent_id: None,
                user_id: "u1".into(),
                text: "Does this retry end?".into(),
                context: None,
                options: None,
            },
            db::repo::questions::PrQuestionLimits {
                per_pull_request: 100,
                per_user: 30,
                user_window_start: Timestamp::now() - SignedDuration::from_hours(1),
            },
            Timestamp::now(),
        )
        .await
        .unwrap();
    f.state
        .db
        .settings()
        .set_language("u1", contracts::common::LlmLanguage::Ru, Timestamp::now())
        .await
        .expect("changed language");
    f.state
        .db
        .settings()
        .set_llm_selection(
            "u1",
            LlmSelectionUpdate::AskEffort(ReasoningEffort::High),
            Timestamp::now(),
        )
        .await
        .expect("changed effort");
    // Stop after durable submission/claim, before storing an answer.
    let state = f.state.clone();
    let follower = tokio::spawn(async move { super::job::run(&state, id).await });
    let job = f.queued_job(id).await;
    let claim = f.claim().await.unwrap();
    assert_eq!(claim.spec.job_id, job);
    assert!(claim.spec.prompt.contains("default is Polish"));
    assert_eq!(claim.spec.model.reasoning_effort, ReasoningEffort::Low);
    assert!(f.question(id).await.options.is_none());
    follower.abort();
    let _ = follower.await;
    let mut config = test_config();
    config.data_dir = f.state.config.data_dir.clone();
    config.github.clone_url = f.state.config.github.clone_url.clone();
    let db = Db::open(&f._dir.path().join("private.sqlite"))
        .await
        .unwrap();
    f.state = AppState::with_queue(config, db);
    assert_eq!(resume_unanswered(&f.state).await.unwrap(), 1);
    f.post_result(
        &claim,
        JobOutcome::Succeeded {
            output: good_answer(),
        },
    )
    .await;
    f.wait_for(id, |q| q.state == AskState::Answered).await;
    assert_eq!(
        f.state
            .db
            .questions()
            .get(id, Timestamp::now())
            .await
            .unwrap()
            .job_id,
        Some(job)
    );
    assert!(
        f.state
            .db
            .review_loop()
            .live_passes()
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        f.state
            .db
            .analyses()
            .latest_for_pr(1, Default::default())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn private_comment_ask_context_contains_only_its_payers_history() {
    let f = private_fixture(true).await;
    let item = comment_item(&f.state, "private-history").await;
    crate::test_support::other_user_cookie(&f.state).await;
    let mut ids = Vec::new();
    for (user, text) in [
        ("u2", "OTHER_PAYER_SECRET"),
        ("u1", "MY_PRIVATE_CONTEXT"),
        ("u1", "Current question"),
    ] {
        let id = QuestionId::new_random();
        f.state
            .db
            .questions()
            .create_private_for_pr(
                db::repo::questions::NewPrQuestion {
                    id,
                    pull_request_id: 1,
                    item: item.id,
                    parent_id: None,
                    user_id: user.into(),
                    text: text.into(),
                    context: None,
                    options: None,
                },
                db::repo::questions::PrQuestionLimits {
                    per_pull_request: 100,
                    per_user: 30,
                    user_window_start: Timestamp::now() - SignedDuration::from_hours(1),
                },
                Timestamp::now(),
            )
            .await
            .unwrap();
        if ids.len() < 2 {
            f.state
                .db
                .questions()
                .update(
                    id,
                    &QuestionUpdate::Answered(serde_json::from_value(good_answer()).unwrap()),
                    Timestamp::now(),
                )
                .await
                .unwrap();
        }
        ids.push(id);
    }
    let pr = f.state.db.pull_requests().get(1).await.unwrap().pr;
    let pack = super::private_context_pack(&f.state.db, &pr, ids[2])
        .await
        .unwrap();
    assert!(pack.contains("MY_PRIVATE_CONTEXT"));
    assert!(!pack.contains("OTHER_PAYER_SECRET"));
    assert!(pack.contains("<<<DATA") && pack.contains("<<<END"));
}

#[tokio::test]
async fn private_ask_admission_loss_records_the_link_sentence() {
    let f = private_fixture(true).await;
    let item = comment_item(&f.state, "admission-loss").await;
    let id = QuestionId::new_random();
    f.state
        .db
        .questions()
        .create_private_for_pr(
            db::repo::questions::NewPrQuestion {
                id,
                pull_request_id: 1,
                item: item.id,
                parent_id: None,
                user_id: "u1".into(),
                text: "Does this retry end?".into(),
                context: None,
                options: None,
            },
            db::repo::questions::PrQuestionLimits {
                per_pull_request: 100,
                per_user: 30,
                user_window_start: Timestamp::now() - SignedDuration::from_hours(1),
            },
            Timestamp::now(),
        )
        .await
        .unwrap();
    f.state
        .db
        .llm_credentials()
        .remove_status("u1")
        .await
        .unwrap();
    super::job::run(&f.state, id).await;
    let question = f.question(id).await;
    assert_eq!(question.state, AskState::Failed);
    assert_eq!(
        question.failure.as_deref(),
        Some("Link your Codex account in Settings")
    );
}

#[tokio::test]
async fn required_first_ask_compaction_failure_discards_answer_and_shows_plain_cause() {
    let f = fixture(true).await;
    let previous = f.state.db.agent_sessions().generation(1).await.unwrap();
    let generation = previous + 1;
    f.state
        .db
        .container_sessions()
        .save_analytic(
            1,
            &contracts::ids::UserId("u1".into()),
            previous,
            &db::repo::container_sessions::AnalyticThread {
                thread_id: "analytic".into(),
                generation,
                last_context: Some(contracts::runtime::LastContext {
                    tokens: 90_000,
                    generation,
                }),
            },
        )
        .await
        .unwrap();
    let id = f.asked("f1.5", QUESTION).await;
    f.queued_job(id).await;
    let claim = f.claim().await.unwrap();
    assert_eq!(
        claim
            .spec
            .working_session
            .as_ref()
            .unwrap()
            .preflight
            .as_ref()
            .unwrap()
            .state,
        contracts::runtime::PreflightState::Pending
    );
    f.post_result(
        &claim,
        JobOutcome::Succeeded {
            output: good_answer(),
        },
    )
    .await;
    let question = f.wait_for(id, |q| q.state == AskState::Failed).await;
    assert!(question.answer.is_none());
    assert_eq!(
        question.failure.as_deref(),
        Some(
            "The answer was discarded because the required context shortening was not confirmed. Ask again."
        )
    );
    let stored = f.state.db.jobs().get(claim.spec.job_id).await.unwrap();
    assert_eq!(stored.state, JobState::Failed);
    assert_eq!(stored.attempt, 1);
}

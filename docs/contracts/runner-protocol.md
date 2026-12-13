# Runner protocol (v1)

> v1.3 common amendment: [container contracts](containers.md) and [ADR-025](../decisions/ADR-025-container-runtime.md)
> govern payer/container identity, gateway boundaries, in-place 0030 cleanup and report 4.2. Runtime integration is
> owned by W3/W4/W5/W8; the older runtime description below applies until those packages replace it.


Types: `crates/contracts/src/job/**`. Served only on the runner listener (`SR_RUNNER_LISTEN_ADDR`); never routed
through the reverse proxy. The runner is long-lived and pulls work; the server never calls the runner.

## Messages
| Method | Path | Auth | Body | Reply |
|---|---|---|---|---|
| POST | `/runner/v1/claim` | `Bearer <SR_RUNNER_SECRET>` | `ClaimRequest` | `ClaimResponse` |
| POST | `/runner/v1/jobs/{id}/events` | `Bearer <job token>` | `EventBatch` (empty = heartbeat) | `EventsAck` |
| POST | `/runner/v1/jobs/{id}/output` | `Bearer <job token>` | `OutputReady` | `EventsAck` |
| POST | `/runner/v1/jobs/{id}/result` | `Bearer <job token>` | `JobResult` | 204 |

Errors use `ApiError`: 401 wrong secret or token (compared in constant time against the stored hash); 404 unknown
job; 409 `conflict` for a stale attempt, a job that is no longer claimed or running, or a different output for
the same attempt; 400 malformed body.

## Private comment translation

A `translate_comment` job uses the payer's shared tool-free workspace and an ephemeral thread.
The authorized claim takes its prompt from the active browser request. Each admitted translation
allows one execution attempt. A usage limit ends that job as failed with its metered `usage_limited` result
and pauses the payer until reset. The browser receives 429 and may submit a new translation later.
The runner may retry delivery of its result. It sends only heartbeats and a final result. The server
accepts event batches for lease renewal, discards their text, and rejects provisional output with 409.
It delivers the accepted final answer once, to the originating request, after the attempt and cancellation
checks. A server restart cancels interrupted translations. Active runner leases retain their slot
until the runner acknowledges cancellation or the lease expires.

## Claim
- The runner polls `claim` every 1 s while idle (5 s after a failed claim), reporting successfully retired PRs
  in `retired`. `accept_job` defaults to true; false requests housekeeping and retirement only.
- For an ambiguous quota result after relinking, a poll accepting work may check one payer’s current
  gateway status before assignment. It picks the oldest due check with queued work and reserves it for
  15 seconds. The check has a 2-second budget in addition to the 6-second GitHub budget, within the runner’s
  10-second request timeout. A failure holds only that payer. Other payers remain eligible.
- The server picks the next queued job with a usable, unpaused payer, an available payer slot and a free
  target container. Different payers can hold jobs on the same PR. Eligible interactive jobs precede batch
  jobs, with Ask first and comment assessments second, then oldest first. Claim increments `attempt`
  (including after a pause or a lease expiry), mints a random job token (stored hashed),
  sets the lease, and fills `spec.access` at claim time:
  - `github`: an installation token for the **PR repository only** (explicit `repositories` and read-only
    `permissions`, 1 h, ADR-005) — or `null` when the GitHub App is not installed on the PR repository; then the
    runner configures no `github-mcp-server` and the prompt says related work is not checked. The same holds
    when the App is unusable as configured (key file, key or App id; logged as an error). Any other mint
    failure, a minted token that differs from the request (permissions, repository, visibility, expiry outside
    the job's runtime cap and GitHub's hour), or GitHub's part of the claim exceeding its 6 s budget fails the
    claim (`github_unavailable`); the job is retried after its lease, and a token received after the budget is
    still stored and revoked by the worker once that lease expires. A rejected token is never handed out: it
    is stored encrypted like any other and revoked;
  - `memcan`: URL and token from configuration, plus `allow_write` (default false). The runner offers search tools;
    `add_memory` only when `allow_write` is true, which the server sets for analytic jobs and never for Ask.
- `retire`: PR database keys whose worker containers/volumes and local gateway keys the runner removes;
  it acknowledges successful retirement in the next claim's `retired` (at least once; idempotent).
  Retirement failure is retried without acknowledgement; an unrelated job from the same claim still executes.
- A claim with `accept_job: false` gets no job and mints no job or installation token, but still expires leases,
  resumes paused jobs, acknowledges `retired` and returns pending `retire` entries. The runner polls this way
  below its disk reserve, so removing retired worker volumes can restore free space.
- The job token is for the runner only: never placed in the agent's environment, config, logs or events.
- **Dashboard jobs** (`JobSpec.target` = `{"type":"dashboard","refresh_id":…}`, kind `judge_work`, ADR-018) get
  nothing at claim: `access` stays empty (no installation token is minted, no MemCan endpoint), and `session`,
  `working_session`, `context_pack` and `skills` are cleared. They are claimed only while their refresh is `ranking`
  in the job's ranking attempt (`round`); a superseded attempt's jobs stay unclaimed. The runner refuses (`internal`)
  a dashboard job that carries access, skills, a flow file or a session, and a `judge_work` job of a pull request or
  another kind on a dashboard target; it runs one in an empty job directory without fetch or checkout, starts a fresh
  provider session, keeps its session files inside the job directory (removed with it) and reports no `session`. Codex
  runs it answer-only: `shell_tool` and `view_image` off, `web_search = "disabled"`, read-only sandbox, no MCP server;
  the code-mode `exec` isolate has no network; any tool item (command, MCP, web search, file change, sub-agent) fails
  the job.

## Runner capacity

A runner process keeps at most `SR_WORKER_MAX_RUNNING` jobs in flight (default 3). Compose gives the runner
and launcher the same limit. Claims and retirement acknowledgements are sent in order. Each job owns its
lease, events, cancellation and cleanup until its slot is free. A retirement request for a PR with a local
container still in use is retried. The launcher reserves a worker through the gap between Ensure and
Attach. Shutdown stops claiming, cancels all local attempts and waits for cleanup within the stop grace.

## State machine
`JobState::transition` is the single source (`crates/contracts/src/job/state.rs`):

| From | Event | To |
|---|---|---|
| queued | claim | claimed |
| claimed | first non-empty events or the `output` | running (an empty heartbeat does not start the job) |
| claimed, running | result `succeeded` | succeeded |
| claimed, running | result `failed` | failed |
| claimed, running | result `usage_limited` | failed for a private translation, otherwise paused (`resumes_at`). Credential effects apply to the matching link |
| paused | `resumes_at` passed or the payer linked a replacement account | queued, subject to the current account’s own pause |
| queued | the credential is paused (any job's usage limit) | stays queued; the follower reports `Paused { resumes_at: paused_until }` once per pause end |
| claimed, running | lease expired, cancel requested | cancelled (never re-claimed) |
| claimed, running | lease expired, attempts left | queued |
| claimed, running | lease expired, `attempt ≥ max_attempts` (3) | failed |
| claimed | the claim's context (session, context pack) cannot be prepared | as a lease expiry: queued with the attempt spent, failed (`internal`) at `max_attempts`, cancelled if requested; nothing was handed out |
| queued, paused | cancel | cancelled at once |
| claimed, running | cancel | stays; `cancel_requested` in every ack; ends `cancelled` on any result or at lease expiry |

At lease expiry (`Jobs::expire_leases`) the server clears the job token and the ready output, revokes the
installation token and ends the executor stream; a job with cancel requested ends with a server-built
`cancelled` result.

## Liveness and fencing
Constants: `LeaseTiming::V1` (`crates/contracts/src/job/protocol.rs`; a test checks the inequality).

| Value | Seconds |
|---|---|
| lease granted from the server's receipt of an accepted `events` / `output` request | 60 |
| longest gap between runner requests (empty batch = heartbeat) | 15 |
| runner fence: after the **send** time of the last acked request | 35 |
| SIGTERM → SIGKILL grace | 10 |
| SIGKILL, reaping, credential copy-back | 5 |
| margin before the lease can end | ≥ 10 |

- The runner keeps, per job, the send time (monotonic clock) of the last request that got a 2xx ack. Its
  local deadline is that send time + 35 s. A request is sent before the server receives it, so the server's
  lease (receipt + 60 s) always ends after send + 35 + 10 + 5 + 10 s. A late ack never extends local validity;
  `lease_expires_at` in replies is informational.
- At the deadline the runner stops the agent (SIGTERM, SIGKILL after 10 s), copies the credential back (CAS),
  discards the attempt and posts no result. Only then may the server hand the job to a new claim, so two
  processes never hold the same refresh token. Two lost heartbeats (30 s) still stay inside the deadline.
- The server revokes the attempt's installation token after a lease expires or a result arrives (recovery:
  "Installation-token revocation" below); claims and results never wait for revocations.

## Credential home (ADR-003)
- The per-job `CODEX_HOME` (copy of `auth.json`, generated config, the PR's session files, CAS data)
  lives in a per-job directory (uid `runner`, 0700; the agent uid gets access only to its own job's directory)
  on a disk-backed Docker volume that survives restarts, never in RAM or under `/tmp`; the runner's staging copy
  and CAS data stay on its persistent private volume. Every scratch area is a disk-backed volume (ADR-013
  "Scratch volumes").
- Copy-back happens after the agent process has exited, with compare-and-swap on the master `auth.json`
  (written back only if the master is unchanged since the copy) and only for a copy of the master's identity:
  the stored account id, which its id token must name, and every user and access-token claim the master has
  (threat model T13). A master whose id token does not name its stored account, or whose access token names
  another, is reported unusable at once.
- Stop signal (SIGTERM, SIGINT): the runner cancels the running job and waits for its stop, sweep and
  copy-back, at most 45 s (below the container's 60 s stop grace), then exits without posting a result; the
  server re-queues the job when its lease expires. A copy not brought back by then keeps its compare-and-swap
  base, so the next start recovers it.
- Recovery: on start, before claiming, the runner applies the same CAS to every per-job `CODEX_HOME` left by
  a crash (a rotated refresh token is the only valid one), then deletes those directories. A container
  restart therefore never loses a rotated credential.

## Events
- `seq` starts at 1 per attempt and increases by one; the server stores `(job, attempt, seq)` and ignores
  duplicates, so a retried batch is harmless. Events of a stale attempt are rejected (409).
- `summary` ≤ 200 characters, plain text; never raw command output, file contents or prompt text.
- `EventsAck.cancel_requested`: stop the agent (`LlmProvider::cancel`) and post `cancelled`.

## Output before archival

This phase keeps Ask answers visible while session archives are copied and runner cleanup finishes.
There is no forced compaction turn; archive size and cleanup can still delay the terminal result.
The existing Ask tests cover early publication and reconciliation with cancellation/requeue.

- When the model turn ends, the provider emits `ProviderEvent::OutputReady` and the runner posts
  `OutputReady {attempt, output}` **before** session archival, for every job kind. `output` is the parsed final JSON for JSON jobs, or a JSON string containing the collected tagged file for flow jobs (ADR-014); the server validates and verifies it exactly as a result.
- Ordering: after every event of that turn; at most once per attempt; before the result.
- Retry: on a network error or 5xx the runner retries with the same body (backoff 1, 2, 4 s, within the local
  deadline).
  The server stores it once per attempt (`jobs.ready_output`); an identical repeat answers 200, a different
  output for the same attempt 409. If it never arrives, nothing is lost: the result carries the output.
- Publication: the server may publish a verified ready output at once (Ask answer `answered`, flow progress);
  persistent analysis documents are written from the result.
- Reconciliation: `JobResult` is authoritative. `succeeded` must carry the same output; if it differs the
  server uses the result's output and republishes. A requeued attempt (lease expiry) or a `cancelled` result
  discards the ready output and its publication. When cancel was requested before the output arrived the
  output is stored but not published (`OutputRecorded::Stored {cancel_requested: true}`).
- Failed archival after the output does not fail the job: the result is `succeeded` with
  `session: null` (lost; the next job uses the context pack). This includes a session the runner refuses to
  copy back: more than 4 rollouts or 512 MiB for the thread, a rollout over 256 MiB, or one that is not a
  single regular file (threat model T8b). The rollout restored before the turn is never reported instead.

## Result
- Posted once per attempt; retried with the same body until 204 or a 4xx. The server applies it idempotently
  (`Completion::AlreadyRecorded` for a repeat). A result for a stale attempt is 409 and the runner drops it.
- Cancel wins: if cancel was requested, any result (also `succeeded`) ends the job `cancelled` and the output is
  discarded.
- `llm_call` updates call health only for the link recorded at claim. The job keeps its own `usage`.
- After a link change, a usage limit can come from either account. The server commits the result, usage
  and applicable session checkpoint immediately. In the same transaction it marks the new link for a
  quota check before the next assignment. Only that link’s own deadline can pause it. Replaying a result
  preserves the first receipt and a newer limit invalidates a check in progress. If a replacement status
  reaches SQLite after a limit settled during the Settings read, the new link needs a fresh check too.
- `usage_limited.resets_at` comes from a rollout the agent can write, and a pause does not count as an
  attempt. A time at or before receipt is stored as unknown, so the job waits the 30 minutes of an unknown
  reset (`PAUSE_WITHOUT_RESET`). A coming time is accepted between the first retry pause (1 s,
  `output_retry_secs[0]`) and 7 days after receipt and limited to that range. Both corrections are logged and
  apply to the stored result, `resumes_at` and the matching credential’s pause.

## Agent session (ADR-004)
- One analytic session per PR. `JobSpec.target.pull_request_id` (target `{"type":"pull_request",
  "analysis_id", "pull_request_id", "repo"}`) is the stable PR database key.
  `spec.session` names the analytic `{pull_request_id, thread_id}`, set at claim.
- Additive `working_session`: null for analytic jobs; for Ask,
  `{"user_key":"<64 lowercase SHA-256 hex digits>","analytic_generation":7,"thread_id":null}`.
  A non-null thread restores `<state>/sessions/<pr>/users/<user_key>` first. If unavailable, or null,
  restore the analytic `session` from `<state>/sessions/<pr>/analytic`. Always save Ask to the working
  directory, never analytic. Analytic jobs restore/save only analytic. The runner validates routing before
  invoking the provider; it has no database. The same provider thread id can occur in separate fork archives.
- The server selects a working thread only when its stored generation equals the current analytic generation.
  An effective analytic checkpoint increments that generation. Successful output without an archive clears
  the analytic reference and invalidates forks. Ask results update only the authenticated question's user row;
  repeated/stale results have no effect. Cancelled checkpoints invalidate forks without accepting their thread.
- At most one active job owns each (PR, payer) volume and each payer's judge container. All active
  jobs count toward that payer's Settings job-slot limit.
- Every claim carries a bounded context pack. Analytic packs contain only public PR data and analysis
  documents, including repairs. Ask packs include only that user's latest 20 final Q&A across the PR, fenced
  as untrusted data. The runner supplies this pack on every lazy/re-fork and lost-session fallback, including
  successful analytic restore, but not on a normal working resume. Lost analytic archive starts a new session.
- Session and pack preparation precede token minting; failure releases the claim without spending an attempt.
- `access.memcan.allow_write` is false for Ask: an Ask cannot write private input into shared memory.
  Feedback notes never enter shared memory (server side). No new result fields are needed.
- `jobs.github_access_granted` records whether the attempt's claim got an installation token; the executor
  reports it with the result (`JobUpdate::Finished { github_access }`), the pipeline stores it with the accepted
  PR context (`documents.github_access`), and the Tour's `related_work_checked` reads only that stored fact.
- Cancel and Re-analyze keep the session, including Ask on older analyses. The runner retains archives for
  `SR_RUNNER_SESSION_RETENTION_DAYS` (default 14) after their latest write; only retention or explicit PR removal
  deletes them. PR row ids are never reused.
- New and resumed useful turns set `model_auto_compact_token_limit = 400000`; there is no forced compaction
  turn or reserved deadline budget. Each successful useful turn is archived; usage counts only its delta.
- The prompt identifies the current base/head and the `./repo` checkout. Git trusts exactly that runner-owned
  checkout through the agent environment; plain diff/log/show/blame work without overriding `--git-dir`.
- Claims skip jobs of cancelled analyses. At start-up, before claims are served, the server finishes cancellations
  a crash interrupted (jobs cancelled, documents deleted; idempotent).
- `access.memcan` is filled at claim from the server configuration (never stored, never logged).

## Pipeline recovery (server restart)
Durable state only; no in-memory handle is needed after a restart.
- **Stage link.** Every job carries its stage (`JobStage`: `plan:<batch>`, `pr_context`, `flow:<id>`,
  `ask:<question id>`; `jobs.stage`) and its **generation**: 0 for the first run, 1..2 for repair runs
  (`MAX_REPAIR_RUNS` = 2, brief §5 Pipeline 6). The database allows one live or succeeded job per (analysis,
  stage, generation, round) (`jobs_one_live_per_stage`); a failed or cancelled one may be submitted again. An
  explicit Retry increments `analyses.round` atomically with failed → planning and cancels the earlier round's
  unfinished jobs in the same transaction; jobs are enqueued in the current round and `submit` finds only jobs of
  that round, so a Retry calls the agent again while a restart (same round) re-uses stored outputs. Accepted
  results of an earlier round are re-used only as verified documents. A flow's retry (automatic or requested)
  increments the round too; the succeeded jobs of other flows whose repair was postponed move to the new round,
  so that repair still starts from the stored output.
- **One job at a time.** The driver submits an analysis's pipeline jobs one at a time, in order: plan batches,
  PR context, then the flows in plan order. The next job is submitted only after the previous result was verified
  and its document stored (or the stage ended), so a claim never overtakes the previous result and every context
  pack holds all earlier results. A restart re-submits the first unresolved stage (an idempotent submit returns
  its live job).
- **Not sent.** A flow whose prompt is over budget is never submitted: its lines are Unexplained with reason
  `too_large_for_prompt` (an `unsent` document), and the analysis goes on. Hunks of a file too large for any plan
  prompt get the same reason, stored before the plan.
- **Repair.** When verification rejects the output of a succeeded job of generation g, the pipeline submits
  generation g + 1 with the repair prompt; with g = 2 repair is exhausted: a flow ends without output (its lines
  are Unexplained, the analysis goes on), a plan or PR context fails the analysis. The rejection
  needs no stored flag: verification is deterministic, so after a restart re-verifying the newest succeeded
  generation reproduces the decision.
- **Submit boundary.** `JobExecutor::submit` is idempotent per (stage, generation): an existing live or
  succeeded job's handle is returned (enqueue `Conflict` → `Jobs::list_for_analysis`). A crash between enqueue
  and recording progress therefore never duplicates a job, and a repair is never answered with the rejected
  result of an earlier generation.
- **End boundary.** When an analysis fails or is cancelled, the pipeline calls
  `JobExecutor::cancel_analysis(analysis_id)` once. It requests cancellation of every queued, claimed, running or
  paused pipeline job of the analysis, also jobs submitted before a restart (`QueueExecutor`:
  `Jobs::list_for_analysis` + `Jobs::request_cancel`). `ask` jobs are cancelled with them only when the analysis
  is cancelled or its PR session is removed: a failed pipeline and an explicit Retry leave open questions alone.
- **Result boundary.** `Jobs::complete` stores the result and the state in one transaction, idempotently per
  attempt; a runner retry after a lost reply changes nothing.
- **Persist boundary.** Verification and `Documents::put` (upsert by analysis, kind and key) run from the
  stored `jobs.result`; repeating them yields the same documents. Analysis progress is derived from the
  stored documents, not from counters.
- **At start** the pipeline lists `Analyses::unfinished` and starts one driver per analysis
  (`pipeline::resume_unfinished`). The driver uses only `JobExecutor` and the stored documents, never the jobs
  table: a stage with a document is skipped; every other stage is submitted again, which the submit boundary
  answers with the existing live or succeeded job, followed with `JobExecutor::events`; a succeeded result whose
  document is missing is verified again and persisted, or repaired (next generation) if rejected. Because
  verification is deterministic, this replay reaches the newest generation. Flows are otherwise submitted only
  when admitted (demand, background switch), so the driver first replays every flow with a succeeded job of the
  current round and no document or failure (`FlowWork::unstored`), whatever the switch says: no new agent call.
  An analysis with accepted plan and PR context, no admitted flow and nothing to replay gets no driver. Expired leases are handled by
  `Jobs::expire_leases` as usual.
- **Installation-token revocation.** The encrypted token is stored per (job, attempt) at claim
  (`installation_tokens`). Revocation reads it without removing it (`Jobs::github_token`), calls
  `DELETE /installation/token`, then confirms (`Jobs::confirm_github_token_revoked`). One server worker sweeps
  at start, every minute and when a result or an expired lease nudges it: it first ends overdue leases
  (`Jobs::expire_leases`), then `Jobs::github_tokens_to_revoke` lists every token not used by a claimed or
  running attempt; expired ones are only confirmed. Failed revocations stay listed and are retried with
  exponential backoff (5 s up to 5 min), honouring GitHub's `retry-after` / `x-ratelimit-reset`.
  A crash between read and revocation therefore leaves the
  token listed, and a re-claim never overwrites the previous attempt's token.
  The server also masks the attempt's token in events, outputs and results (T10).

## Secrets and scrubbing
The runner scrubs every known secret value (installation token, MemCan token, job token, runner secret,
Codex access and refresh tokens) from events, ready outputs, results and the session files it stores, before
they leave the job directory. Summaries never carry raw command output. `Secret` values are redacted in
`Debug` and never logged by either side.

An invalid job or worker configuration is `JobOutcome::Failed { kind: configuration, ... }`. The server
preserves the kind as the failed analysis's `reason` and presents a fixed administrator-action sentence.
The analysis UI offers no Retry for it. The runner log identifies the failed step.

## Tagged flow output (ADR-014)

`JobSpec.flow_file` is present only for `analyse_flow`. It contains `context` (version 1:
base/head, full/listed diff, accepted plan, requested flow, move facts, listed thread
aliases) and `previous` (null, or the rejected tagged text for repair).
The runner writes `flow-context.json` mode 0444 in the job directory, creates `out`
mode 0700, hands it to the agent, and restores `previous` as `out/flow.md`. No database
lookup is needed by the runner. `output_schema` is null for these jobs.

`sr-check` is a separate binary built from `analysis`, installed on the agent PATH.
`sr-check format` prints the grammar, `sr-check catalog out/flow.md` prints resolved
file/hunk ids, and `sr-check flow out/flow.md` prints `ok` with exit 0 or line-numbered
problems with nonzero exit. Git reads use the job's `target.repo` at pinned base/head.

The model edits the file until the checker succeeds, then sends one completion line.
No `--output-schema` is passed. After the process sweep, collection uses the existing
no-link copy-out helper with a 1 MiB limit. Missing, unsafe, oversized or invalid UTF-8
files fail the attempt with an explicit instruction to write/check `out/flow.md`.
The result transports the text as a JSON string; the server ignores any checker claim
and repeats parsing/verification from trusted context. Only canonical JSON is stored.
Repairs restore the rejected file explicitly because session archives do not contain
job working files. Plan, PR context and Ask continue using schema-constrained JSON.

## Standalone private comment Ask (v1.3 W8 amendment)

`JobTarget::PullRequestAsk` serializes as `{type: "pull_request_ask", pull_request_id, repo}` and is valid only
for `JobKind::Ask`. It has no analysis/pass ID. The claim carries the authenticated payer, no analytic session,
`working_session.kind = verify`, a context-pack seed and the payer's private working thread when available.
MemCan is absent; GitHub remains read-only and scoped to the target PR repository. The working checkpoint is
stored per (PR, payer, verify). Quota admission applies to assessment passes only; this job is independent.
See [container contracts](containers.md#private-comment-ask-without-an-analysis-approved-w8-contract-amendment).

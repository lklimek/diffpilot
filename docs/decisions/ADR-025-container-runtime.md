# ADR-025: Per-payer containers and gateway boundary

- Status: accepted, implemented container runtime; KL1-A amended for manual provider keys.
- Source: container runtime design v3.3,
  S14-1/2/3/4/5, 2026-11-23; integrated claudius 13.7.0 source pin `71096d7` (W5-authorized update from 13.5.0 `460e5fd`).

Every PR job uses a persistent container per (PR,payer), with one turn at a time. JudgeWork uses a separate
answer-only user container. Long-lived app-server replaces exec; the launcher alone owns the Docker socket.
Workers hold only expiring virtual model keys and per-job read-only GitHub installation tokens in tmpfs files.
Real provider credentials and their durable lifecycle belong only to a separate gateway service/store.

The container is the security boundary (SG1–SG16). No host Codex home is mounted. Workers use Squid with LAN
denied except configured MemCan; gateway upstreams are fixed. Hosted web/image tools are refused by gateway
body checks. Repository code is never built, tested or run. CS1 cwd is `/work`, with `/work` and `/work/repo`
untrusted in system and rewritten user config. Critical runtime overrides and full immutable thread configs
apply before every start/fork/resume. CS2 runner setup is filesystem-only and judge model tools fail the job.

Analytic sessions belong to (PR,payer); the volume is their archive. Same-payer Ask forks with fixed read-only
MemCan config; other users and volume-loss recovery use a private context pack. The first-Ask compaction
preflight above 80k is explicit and durable. Usage sums turn deltas, including compaction, excluding inherited
fork usage. Missing or stale context is recovered before deciding whether to compact.

Gateway refresh uses a dedicated chain with one owner, near-expiry refresh only, durable in-flight markers
and persist-before-use. Unknown outcome quarantines the generation and requires relink; it is never replayed.
Only explicit unlink permits upstream revoke. Tests use fake auth endpoints/tokens; no real-account probes.
KL1-A originally selected gateway-run device linking with singleton `mode: chatgpt_plan`. Link requests reject secrets,
API keys and base URLs; migration 0030 constrains mode and state. Linking may log Codex out elsewhere;
Settings must disclose this risk. No paid fallback or secret export is authorized.

The manual provider option amends KL1-A. The separate Settings key submission passes through the server
to the credentials-scoped gateway. Only the gateway persists it, encrypted. The gateway checks the selected HTTPS root against the operator’s allowlist on connect and use.
Migration 0062 adds the provider name to the allowed modes. One payer has one active provider, selected
explicitly. A successful provider change retires worker keys. No automatic fallback is allowed.
See [CCR10](../contracts/containers.md#per-payer-credentials-ccr10).

Assessments retain native prompt v4 beside claudius host mode. Per-user settings freeze the primary and optional
A/B pair at admission. Both methods share immutable input, head/base and model, but have independent job/attempt
fences; only the primary changes visible items and effects. The secondary stores comparison data only. One
logical pass, including a pair, consumes one of 80 UTC daily slots atomically with all method jobs; retries keep
the same pass/day. Actual owner decision revisions are append-only comparison truth.

### 2026-12-18 amendment: `prompt_v4`-only comment assessment

Owner decision (2026-12-18): new comment assessments schedule only `prompt_v4` without A/B pairing, for every
payer (manual, automatic, continuation, and `assess again` passes). Active UI controls to select another method
or configure/trigger A/B are removed; Settings and Comments display `prompt_v4` alongside the existing 80/day
UTC pass quota and actions. Effective settings normalize any pre-existing stored `claudius_host`, `ab_prs`, or
`ab_until` values to single-method `prompt_v4` without a destructive migration, and `PUT /settings/comment-assessment`
rejects non-`prompt_v4` or A/B updates with HTTP 400.

Deliberate data-preservation boundary: already persisted or in-flight legacy `claudius_host` and paired passes
remain readable/displayable (including read-only historical comparisons and owner-decision history) and
completable/recoverable. `AssessmentMethod::ClaudiusHost`, the existing DB schema constraints, runner handling
of queued legacy jobs, and the host report adapter remain strictly for compatibility with historical/in-flight
passes and are never offered or scheduled for new work. Existing decisions, quotas, deduplication, permissions,
and integration history remain unchanged.

The owner's 2026-11-23 cut-over decision supersedes the empty start, guarded 0030 and D18/W10 settings
export/import. Migration 0030 upgrades the existing database in place, atomically cleaning analysis/runtime
data while preserving users, sign-in/GitHub auth, tenants/allow-list, installation and dashboard settings,
channels, PAT/webhook configuration, watches and snoozes. The complete keep/clean inventory is in the
[container contracts](../contracts/containers.md#persistence-and-cut-over). No stored auth is read or logged.
Old Codex credentials are dropped/recreated empty and plan-only (CCR10); gateway relinking is required.
A fresh database remains supported. Applied migrations remain append-only; 0030 is still unmerged.
Database code and transactions remain behind the db repository API.

## v1.5 payer preferences

A model and reasoning effort, Ask effort and dashboard ranking effort belong to the user whose provider
bills the job. Migration 0039 adds personal overrides and retains the installation choice as a
read-only fallback. Built-in defaults apply where neither value exists. Settings writes only the
authenticated user's requested field, across all their tenant memberships.

Admission snapshots the current effective choice into the queued job. New analyses use the creator,
explicit analysis retries use the retrying user, Ask uses the asker, and comment assessment uses its
initiator or selected watcher. Ranking uses the dashboard user. Both jobs of a paired assessment use
the same payer and selection. A lease or method retry retains its existing job spec.

Each payer has a logical execution lane with an independent concurrent job limit. Migration 0040
defaults each user to one slot. Settings may raise or lower it; lower limits let existing attempts finish.
Claim counts active leases by payer and keeps the (PR, payer) and judge-container exclusions. The runner
can serve multiple eligible jobs, and the launcher retains its independent `SR_WORKER_MAX_RUNNING`
limit on worker containers.

This supersedes ADR-013 and the unmerged ADR-024 design. It amends ADR-002/003/004/005/017/023 and plan §5.4.
`runner::provider` owns Codex JSON-RPC and session policy. `runner::launcher` sets the container’s Codex
directories and attaches the fixed `codex app-server proxy` command to the worker socket. `server::gateway`
owns upstream authentication and transport and may use secrets/config/contracts but not db.
Runner gains launcher mode and gateway admin access, with no DB or GitHub API client. JobSpec remains
self-contained and model selection and the fake provider remain. The server and worker are rebuilt together for
the [shared checker format](../contracts/agent-output-format.md).

See [container contracts](../contracts/containers.md) for types and persistence, the
[threat model](../contracts/threat-model.md) for SG1–SG16 and accepted risks, and the
[runbook](../runbook.md) for fresh start, in-place 0030 upgrade, backup and Settings linking.

Deployment has five images: server (including gateway binary), runner/launcher, worker, fetch and Squid.
Only launcher holds the Docker socket, with no network. Separate internal worker and judge networks expose
only model listeners; admin is bound to the runner interface. Worker/fetch references are digest-pinned.
A registry with its host port published on 127.0.0.1 supplies real digests for local builds. New instances use
a dedicated NAT bridge with inter-container communication disabled and a digest-pinned image; running legacy
instances are preserved with a notice until owner-scheduled replacement. `deploy/dev/local-containers.sh` prepares images,
new runtime keys and non-secret configuration; it never deploys the live application stack. The credentials
scope file may be `10010:<host-gid> 0440` locally so the host-uid server can read it; other gateway secrets
stay `10010:10010 0400`, and the runner's keys copy is `10002:10002 0400`.

Validation: offline image tests, CS3 through Squid, live SG5/SG7 probes with fake listeners, MSW Playwright and
full-stack fake-provider journeys. Security review is a separate coordinator gate. No real-account auth probe
is part of acceptance. The worker/launcher/gateway are trusted infrastructure; Docker operators remain trusted.

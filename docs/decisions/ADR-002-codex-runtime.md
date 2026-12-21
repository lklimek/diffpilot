# ADR-002: Codex runtime — model, per-job configuration, sandbox, repository isolation, sub-agents, skills

## v1.3 container amendment (2026-11-24)

App-server over the launcher's attach relay replaces `codex exec`. CS1 uses `/work` as cwd, persistent
`/work/codex` thread state and tmpfs-only job keys. Both `/work` and `/work/repo` stay untrusted; full fixed
kind configuration is sent on start/fork/resume. The curated claudius tree is image-owned and read-only,
including sibling skills and `CLAUDE_PLUGIN_ROOT`. The integrated pin is 13.7.0 `71096d7`, replacing design
v3.3's 13.5.0 pin (W5 handoff). The server and worker are rebuilt together for the
[shared checker format](../contracts/agent-output-format.md). Sub-agents and hosted
web search remain disabled. CS2 uses filesystem RPCs only; any judge model tool item fails the job.

This amendment and [ADR-025](ADR-025-container-runtime.md) take precedence over the historical text below.


> Amended for v1.3 by [ADR-025](ADR-025-container-runtime.md): per-payer containers, app-server,
> gateway-only real credentials, file-based read-only GitHub tokens and host report 4.2.
> ADR-025 extends KL1-A with manual provider configuration alongside ChatGPT device login.


- Status: accepted (coordinator, 2026-11-16, after spikes S1a, S1b, S2, S7; amended 2026-11-22, 2026-11-23)
- Source: `docs/spikes/S1a-codex-basics.md`, `S1b-codex-sessions-isolation.md`, `S2-claudius-skills.md`,
  `S7-llm-capability.md`; plan §5.2–§5.4; brief §5.

## Decisions
- **Model (owner decision, 2026-11-17).** `select_model` remains the single plain Rust selector. It uses
  the installation-wide Settings choice, falling back to `gpt-6.1-sol`, effort `high`. The fixed S1a catalog
  is `gpt-6.1-sol`, `gpt-6-sol`, `gpt-5.6-sol`, `gpt-6-astra`; efforts are `low`, `medium`, `high`.
  Any signed-in allowlisted user can save the choice with CSRF protection. A singleton row records the
  choice, changer login and time; each submission reads it, including later jobs of running analyses.
  Already submitted jobs keep their immutable spec. The runner passes its model and effort to Codex;
  the Tour lists distinct choices from claimed job specs, including Ask and repair jobs.
- **Per-job configuration.** Each job gets a fresh `CODEX_HOME` outside `/tmp` (Codex refuses helper aliases
  there) holding a generated lean `config.toml` (S1a: analytics off; plugins, apps, remote plugins, image
  generation, browser/computer use, hooks, tool suggestions, goals and daemon auto-start off), a copy of the
  credential (ADR-003) and this analysis's session files (ADR-004).
- **Codex sandbox off** (`sandbox_mode = "danger-full-access"`, `approval_policy = "never"`). bubblewrap needs
  `seccomp=unconfined` and `apparmor=unconfined` in the container, which weakens T4 more than the sandbox adds.
  T1–T4 (separate uid, scrubbed environment, `cap_drop: ALL`, `no-new-privileges`, read-only root, Squid-only
  egress) are the compensating controls.
  For the owner: [fallback] Codex's own sandbox is disabled; enabling it needs seccomp and AppArmor unconfined.
- **Repository configuration isolation.** Codex runs with cwd = the job dir and the checkout at `<job>/repo`, so
  the repository's AGENTS.md, `.agents/skills` and `.codex/` are not discovered; `project_doc_max_bytes = 0` and
  `features.hooks = false` as a second layer; the project is never marked trusted. The prompt names repository
  files (AGENTS.md and CLAUDE.md included) untrusted data (S7 finding 8).
- **Sub-agents off** (`[agents] enabled = false` with `features.multi_agent_v2 = false`; amendment 2026-11-23
  supersedes `features.multi_agent = false`). Child threads write their own rollouts, their usage is not
  in the parent's totals and `spawn_agent` is not visible in JSONL; S2 shows delegation fires unprompted. The
  prompt does not offer sub-agents.
  For the owner: [deviation] brief §5 and the owner decision allow sub-agents at the agent's discretion; v1
  disables them. Revisit when usage accounting and archives follow child threads.
- **Skills.** The runner owns a checkout of `lklimek/claudius` at a configured ref and exposes a read-only
  allow-list of skill directories at `$HOME/.agents/skills` of the agent uid; v1 list: `severity`.
  `[skills.bundled] enabled = false`. Prompts name the skill to apply. The resolved claudius commit is returned
  in `JobResult.skills_commit` and recorded per analysis. `report-format` is not mounted (it competes with the
  output schema).
- **Severity output.** The agent rates with `severity` but emits only the band `low | medium | high`; the
  skill's numeric likelihood/impact/relevance values never appear in any schema (brief §1).

## Consequences
- The runner image and WP3-OPS need no seccomp or AppArmor relaxation.
- The agent can read its per-job `CODEX_HOME` (credential copy, config); accepted under T1/T9 (WP1-T).

## Amendment (2026-11-22, SK1, ADR-023; superseded by the amendment of 2026-11-23)
- `verify_comments` jobs mount `severity` and `check-pr-comments` (`contracts::agent::verify_comments::SKILLS`);
  analysis and Ask jobs keep `severity`. The server hands a `verify_comments` job only those skills and the runner
  refuses one with any other (`misfit`); still no MemCan endpoint and no session. `report-format` stays unmounted.
  The prompt names both skills and states that the output schema and "no GitHub actions" win over any skill step
  (no gh or other scripts, no posting, no report.json or other file). Default `SR_RUNNER_SKILLS`:
  `severity,check-pr-comments`.
- The claudius commit is recorded per comment assessment (`CommentAssessment.skills_commit`) and shown as
  provenance ("Assessed with claudius <short sha>"). Owner Q28 = c: it is not part of the assessment fingerprint, so
  a new claudius commit never re-assesses anything; only new or changed items and "Assess again" use the current
  skills. The prompt text change is recorded under the same `VERIFY_PROMPT_VERSION` for the same reason.

## Amendment (2026-11-23, Codex CLI 0.171.0)
- Codex CLI 0.171.0 replaces 0.167.0 (runner image and the S1a spike image `diffpilot-spike-codex:0.171.0`).
- The catalog adds `gpt-6.2-sol` ("Sol 6.2") and `gpt-6.2-astra` ("Astra 6.2"): both in the subscription's
  Codex 0.171 model list; the real schema smoke passed for Sol 6.2 (every default kind) and Astra 6.2 (`ask`).
  The fallback stays `gpt-6.1-sol`, effort `high`.
- **Sub-agents off** is now `[agents] enabled = false`. `features.multi_agent = false` never removed the sub-agent
  tools a model's catalog entry selects (`multi_agent_version = "v2"` for `gpt-6.1-sol`; the S7 rollout of 0.167
  still offered `spawn_agent`). Codex 0.168 deprecated the key and warns about it on every job; the runner no longer
  writes it. An enabled `features.multi_agent_v2` would win over `[agents]`, so the config pins it off. As a
  best-effort signal the runner logs a warning when the `codex exec` JSONL reports a sub-agent call: it reports
  `collab_tool_call` items for spawn, send_input, wait (also for resume) and close, but drops the V2 message tools
  `send_message`, `followup_task`, `interrupt_agent` and `list_agents` (S1b saw only `wait`).

## Amendment (2026-11-23, owner decision, comparison report R8 and R13)
- `verify_comments` jobs mount no skill (`JobKind::VerifyComments.required_skills()` is empty) and the runner refuses
  one that carries any (`misfit`). Their prompt states, in diffpilot's words, what they took from the skills: the four
  gates the output schema allows (G-FUNDS, G-SECRET, G-CRYPTO, G-DATA), the category catalogue, the necessity rule
  and the checking rules and decision kinds of `check-pr-comments`. Reading both skills cost about 37 KB of tool
  output per job (S13-3 §4) and their fetch, reply and report steps conflicted with the job.
- Analysis, repair and Ask jobs keep `severity`; the runner's claudius checkout, `SR_RUNNER_SKILLS` (default
  `severity`) and the required-skills check at start stay for them. A list that still names `check-pr-comments` is
  accepted.
- Comment assessments made from then on carry no claudius commit (`skills_commit` null).

## Amendment (2026-12-18, Codex CLI 0.179.0)
- Worker image Codex CLI upgrades from `0.171.0` to `0.179.0` (`codex-package-x86_64-unknown-linux-musl.tar.gz`,
  SHA-256 pinned in `deploy/worker/Dockerfile`). Upstream `LICENSE`, `NOTICE`, and
  `codex-rs/vendor/bubblewrap/COPYING` digests were re-verified unchanged at tag `rust-v0.179.0`.
- The catalog adds `gpt-6.3-astra` ("Astra 6.3") with the existing effort levels (`low`, `medium`, `high`); the
  default fallback stays `gpt-6.1-sol`, effort `high`. Runner `model_window` configures `gpt-6.3-astra` at
  `272_000` tokens from the Codex catalog `context_window` (not the upstream API's higher `max_context_window`).
  The fake-upstream app-server test verifies that `gpt-6.3-astra` dispatches and completes a turn with the 272k
  window when advertised by `model/list`, and fails with `ModelUnavailable` before `thread/start` when absent.
- `deploy/worker/config.toml` removes `features.plugin_discovery_prefetch`, which Codex 0.179.0 marks
  `removed`. Both CS1 and CS2 presets pass `codex app-server --strict-config --print-startup-config`.
- Offline compatibility smoke against the pinned 0.179.0 binary confirmed:
  - `codex app-server --listen unix:///run/dp/app.sock` (requires restrictive parent directory permissions,
    satisfied by `/run/dp` `mode=0700`) with `codex app-server proxy --sock /run/dp/app.sock` and WebSocket
    JSON-RPC.
  - `model/list` (`GET /v1/models?client_version=0.179.0`) returns `gpt-6.3-astra` and all existing diffpilot
    models when the upstream returns a Codex-shaped catalog; a standard OpenAI-shaped `/v1/models` `data` array
    fails Codex catalog decode and triggers Codex's built-in catalog fallback rather than verifying upstream
    account/model access (real model turns still depend on the configured provider offering the requested slug).
  - `skills/config/write` preserves the `$CODEX_HOME/config.toml` symlink and writes through to `/run/dp/config.toml`.
  - `fs/*`, `command/exec`, `thread/{start,resume,fork,compact/start}`, `turn/{start,interrupt}`,
    `invalid_json_schema` error mapping, and the cold-resume fork ID-only rejoin workaround remain compatible;
    `POST /v1/responses` sends uncompressed JSON passing gateway body/tool policy with sub-agent and hosted
    web/image/browser/computer tools disabled.
  - Compatibility note: `thread/resume` and `thread/fork` now emit a non-blocking `deprecationNotice` advising
    `excludeTurns: true` with `thread/turns/list` and `thread/items/list` for paginated threads; full-history
    hydration remains functional in 0.179.0.

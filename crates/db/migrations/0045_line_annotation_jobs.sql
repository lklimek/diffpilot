-- Add a dedicated, revision-pinned annotation job without discarding existing tasks or results.
PRAGMA defer_foreign_keys = ON;

CREATE TABLE line_annotation_runs (
    id              TEXT NOT NULL PRIMARY KEY,
    tenant_id       TEXT NOT NULL,
    pull_request_id INTEGER NOT NULL,
    base_sha        TEXT NOT NULL,
    head_sha        TEXT NOT NULL,
    language        TEXT NOT NULL CHECK (language IN ('en', 'pl', 'ru')),
    created_at      TEXT NOT NULL,
    UNIQUE (pull_request_id, base_sha, head_sha, language),
    UNIQUE (id, tenant_id),
    UNIQUE (id, tenant_id, pull_request_id),
    FOREIGN KEY (pull_request_id, tenant_id) REFERENCES pull_requests (id, tenant_id) ON DELETE CASCADE
) STRICT;

CREATE TABLE line_annotation_requests (
    run_id       TEXT NOT NULL,
    tenant_id    TEXT NOT NULL,
    user_id      TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    model_choice TEXT NOT NULL CHECK (json_valid(model_choice)),
    PRIMARY KEY (run_id, user_id),
    FOREIGN KEY (run_id, tenant_id) REFERENCES line_annotation_runs (id, tenant_id) ON DELETE CASCADE
) STRICT;

-- Keep the existing child tables and their data, including encrypted tokens and active leases.
CREATE TEMP TABLE saved_annotation_migration_tokens AS SELECT * FROM installation_tokens;
CREATE TEMP TABLE saved_annotation_migration_events AS SELECT * FROM job_events;
DROP TABLE installation_tokens;
DROP TABLE job_events;
DROP TRIGGER assessment_primary_item;
DROP TRIGGER assessment_primary_item_update;

CREATE TABLE replacement_jobs (
    id                      TEXT NOT NULL PRIMARY KEY,
    tenant_id               TEXT NOT NULL REFERENCES tenants (id),
    analysis_id             TEXT REFERENCES analyses (id) ON DELETE CASCADE,
    refresh_id              TEXT REFERENCES dashboard_refreshes (id) ON DELETE CASCADE,
    pass_id                 TEXT REFERENCES comment_passes (id) ON DELETE CASCADE,
    private_question_id     TEXT,
    assessment_pass_id      TEXT,
    assessment_method       TEXT CHECK (assessment_method IN ('claudius_host','prompt_v4')),
    line_annotation_run_id  TEXT,
    kind                    TEXT NOT NULL CHECK (kind IN ('plan', 'pr_context', 'analyse_flow', 'ask', 'judge_work', 'verify_comments', 'explain_lines')),
    priority                INTEGER NOT NULL CHECK (priority IN (0, 1)), -- 0 interactive, 1 batch
    state                   TEXT NOT NULL CHECK (state IN ('queued', 'claimed', 'running', 'succeeded', 'failed', 'cancelled', 'paused')),
    spec                    TEXT NOT NULL CHECK (json_valid(spec)),
    payer_id                TEXT NOT NULL REFERENCES users (id),
    pull_request_id         INTEGER REFERENCES pull_requests (id) ON DELETE CASCADE,
    attempt                 INTEGER NOT NULL DEFAULT 0,
    max_attempts            INTEGER NOT NULL DEFAULT 3,
    lease_expires_at        TEXT,
    job_token_hash          BLOB,
    cancel_requested        INTEGER NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0, 1)),
    resumes_at              TEXT,
    ready_output            TEXT CHECK (ready_output IS NULL OR json_valid(ready_output)), -- posted before compaction
    ready_output_attempt    INTEGER CHECK ((ready_output IS NULL) = (ready_output_attempt IS NULL)),
    result                  TEXT CHECK (result IS NULL OR json_valid(result)),
    stage                   TEXT NOT NULL CHECK ((kind = 'plan' AND stage LIKE 'plan:%')
                                OR (kind = 'pr_context' AND stage = 'pr_context')
                                OR (kind = 'analyse_flow' AND stage LIKE 'flow:%')
                                OR (kind = 'ask' AND stage LIKE 'ask:%')
                                OR (kind = 'judge_work' AND stage LIKE 'judge:%')
                                OR (kind = 'verify_comments' AND stage LIKE 'verify:%')
                                OR (kind = 'explain_lines' AND stage LIKE 'line_annotations:%')), -- JobStage::key
    generation              INTEGER NOT NULL DEFAULT 0 CHECK (generation BETWEEN 0 AND 2), -- 0 first run, 1..2 repairs
    round                   INTEGER NOT NULL DEFAULT 0, -- analysis round, or the refresh's ranking attempt, at enqueue
    github_access_granted   INTEGER NOT NULL DEFAULT 0 CHECK (github_access_granted IN (0, 1)), -- last claim had a token
    flow_id                 TEXT,
    question_id             TEXT,
    created_at              TEXT NOT NULL,
    claimed_at              TEXT,
    finished_at             TEXT,
    UNIQUE (id,assessment_pass_id,assessment_method,tenant_id,payer_id),
    FOREIGN KEY (assessment_pass_id,assessment_method,tenant_id,payer_id)
        REFERENCES assessment_method_runs(pass_id,method,tenant_id,payer_id),
    FOREIGN KEY (private_question_id,pull_request_id,payer_id,tenant_id)
        REFERENCES questions(id,pull_request_id,user_id,tenant_id) ON DELETE CASCADE,
    CHECK (private_question_id IS NULL OR
        (kind='ask' AND question_id IS private_question_id AND stage='ask:' || private_question_id
         AND json_extract(spec,'$.target.type') IS 'pull_request_ask'
         AND json_extract(spec,'$.target.pull_request_id') IS pull_request_id
         AND json_extract(spec,'$.payer') IS payer_id AND json_type(spec,'$.assessment') IS NULL)),
    CHECK ((json_extract(spec,'$.target.type') IS 'pull_request_ask') = (private_question_id IS NOT NULL)),
    FOREIGN KEY (line_annotation_run_id, tenant_id, pull_request_id)
        REFERENCES line_annotation_runs (id, tenant_id, pull_request_id) ON DELETE CASCADE,
    CHECK ((kind = 'explain_lines') = (line_annotation_run_id IS NOT NULL)),
    CHECK (line_annotation_run_id IS NULL OR (
         json_extract(spec, '$.target.type') IS 'line_annotations'
         AND json_extract(spec, '$.target.run_id') IS line_annotation_run_id
         AND json_extract(spec, '$.target.pull_request_id') IS pull_request_id
         AND stage = 'line_annotations:' || json_extract(spec, '$.target.batch'))),
    CHECK ((assessment_pass_id IS NULL) = (assessment_method IS NULL)),
    CHECK ((analysis_id IS NOT NULL) + (refresh_id IS NOT NULL) + (pass_id IS NOT NULL) + (assessment_pass_id IS NOT NULL) + (private_question_id IS NOT NULL) + (line_annotation_run_id IS NOT NULL) = 1),
    CHECK ((kind = 'judge_work') = (refresh_id IS NOT NULL)),
    CHECK ((kind = 'verify_comments') = (pass_id IS NOT NULL OR assessment_pass_id IS NOT NULL)),
    CHECK ((kind = 'judge_work') = (pull_request_id IS NULL)),
    CHECK (attempt >= 0 AND max_attempts > 0),
    CHECK (round >= 0)
) STRICT;

INSERT INTO replacement_jobs (id, tenant_id, analysis_id, refresh_id, pass_id, private_question_id, assessment_pass_id, assessment_method, kind, priority, state, spec, payer_id, pull_request_id, attempt, max_attempts, lease_expires_at, job_token_hash, cancel_requested, resumes_at, ready_output, ready_output_attempt, result, stage, generation, round, github_access_granted, flow_id, question_id, created_at, claimed_at, finished_at)
SELECT id, tenant_id, analysis_id, refresh_id, pass_id, private_question_id, assessment_pass_id, assessment_method, kind, priority, state, spec, payer_id, pull_request_id, attempt, max_attempts, lease_expires_at, job_token_hash, cancel_requested, resumes_at, ready_output, ready_output_attempt, result, stage, generation, round, github_access_granted, flow_id, question_id, created_at, claimed_at, finished_at FROM jobs ORDER BY rowid;
DROP TABLE jobs;
ALTER TABLE replacement_jobs RENAME TO jobs;

CREATE TABLE installation_tokens (
    job_id     TEXT NOT NULL REFERENCES jobs (id),
    tenant_id  TEXT NOT NULL REFERENCES tenants (id),
    attempt    INTEGER NOT NULL,
    ciphertext BLOB NOT NULL,
    expires_at TEXT NOT NULL,
    PRIMARY KEY (job_id, attempt)
) STRICT;

CREATE TABLE job_events (
    job_id    TEXT NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    tenant_id TEXT NOT NULL REFERENCES tenants (id),
    attempt   INTEGER NOT NULL,
    seq       INTEGER NOT NULL,
    at        TEXT NOT NULL,
    body      TEXT NOT NULL CHECK (json_valid(body)),
    PRIMARY KEY (job_id, attempt, seq)
) STRICT;

INSERT INTO installation_tokens SELECT * FROM saved_annotation_migration_tokens;
INSERT INTO job_events SELECT * FROM saved_annotation_migration_events;
DROP TABLE saved_annotation_migration_tokens;
DROP TABLE saved_annotation_migration_events;

CREATE INDEX jobs_claim_order ON jobs (state, priority, created_at);
-- Idempotent submit: one live or succeeded job per pipeline stage, generation (repair run) and round (Retry); a
-- failed or cancelled one may be submitted again.
CREATE UNIQUE INDEX jobs_one_live_per_stage ON jobs (analysis_id, stage, generation, round)
    WHERE state NOT IN ('failed', 'cancelled');
CREATE INDEX jobs_by_analysis ON jobs (analysis_id, state);
CREATE UNIQUE INDEX jobs_one_live_per_private_question ON jobs(private_question_id,generation)
    WHERE private_question_id IS NOT NULL AND state NOT IN ('failed','cancelled');
-- The same for judge batches: one live or succeeded job per refresh, batch and ranking attempt (Retry ranking).
CREATE UNIQUE INDEX jobs_one_live_per_judge_stage ON jobs (refresh_id, stage, generation, round)
    WHERE refresh_id IS NOT NULL AND state NOT IN ('failed', 'cancelled');
CREATE INDEX jobs_by_refresh ON jobs (refresh_id, state) WHERE refresh_id IS NOT NULL;
-- One live or succeeded job per assessment pass.
CREATE UNIQUE INDEX jobs_one_live_per_pass ON jobs (pass_id, stage, generation)
    WHERE pass_id IS NOT NULL AND state NOT IN ('failed', 'cancelled');

CREATE UNIQUE INDEX jobs_one_running_per_pr_payer ON jobs (pull_request_id, payer_id)
    WHERE pull_request_id IS NOT NULL AND state IN ('claimed', 'running');
CREATE UNIQUE INDEX jobs_one_running_per_tool_free_payer ON jobs (payer_id)
    WHERE kind IN ('judge_work', 'explain_lines') AND state IN ('claimed', 'running');
CREATE TRIGGER jobs_container_target_insert BEFORE INSERT ON jobs
WHEN (NEW.analysis_id IS NOT NULL AND NEW.pull_request_id IS NOT
          (SELECT pull_request_id FROM analyses WHERE id = NEW.analysis_id))
  OR (NEW.pass_id IS NOT NULL AND NEW.pull_request_id IS NOT
          (SELECT pull_request_id FROM comment_passes WHERE id = NEW.pass_id))
BEGIN SELECT RAISE(ABORT, 'job container does not match target'); END;
CREATE TRIGGER jobs_container_target_update BEFORE UPDATE OF analysis_id, pass_id, pull_request_id, kind ON jobs
WHEN (NEW.analysis_id IS NOT NULL AND NEW.pull_request_id IS NOT
          (SELECT pull_request_id FROM analyses WHERE id = NEW.analysis_id))
  OR (NEW.pass_id IS NOT NULL AND NEW.pull_request_id IS NOT
          (SELECT pull_request_id FROM comment_passes WHERE id = NEW.pass_id))
BEGIN SELECT RAISE(ABORT, 'job container does not match target'); END;

CREATE INDEX jobs_active_by_payer ON jobs (payer_id)
    WHERE state IN ('claimed', 'running');

CREATE TRIGGER assessment_primary_item BEFORE INSERT ON comment_assessments
WHEN NEW.pass_id IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM assessment_passes p JOIN comment_items i ON i.pull_request_id=p.pull_request_id AND i.tenant_id=p.tenant_id
    WHERE p.id=NEW.pass_id AND i.id=NEW.item_id AND p.head=NEW.head
    AND EXISTS(SELECT 1 FROM assessment_method_runs r JOIN jobs j ON j.id=r.job_id
        WHERE r.pass_id=p.id AND r.method=p.primary_method AND r.job_id=NEW.job_id
        AND r.status='succeeded' AND r.accepted_attempt=j.attempt))
BEGIN SELECT RAISE(ABORT,'primary assessment must match frozen head and PR'); END;
CREATE TRIGGER assessment_primary_item_update BEFORE UPDATE ON comment_assessments
WHEN NEW.pass_id IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM assessment_passes p JOIN comment_items i ON i.pull_request_id=p.pull_request_id AND i.tenant_id=p.tenant_id
    WHERE p.id=NEW.pass_id AND i.id=NEW.item_id AND p.head=NEW.head
    AND EXISTS(SELECT 1 FROM assessment_method_runs r JOIN jobs j ON j.id=r.job_id
        WHERE r.pass_id=p.id AND r.method=p.primary_method AND r.job_id=NEW.job_id
        AND r.status='succeeded' AND r.accepted_attempt=j.attempt))
BEGIN SELECT RAISE(ABORT,'primary assessment must match frozen head and PR'); END;
CREATE UNIQUE INDEX jobs_one_assessment_method ON jobs(assessment_pass_id,assessment_method) WHERE assessment_pass_id IS NOT NULL;
CREATE TRIGGER assessment_job_target BEFORE INSERT ON jobs
WHEN NEW.assessment_pass_id IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM assessment_passes p WHERE p.id=NEW.assessment_pass_id AND p.pull_request_id=NEW.pull_request_id
    AND json_extract(NEW.spec,'$.assessment.pass_id') IS p.id
    AND json_extract(NEW.spec,'$.assessment.method') IS NEW.assessment_method
    AND json_extract(NEW.spec,'$.payer') IS p.payer_id
    AND json_extract(NEW.spec,'$.target.pass_id') IS p.id
    AND json_extract(NEW.spec,'$.target.repo.head_sha') IS p.head
    AND json_extract(NEW.spec,'$.target.repo.base_sha') IS p.base)
BEGIN SELECT RAISE(ABORT,'assessment job must use frozen input'); END;
CREATE TRIGGER assessment_job_identity BEFORE UPDATE OF assessment_pass_id,assessment_method,payer_id,pull_request_id,tenant_id ON jobs
WHEN OLD.assessment_pass_id IS NOT NULL OR NEW.assessment_pass_id IS NOT NULL
BEGIN SELECT RAISE(ABORT,'assessment job identity is frozen'); END;

CREATE TABLE line_annotation_batches (
    run_id     TEXT NOT NULL,
    tenant_id  TEXT NOT NULL,
    batch      INTEGER NOT NULL CHECK (batch >= 0),
    file       TEXT NOT NULL,
    path       TEXT NOT NULL,
    side       TEXT NOT NULL CHECK (side IN ('head', 'base')),
    expected   TEXT NOT NULL CHECK (json_valid(expected) AND json_type(expected) = 'array'),
    accepted   TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(accepted) AND json_type(accepted) = 'array'),
    job_id     TEXT UNIQUE REFERENCES jobs (id),
    PRIMARY KEY (run_id, batch),
    FOREIGN KEY (run_id, tenant_id) REFERENCES line_annotation_runs (id, tenant_id) ON DELETE CASCADE
) STRICT;
CREATE INDEX line_annotation_batches_by_file ON line_annotation_batches (run_id, file);

-- The live assessment-method foreign key resolves against the rebuilt parent table.
CREATE TEMP TABLE annotation_migration_check (violation INTEGER CHECK (violation = 0));
INSERT INTO annotation_migration_check SELECT 1 FROM pragma_foreign_key_check LIMIT 1;
DROP TABLE annotation_migration_check;
PRAGMA defer_foreign_keys = OFF;

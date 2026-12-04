-- A reader's selection follows the PR head, including all-flows selections made before planning.
CREATE TABLE pr_analysis_demand (
    pull_request_id INTEGER NOT NULL,
    tenant_id       TEXT NOT NULL,
    user_id         TEXT NOT NULL,
    head            TEXT NOT NULL,
    language        TEXT NOT NULL,
    kind            TEXT NOT NULL CHECK (kind IN ('initial', 'flow', 'comments')),
    target          TEXT NOT NULL DEFAULT '',
    requested       INTEGER NOT NULL CHECK (requested IN (0, 1)),
    updated_at      TEXT NOT NULL,
    CHECK (kind = 'flow' OR target = ''),
    CHECK ((kind = 'comments' AND language = '') OR (kind <> 'comments' AND language IN ('en','pl','ru'))),
    PRIMARY KEY (pull_request_id, head, language, kind, target, user_id),
    FOREIGN KEY (pull_request_id, tenant_id) REFERENCES pull_requests (id, tenant_id) ON DELETE CASCADE,
    FOREIGN KEY (tenant_id, user_id) REFERENCES memberships (tenant_id, user_id) ON DELETE CASCADE
) STRICT;

-- Preserve a request that was already running when the explicit selections were introduced.
INSERT OR IGNORE INTO pr_analysis_demand
    (pull_request_id, tenant_id, user_id, head, language, kind, target, requested, updated_at)
SELECT p.pull_request_id, p.tenant_id, p.user_id, p.head, '', 'comments', '', 1, p.created_at
FROM comment_passes p JOIN memberships m ON m.tenant_id=p.tenant_id AND m.user_id=p.user_id
WHERE p.cause='opened' AND (
    p.state IN ('queued','running') OR (
        p.state='finished' AND EXISTS (
            SELECT 1 FROM comment_passes q
            WHERE q.pull_request_id=p.pull_request_id AND q.tenant_id=p.tenant_id
              AND q.cause='question' AND q.state IN ('queued','running')
              AND json_extract(q.sent, '$[0].resume_after_question')=p.id
        )
    )
);

ALTER TABLE analyses ADD COLUMN flow_demand_loaded INTEGER NOT NULL DEFAULT 0 CHECK (flow_demand_loaded IN (0, 1));
ALTER TABLE flow_work ADD COLUMN legacy_request INTEGER NOT NULL DEFAULT 0 CHECK (legacy_request IN (0, 1));
UPDATE flow_work SET legacy_request=1 WHERE requested_at IS NOT NULL;

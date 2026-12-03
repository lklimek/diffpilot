-- A manual review creates pending comments on a pull request without an analysis.
ALTER TABLE comment_requests RENAME TO analysed_comment_requests;

CREATE TABLE comment_requests (
    user_id         TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    idempotency_key TEXT NOT NULL,
    tenant_id       TEXT NOT NULL REFERENCES tenants (id),
    analysis_id     TEXT REFERENCES analyses (id) ON DELETE CASCADE,
    pull_request_id INTEGER REFERENCES pull_requests (id) ON DELETE CASCADE,
    request_hash    BLOB NOT NULL,
    state           TEXT NOT NULL CHECK (state IN ('in_progress', 'done', 'failed')),
    response        TEXT CHECK (response IS NULL OR json_valid(response)),
    created_at      TEXT NOT NULL,
    PRIMARY KEY (user_id, idempotency_key),
    CHECK ((analysis_id IS NULL) != (pull_request_id IS NULL))
) STRICT;

INSERT INTO comment_requests (user_id, idempotency_key, tenant_id, analysis_id, request_hash, state, response, created_at)
SELECT user_id, idempotency_key, tenant_id, analysis_id, request_hash, state, response, created_at
FROM analysed_comment_requests;

DROP TABLE analysed_comment_requests;

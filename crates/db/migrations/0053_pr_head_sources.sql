-- A PR can be reviewed after its head has moved or its fork has been deleted.
CREATE TABLE pr_head_sources (
    tenant_id TEXT NOT NULL,
    pull_request_id INTEGER NOT NULL,
    head_sha TEXT NOT NULL,
    owner TEXT,
    name TEXT,
    available INTEGER NOT NULL CHECK (available IN (0, 1)),
    read_at TEXT NOT NULL,
    CHECK ((owner IS NULL) = (name IS NULL) AND (available = 0 OR owner IS NOT NULL)),
    PRIMARY KEY (tenant_id, pull_request_id, head_sha),
    FOREIGN KEY (pull_request_id, tenant_id) REFERENCES pull_requests(id, tenant_id) ON DELETE CASCADE
) STRICT;

CREATE INDEX pr_head_sources_latest ON pr_head_sources (tenant_id, pull_request_id, read_at DESC, available);

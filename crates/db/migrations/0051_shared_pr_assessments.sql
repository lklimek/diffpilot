-- Each variant is a validated answer for a language and a canonical, repository-only PR prompt.
CREATE TABLE dashboard_shared_pr_assessments (
    publication_id INTEGER PRIMARY KEY AUTOINCREMENT,
    tenant_id TEXT NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
    item_key TEXT NOT NULL,
    family TEXT NOT NULL,
    variant TEXT NOT NULL,
    body TEXT NOT NULL CHECK (json_valid(body)),
    model TEXT NOT NULL,
    judged_at TEXT NOT NULL,
    UNIQUE (tenant_id, item_key, family, variant)
) STRICT;
CREATE INDEX dashboard_shared_pr_retention ON dashboard_shared_pr_assessments(judged_at);

-- A full scan may finish after a later denial on the previously displayed snapshot.
CREATE TABLE dashboard_private_pr_denials (
    generation INTEGER PRIMARY KEY AUTOINCREMENT,
    tenant_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    item_key TEXT NOT NULL,
    UNIQUE (tenant_id, user_id, item_key),
    FOREIGN KEY (tenant_id, user_id) REFERENCES memberships(tenant_id, user_id) ON DELETE CASCADE
) STRICT;

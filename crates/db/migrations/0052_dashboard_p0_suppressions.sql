CREATE TABLE dashboard_p0_suppressions (
    tenant_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    item_key TEXT NOT NULL,
    PRIMARY KEY (tenant_id, user_id, item_key),
    FOREIGN KEY (tenant_id, user_id) REFERENCES memberships(tenant_id, user_id) ON DELETE CASCADE
) STRICT;

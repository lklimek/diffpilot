CREATE TABLE dashboard_p0_suppressions (
    tenant_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    item_identity TEXT NOT NULL CHECK (item_identity GLOB 'github:?*' OR item_identity GLOB 'memcan:?*'),
    PRIMARY KEY (tenant_id, user_id, item_identity),
    FOREIGN KEY (tenant_id, user_id) REFERENCES memberships(tenant_id, user_id) ON DELETE CASCADE
) STRICT;

ALTER TABLE dashboard_p0_suppressions RENAME TO old_p0_suppressions;

CREATE TABLE dashboard_p0_suppressions (
    tenant_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    item_identity TEXT NOT NULL CHECK (item_identity GLOB 'github:?*' OR item_identity GLOB 'memcan:?*'),
    PRIMARY KEY (tenant_id, user_id, item_identity),
    FOREIGN KEY (tenant_id, user_id) REFERENCES memberships(tenant_id, user_id) ON DELETE CASCADE
) STRICT;

-- A MemCan locator contains the immutable task UUID. GitHub locators can be reused.
WITH recorded(tenant_id, user_id, value) AS (
    SELECT * FROM old_p0_suppressions
), identity_schema AS (
    SELECT 1 FROM pragma_table_info('old_p0_suppressions') WHERE name = 'item_identity'
)
INSERT INTO dashboard_p0_suppressions (tenant_id, user_id, item_identity)
SELECT tenant_id, user_id, value FROM recorded WHERE EXISTS (SELECT 1 FROM identity_schema)
UNION
SELECT tenant_id, user_id, 'memcan:' || lower(substr(value, 8)) FROM recorded
WHERE NOT EXISTS (SELECT 1 FROM identity_schema)
  AND value GLOB 'memcan~????????-????-????-????-????????????'
  AND length(unhex(substr(value, 8), '-')) = 16;

DROP TABLE old_p0_suppressions;

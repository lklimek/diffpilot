ALTER TABLE dashboard_private_pr_denials RENAME TO dashboard_membership_denials;

-- One GitHub credential serves every membership of a user. MemCan preferences belong to a membership.
CREATE TABLE dashboard_private_pr_denials (
    generation INTEGER PRIMARY KEY AUTOINCREMENT,
    tenant_id TEXT,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    item_key TEXT NOT NULL,
    CHECK ((tenant_id IS NOT NULL) = (item_key GLOB 'memcan:*')),
    UNIQUE (user_id, item_key, tenant_id),
    FOREIGN KEY (tenant_id, user_id) REFERENCES memberships(tenant_id, user_id) ON DELETE CASCADE
) STRICT;
CREATE UNIQUE INDEX dashboard_credential_denial ON dashboard_private_pr_denials(user_id, item_key)
    WHERE tenant_id IS NULL;

INSERT INTO dashboard_private_pr_denials (generation, tenant_id, user_id, item_key)
SELECT MAX(generation), CASE WHEN item_key GLOB 'memcan:*' THEN tenant_id END AS scope, user_id, item_key
FROM dashboard_membership_denials GROUP BY scope, user_id, item_key;

-- Deleted memberships can leave a watermark above the largest surviving denial.
UPDATE sqlite_sequence SET seq = MAX(seq, COALESCE(
    (SELECT seq FROM sqlite_sequence WHERE name='dashboard_membership_denials'), 0))
WHERE name='dashboard_private_pr_denials';
DROP TABLE dashboard_membership_denials;

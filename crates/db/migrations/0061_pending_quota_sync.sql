-- An ambiguous limit blocks this link until its own gateway status is known.
-- A newer limit or retry supersedes any status read still in flight.
ALTER TABLE llm_credentials ADD COLUMN quota_sync_due TEXT;
ALTER TABLE llm_credentials ADD COLUMN quota_sync_version INTEGER NOT NULL DEFAULT 0;

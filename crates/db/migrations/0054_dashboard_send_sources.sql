ALTER TABLE dashboard_sends ADD COLUMN source_proof TEXT CHECK (source_proof IS NULL OR json_valid(source_proof));

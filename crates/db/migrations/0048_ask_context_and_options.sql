-- Keep the draft attachment and thread preferences with the turn that was submitted.
ALTER TABLE questions ADD COLUMN context TEXT;
ALTER TABLE questions ADD COLUMN options TEXT CHECK (options IS NULL OR json_valid(options));
ALTER TABLE questions ADD COLUMN default_language TEXT CHECK (default_language IN ('en', 'pl', 'ru'));
ALTER TABLE questions ADD COLUMN default_effort TEXT CHECK (default_effort IN ('low', 'medium', 'high'));

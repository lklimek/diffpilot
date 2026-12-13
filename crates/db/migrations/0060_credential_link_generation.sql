-- Token refresh keeps the link generation. A replacement link starts a new quota window.
ALTER TABLE llm_credentials ADD COLUMN link_generation INTEGER NOT NULL DEFAULT 0;
ALTER TABLE jobs ADD COLUMN claimed_link_generation INTEGER NOT NULL DEFAULT 0;

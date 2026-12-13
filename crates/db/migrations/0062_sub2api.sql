-- All existing rows were constrained to chatgpt_plan. Keep link generations and quota holds.
ALTER TABLE llm_credentials DROP COLUMN mode;
ALTER TABLE llm_credentials ADD COLUMN mode TEXT NOT NULL DEFAULT 'chatgpt_plan'
    CHECK (mode IN ('chatgpt_plan', 'sub2api'));

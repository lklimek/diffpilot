-- Past translations may still carry draft, output, or runner diagnostics. Keep typed usage and status.
DELETE FROM job_events WHERE job_id IN (SELECT id FROM jobs WHERE kind = 'translate_comment');

UPDATE llm_credentials AS c SET last_call_message = 'Translation failed.'
WHERE last_call_ok = 0 AND EXISTS (
    SELECT 1 FROM jobs j WHERE j.kind = 'translate_comment' AND j.payer_id = c.user_id
      AND julianday(json_extract(j.result, '$.llm_call.at')) = julianday(c.last_call_at)
      AND json_extract(j.result, '$.llm_call.status.message') = c.last_call_message
);

UPDATE jobs SET spec = json_set(spec, '$.prompt', ''), ready_output = NULL, ready_output_attempt = NULL,
    result = CASE json_extract(result, '$.outcome.outcome')
        WHEN 'succeeded' THEN json_set(result, '$.outcome.output', NULL)
        WHEN 'failed' THEN json_set(result, '$.outcome.message', 'Translation failed.')
        ELSE result END
WHERE kind = 'translate_comment';

UPDATE jobs SET result = json_remove(result, '$.report', '$.assessment', '$.session', '$.skills_commit')
WHERE kind = 'translate_comment' AND result IS NOT NULL;

UPDATE jobs SET result = json_set(result, '$.llm_call.status.message', 'Translation failed.')
WHERE kind = 'translate_comment' AND json_extract(result, '$.llm_call.status.state') = 'not_working';

CREATE INDEX jobs_translation_retention ON jobs(finished_at)
WHERE kind = 'translate_comment' AND state IN ('succeeded','failed','cancelled');

-- Keep the original reservation's complete task list beyond its eight-day retention.
-- Missing or conflicting manifests cannot establish that the job had no task inputs.
WITH manifests AS (
    SELECT tenant_id, user_id, job_id, min(source_proof->'$.todos') AS tasks
    FROM dashboard_sends
    WHERE released_at IS NULL AND job_id IS NOT NULL
    GROUP BY tenant_id, user_id, job_id
    HAVING count(*) = count(CASE WHEN json_type(source_proof, '$.todos') = 'array' THEN 1 END)
       AND count(DISTINCT source_proof->'$.todos') = 1
)
UPDATE dashboard_judgements AS j
SET body = json_set(j.body, '$.todo_sources', json(m.tasks))
FROM manifests AS m
WHERE j.tenant_id = m.tenant_id AND j.user_id = m.user_id AND j.job_id = m.job_id
  AND json_type(j.body, '$.todo_sources') IS NULL
  AND NOT EXISTS (
      SELECT 1 FROM json_each(m.tasks) task
      WHERE CASE WHEN task.type = 'object' THEN
                json_type(task.value, '$.id') IS NOT 'text'
             OR json_type(task.value, '$.change_key') IS NOT 'text'
             OR json_type(task.value, '$.project') IS NOT 'text'
             OR task.value->>'$.project' = ''
             OR json_type(task.value, '$.generation') IS NOT 'integer'
             OR task.value->>'$.generation' < 0
            ELSE TRUE END
  );

-- Older settings edits did not record project denials. Without an intact scan that began
-- after the last edit, there is no baseline from which to trust future denial tracking.
UPDATE dashboard_judgements AS j
SET body = json_set(j.body, '$.todo_sources', NULL)
WHERE j.job_id IS NOT NULL AND json_type(j.body, '$.todo_sources') IS NULL
  AND NOT (j.item_key GLOB '*~pr~*' AND json_type(j.body, '$.pull_identity') IS 'object')
  AND NOT EXISTS (
      SELECT 1 FROM dashboard_refreshes r
      JOIN dashboard_settings s ON s.tenant_id = r.tenant_id AND s.user_id = r.user_id
      WHERE r.id = j.refresh_id AND r.tenant_id = j.tenant_id AND r.user_id = j.user_id
        AND s.include_todos = 1 AND julianday(s.updated_at) < julianday(r.started_at)
  );

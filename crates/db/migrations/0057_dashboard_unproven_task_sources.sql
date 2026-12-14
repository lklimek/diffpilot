-- An earlier task or judgement can contribute to a later scan even after a project is removed.
-- Only a recorded prompt manifest proves which tasks influenced a personal answer.
UPDATE dashboard_judgements
SET body = json_set(body, '$.todo_sources', NULL)
WHERE json_type(body, '$.todo_sources') IS NULL
  AND NOT (item_key GLOB '*~pr~*' AND json_type(body, '$.pull_identity') IS 'object');

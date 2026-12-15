SELECT json_object(
  'status', CASE WHEN (:input ->> '$.observation.serial') = (:input ->> '$.target')
    AND (:input ->> '$.observation.state') = 'device'
    AND json_type(:input, '$.observation.locked') = 'false'
    THEN 'ready' ELSE 'waiting' END,
  'detail', 'Reserved Android session ' || (:input ->> '$.target')
     || ', state ' || coalesce(:input ->> '$.observation.state', 'unknown')
     || ', locked ' || coalesce(:input -> '$.observation.locked', 'unknown')
)

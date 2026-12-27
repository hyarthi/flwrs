-- A cool scene's replicas: where each of its nodes runs, a JSON array of
-- {node_id, instances: […]} (one replica per instance). Empty for a hot
-- scene, which runs whole by its slot map (`hosts`).
ALTER TABLE assignments ADD COLUMN replicas JSON NOT NULL DEFAULT ('[]')
    CHECK (JSON_TYPE(replicas) = 'ARRAY');

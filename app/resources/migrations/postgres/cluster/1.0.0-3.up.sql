-- Where each enabled scene runs, as the assigner (the holder of the
-- `cluster/assigner` lease) decided. One row per scene the assigner knows:
-- `instance_id` names the instance that should run it, or is NULL when no
-- live instance can (`problem` says why). The instance named takes the
-- scene's lease (`scene/<id>`) to run it; the row alone runs nothing.
CREATE TABLE assignments
(
    scene_id    TEXT        PRIMARY KEY,
    instance_id TEXT,
    problem     TEXT,
    assign_time TIMESTAMPTZ NOT NULL DEFAULT now()
);

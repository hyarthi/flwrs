-- A pin that holds: the scene stays unplaced while no instance of its target
-- can run it, rather than running elsewhere meanwhile.
ALTER TABLE scene_pins ADD COLUMN hold BOOLEAN NOT NULL DEFAULT FALSE;

-- Instances' taints as set at run time (the API), replacing their config's
-- `[cluster] taints` until cleared: a JSON array of {key, value, effect}.
CREATE TABLE instance_taints
(
    instance_id TEXT        PRIMARY KEY,
    taints      JSONB       NOT NULL CHECK (jsonb_typeof(taints) = 'array'),
    update_time TIMESTAMPTZ NOT NULL DEFAULT now()
);

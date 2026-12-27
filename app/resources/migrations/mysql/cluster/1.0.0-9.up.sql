-- A pin that holds: the scene stays unplaced while no instance of its target
-- can run it, rather than running elsewhere meanwhile.
ALTER TABLE scene_pins ADD COLUMN hold BOOLEAN NOT NULL DEFAULT FALSE;

-- Instances' taints as set at run time (the API), replacing their config's
-- `[cluster] taints` until cleared: a JSON array of {key, value, effect}.
CREATE TABLE instance_taints
(
    instance_id VARCHAR(255) NOT NULL PRIMARY KEY,
    taints      JSON         NOT NULL CHECK (JSON_TYPE(taints) = 'ARRAY'),
    update_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
) ENGINE = InnoDB;

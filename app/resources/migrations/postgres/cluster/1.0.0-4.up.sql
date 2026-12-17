-- Locations (remote places such as a bucket prefix) that nodes hold
-- exclusively, cluster-wide: one row per node and location, declared by its
-- settings (taken before its scene starts) or asked for by its running
-- plugin (`requested`). A row counts only while `instance_id` holds its
-- scene's lease (`scene/<scene_id>`) at `epoch`, unexpired: an instance that
-- dies or loses the scene leaves rows nobody honours, and the next writer
-- deletes them. Devices and local paths are per instance, never here.
CREATE TABLE reservations
(
    id          BIGSERIAL   PRIMARY KEY,
    scene_id    TEXT        NOT NULL,
    node_id     TEXT        NOT NULL,
    -- The canonical URL (`scheme://host[:port]/segments`).
    location    TEXT        NOT NULL,
    requested   BOOLEAN     NOT NULL,
    instance_id TEXT        NOT NULL,
    epoch       BIGINT      NOT NULL,
    create_time TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX reservations__scene_id_idx ON reservations (scene_id);

-- One row, locked by each writer of `reservations`: overlaps aren't
-- something a unique index can keep out, so writers check one at a time.
CREATE TABLE reservations_lock
(
    id INTEGER PRIMARY KEY CHECK (id = 1)
);
INSERT INTO reservations_lock (id) VALUES (1);

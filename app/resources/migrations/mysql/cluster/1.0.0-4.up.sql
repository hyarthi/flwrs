-- Locations (remote places such as a bucket prefix) that nodes hold
-- exclusively, cluster-wide: one row per node and location, declared by its
-- settings (taken before its scene starts) or asked for by its running
-- plugin (`requested`). A row counts only while `instance_id` holds its
-- scene's lease (`scene/<scene_id>`) at `epoch`, unexpired: an instance that
-- dies or loses the scene leaves rows nobody honours, and the next writer
-- deletes them. Devices and local paths are per instance, never here.
CREATE TABLE reservations
(
    id          BIGINT       NOT NULL AUTO_INCREMENT PRIMARY KEY,
    scene_id    VARCHAR(64)  NOT NULL,
    node_id     VARCHAR(255) NOT NULL,
    -- The canonical URL (`scheme://host[:port]/segments`).
    location    LONGTEXT     NOT NULL,
    requested   BOOLEAN      NOT NULL,
    instance_id VARCHAR(255) NOT NULL,
    epoch       BIGINT       NOT NULL,
    create_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    KEY reservations__scene_id_idx (scene_id)
) ENGINE = InnoDB;

-- One row, locked by each writer of `reservations`: overlaps aren't
-- something a unique index can keep out, so writers check one at a time.
CREATE TABLE reservations_lock
(
    id INT NOT NULL PRIMARY KEY CHECK (id = 1)
) ENGINE = InnoDB;
INSERT INTO reservations_lock (id) VALUES (1);

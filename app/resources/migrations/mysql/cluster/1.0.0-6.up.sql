-- Each scene's last known load (`figures`: a JSON object of its nodes, the
-- events and bytes they emit per second, the CPU cores and memory its
-- plugins use, smoothed), written by the assigner from the status reports.
-- Kept across moves and restarts; a row unchanged for a week is pruned.
CREATE TABLE scene_loads
(
    scene_id    VARCHAR(255) NOT NULL PRIMARY KEY,
    figures     LONGTEXT     NOT NULL CHECK (JSON_TYPE(figures) = 'OBJECT'),
    update_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
) ENGINE = InnoDB;

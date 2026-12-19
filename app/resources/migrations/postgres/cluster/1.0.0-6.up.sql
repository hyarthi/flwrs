-- Each scene's last known load (`figures`: a JSON object of its nodes, the
-- events and bytes they emit per second, the CPU cores and memory its
-- plugins use, smoothed), written by the assigner from the status reports.
-- Kept across moves and restarts; a row unchanged for a week is pruned.
CREATE TABLE scene_loads
(
    scene_id    TEXT        PRIMARY KEY,
    figures     TEXT        NOT NULL CHECK (json_typeof(figures::json) = 'object'),
    update_time TIMESTAMPTZ NOT NULL DEFAULT now()
);

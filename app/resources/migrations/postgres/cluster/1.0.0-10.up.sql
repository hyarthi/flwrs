-- The scene's slot map: the instances running it and the slots each runs,
-- a JSON array of {instance_id, slots: [[from, to], …]} (half-open ranges).
-- A scene without partitioning has one slot, so one host with [[0, 1]].
-- Each host proves it holds its slots by their leases,
-- `scene/<id>/<from>-<to>`.
ALTER TABLE assignments ADD COLUMN hosts JSONB NOT NULL DEFAULT '[]'
    CHECK (jsonb_typeof(hosts) = 'array');

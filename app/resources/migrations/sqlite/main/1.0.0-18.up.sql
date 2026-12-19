-- What moving a scene to another instance of a cluster would lose (JSON:
-- `mobility` lossless / drainable / lossy, `may_rebalance`, the nodes),
-- as its last check found it; NULL outside cluster mode.
ALTER TABLE scene_checks ADD COLUMN mobility TEXT
    CHECK (mobility IS NULL OR (json_valid(mobility) AND json_type(mobility) = 'object'));

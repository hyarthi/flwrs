-- What moving a scene to another instance of a cluster would lose (JSON:
-- `mobility` lossless / drainable / lossy, `may_rebalance`, the nodes),
-- as its last check found it; NULL outside cluster mode.
ALTER TABLE scene_checks ADD COLUMN mobility LONGTEXT
    CHECK (mobility IS NULL OR JSON_TYPE(mobility) = 'OBJECT');

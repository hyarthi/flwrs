-- Where each enabled scene runs, as the assigner (the holder of the
-- `cluster/assigner` lease) decided. One row per scene the assigner knows:
-- `instance_id` names the instance that should run it, or is NULL when no
-- live instance can (`problem` says why). The instance named takes the
-- scene's lease (`scene/<id>`) to run it; the row alone runs nothing.
CREATE TABLE assignments
(
    scene_id    VARCHAR(64)  NOT NULL PRIMARY KEY,
    instance_id VARCHAR(255),
    problem     LONGTEXT,
    assign_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
) ENGINE = InnoDB;

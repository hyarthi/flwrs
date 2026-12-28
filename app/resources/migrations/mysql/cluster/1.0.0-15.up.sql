-- Each scene of an instance's status report, in a row of its own, written
-- only when its figures changed: `status_reports.report` is the rest of the
-- overview, written every time, and says how fresh they all are. Belongs to
-- the incarnation in `status_reports` (its first report replaces them all).
CREATE TABLE scene_reports
(
    instance_id VARCHAR(255) NOT NULL,
    scene_id    VARCHAR(255) NOT NULL,
    report      JSON         NOT NULL CHECK (JSON_TYPE(report) = 'OBJECT'),
    PRIMARY KEY (instance_id, scene_id)
) ENGINE = InnoDB;

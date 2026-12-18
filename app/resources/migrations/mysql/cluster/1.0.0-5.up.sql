-- What each instance runs, as it last reported it (every few seconds): its
-- director's overview (scenes with their state and counters, queue use) as
-- JSON. Read by every instance for the merged status; a row older than a
-- few reports is shown as stale. Not a change: writing it moves no counter.
CREATE TABLE status_reports
(
    instance_id VARCHAR(255) NOT NULL PRIMARY KEY,
    incarnation VARCHAR(64)  NOT NULL,
    report      LONGTEXT     NOT NULL CHECK (JSON_TYPE(report) = 'OBJECT'),
    report_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
) ENGINE = InnoDB;

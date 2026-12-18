-- What each instance runs, as it last reported it (every few seconds): its
-- director's overview (scenes with their state and counters, queue use) as
-- JSON. Read by every instance for the merged status; a row older than a
-- few reports is shown as stale. Not a change: writing it moves no counter.
CREATE TABLE status_reports
(
    instance_id TEXT        PRIMARY KEY,
    incarnation TEXT        NOT NULL,
    report      TEXT        NOT NULL CHECK (json_typeof(report::json) = 'object'),
    report_time TIMESTAMPTZ NOT NULL DEFAULT now()
);

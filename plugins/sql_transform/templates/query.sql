-- One statement per event. :name is the event's field (dot paths too:
-- :reading.value), :@event_id / :@trace_id / :@create_time its metadata.
SELECT name, site, threshold
FROM devices
WHERE id = :device

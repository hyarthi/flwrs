-- Until when an instance's leases are held: each heartbeat moves it to
-- now + the lease ttl. A lease is held while its owner's row is that
-- incarnation's, not left, and not past this time (no per-lease renewals).
ALTER TABLE instances ADD COLUMN expire_time DATETIME(6) NOT NULL DEFAULT '1970-01-01 00:00:01';

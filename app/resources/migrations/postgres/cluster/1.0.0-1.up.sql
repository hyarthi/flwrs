-- The cluster database (cluster mode only: `[cluster] enabled`), its own
-- chain beside the main database's, so a single-server deployment never
-- gets these tables. Cluster data lives only here, keyed by instance, scene
-- or node id; the main database's tables stay as they are.

-- The cluster's members: one row per instance id, rewritten when an instance
-- joins (a new incarnation per start) and refreshed by its heartbeats.
CREATE TABLE instances
(
    id             TEXT        PRIMARY KEY,
    -- A fresh id per start, so a restarted instance never acts on what its
    -- previous run held.
    incarnation    TEXT        NOT NULL,
    "state"        TEXT        NOT NULL CHECK ("state" IN ('joining', 'active', 'draining', 'left')),
    -- How other instances and remote plugins reach it.
    addresses      TEXT        NOT NULL DEFAULT '{}' CHECK (json_typeof(addresses::json) = 'object'),
    labels         TEXT        NOT NULL DEFAULT '{}' CHECK (json_typeof(labels::json) = 'object'),
    -- What it detected about itself and its build (arch, OS, cores, memory,
    -- flavour, version, features).
    capabilities   TEXT        NOT NULL DEFAULT '{}' CHECK (json_typeof(capabilities::json) = 'object'),
    join_time      TIMESTAMPTZ NOT NULL DEFAULT now(),
    heartbeat_time TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX instances__heartbeat_time_idx ON instances (heartbeat_time);

-- Leases: one row per resource (`cluster/assigner`, later scenes and nodes).
-- `owner` NULL = free. The epoch goes up whenever the owner changes (a
-- fencing token: work done under an older epoch is refused). Times are the
-- database's, never an instance's clock.
CREATE TABLE leases
(
    resource          TEXT        PRIMARY KEY,
    owner             TEXT,
    owner_incarnation TEXT,
    epoch             BIGINT      NOT NULL DEFAULT 0,
    acquire_time      TIMESTAMPTZ,
    expire_time       TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- One row: goes up with every change other instances should notice
-- (membership, lease owners). Gossip says "it's N now"; the backup check
-- reads this row.
CREATE TABLE changes
(
    id      INTEGER PRIMARY KEY CHECK (id = 1),
    version BIGINT  NOT NULL
);
INSERT INTO changes (id, version) VALUES (1, 0);

-- Problems instances report about themselves (waiting on a duplicate id,
-- the database unreachable, a lease lost, …): one open row per instance and
-- kind (`resolve_time` NULL), counted while it lasts.
CREATE TABLE issues
(
    id           BIGINT      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    instance_id  TEXT        NOT NULL,
    incarnation  TEXT        NOT NULL,
    kind         TEXT        NOT NULL,
    message      TEXT        NOT NULL,
    first_time   TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_time    TIMESTAMPTZ NOT NULL DEFAULT now(),
    "count"      BIGINT      NOT NULL DEFAULT 1,
    resolve_time TIMESTAMPTZ
);
CREATE INDEX issues__instance_id_kind_idx ON issues (instance_id, kind);
CREATE INDEX issues__last_time_idx ON issues (last_time);

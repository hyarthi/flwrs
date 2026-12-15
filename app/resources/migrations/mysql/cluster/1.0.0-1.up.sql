-- The cluster database (cluster mode only: `[cluster] enabled`), its own
-- chain beside the main database's, so a single-server deployment never
-- gets these tables. Cluster data lives only here, keyed by instance, scene
-- or node id; the main database's tables stay as they are.

-- The cluster's members: one row per instance id, rewritten when an instance
-- joins (a new incarnation per start) and refreshed by its heartbeats.
CREATE TABLE instances
(
    id             VARCHAR(255) NOT NULL PRIMARY KEY,
    -- A fresh id per start, so a restarted instance never acts on what its
    -- previous run held.
    incarnation    VARCHAR(64)  NOT NULL,
    "state"        VARCHAR(16)  NOT NULL CHECK ("state" IN ('joining', 'active', 'draining', 'left')),
    -- How other instances and remote plugins reach it.
    addresses      LONGTEXT     NOT NULL DEFAULT ('{}') CHECK (JSON_TYPE(addresses) = 'OBJECT'),
    labels         LONGTEXT     NOT NULL DEFAULT ('{}') CHECK (JSON_TYPE(labels) = 'OBJECT'),
    -- What it detected about itself and its build (arch, OS, cores, memory,
    -- flavour, version, features).
    capabilities   LONGTEXT     NOT NULL DEFAULT ('{}') CHECK (JSON_TYPE(capabilities) = 'OBJECT'),
    join_time      DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    heartbeat_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    KEY instances__heartbeat_time_idx (heartbeat_time)
) ENGINE = InnoDB;

-- Leases: one row per resource (`cluster/assigner`, later scenes and nodes).
-- `owner` NULL = free. The epoch goes up whenever the owner changes (a
-- fencing token: work done under an older epoch is refused). Times are the
-- database's, never an instance's clock.
CREATE TABLE leases
(
    resource          VARCHAR(255) NOT NULL PRIMARY KEY,
    owner             VARCHAR(255),
    owner_incarnation VARCHAR(64),
    epoch             BIGINT       NOT NULL DEFAULT 0,
    acquire_time      DATETIME(6),
    expire_time       DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
) ENGINE = InnoDB;

-- One row: goes up with every change other instances should notice
-- (membership, lease owners). Gossip says "it's N now"; the backup check
-- reads this row.
CREATE TABLE changes
(
    id      INT    NOT NULL PRIMARY KEY CHECK (id = 1),
    version BIGINT NOT NULL
) ENGINE = InnoDB;
INSERT INTO changes (id, version) VALUES (1, 0);

-- Problems instances report about themselves (waiting on a duplicate id,
-- the database unreachable, a lease lost, …): one open row per instance and
-- kind (`resolve_time` NULL), counted while it lasts.
CREATE TABLE issues
(
    id           BIGINT       NOT NULL AUTO_INCREMENT PRIMARY KEY,
    instance_id  VARCHAR(255) NOT NULL,
    incarnation  VARCHAR(64)  NOT NULL,
    kind         VARCHAR(64)  NOT NULL,
    message      LONGTEXT     NOT NULL,
    first_time   DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    last_time    DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    "count"      BIGINT       NOT NULL DEFAULT 1,
    resolve_time DATETIME(6),
    KEY issues__instance_id_kind_idx (instance_id, kind),
    KEY issues__last_time_idx (last_time)
) ENGINE = InnoDB;

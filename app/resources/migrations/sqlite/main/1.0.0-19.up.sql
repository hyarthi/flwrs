-- The ledger of node queues kept in a message broker (NATS, Kafka): the
-- broker holds the events, the ledger what goes with them. `queue_ledger_queues`:
-- each broker queue (store, its stream / topic, scene, node, kind, owner);
-- `queue_ledger_parts`: per queue and part (a durable queue's 0, a keyed
-- partition, a Kafka partition) the fence epoch, the broker's last seq when
-- it was raised (`mark`) and the committed offset; `queue_ledger_acks`:
-- offsets acknowledged past the committed one (Kafka can't delete single
-- messages); `queue_ledger_readers`: broadcast readers' places.
CREATE TABLE queue_ledger_queues
(
    store       TEXT NOT NULL,
    queue_key   TEXT NOT NULL,
    scene_id    TEXT  NOT NULL,
    node_id     TEXT  NOT NULL,
    kind        TEXT  NOT NULL CHECK (kind IN ('durable', 'fence', 'pull', 'pull-shared', 'pull-keyed', 'pull-broadcast')),
    owner       TEXT,
    create_time DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (store, queue_key)
);

CREATE TABLE queue_ledger_parts
(
    store     TEXT NOT NULL,
    queue_key TEXT NOT NULL,
    part      INTEGER      NOT NULL,
    epoch     INTEGER      NOT NULL DEFAULT 0,
    mark      INTEGER      NOT NULL DEFAULT -1,
    committed INTEGER      NOT NULL DEFAULT 0,
    PRIMARY KEY (store, queue_key, part)
);

CREATE TABLE queue_ledger_acks
(
    store     TEXT NOT NULL,
    queue_key TEXT NOT NULL,
    part      INTEGER      NOT NULL,
    seq       INTEGER      NOT NULL,
    PRIMARY KEY (store, queue_key, part, seq)
);

CREATE TABLE queue_ledger_readers
(
    store       TEXT NOT NULL,
    queue_key   TEXT NOT NULL,
    reader      TEXT NOT NULL,
    place       INTEGER      NOT NULL,
    update_time DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (store, queue_key, reader)
);

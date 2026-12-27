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
    store       VARCHAR(128) NOT NULL,
    queue_key   VARCHAR(255) NOT NULL,
    scene_id    VARCHAR(64)  NOT NULL,
    node_id     VARCHAR(64)  NOT NULL,
    kind        VARCHAR(16)  NOT NULL CHECK (kind IN ('durable', 'fence', 'pull', 'pull-shared', 'pull-keyed', 'pull-broadcast')),
    owner       VARCHAR(255),
    create_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    PRIMARY KEY (store, queue_key)
) ENGINE = InnoDB;

CREATE TABLE queue_ledger_parts
(
    store     VARCHAR(128) NOT NULL,
    queue_key VARCHAR(255) NOT NULL,
    part      BIGINT       NOT NULL,
    epoch     BIGINT       NOT NULL DEFAULT 0,
    mark      BIGINT       NOT NULL DEFAULT -1,
    committed BIGINT       NOT NULL DEFAULT 0,
    PRIMARY KEY (store, queue_key, part)
) ENGINE = InnoDB;

CREATE TABLE queue_ledger_acks
(
    store     VARCHAR(128) NOT NULL,
    queue_key VARCHAR(255) NOT NULL,
    part      BIGINT       NOT NULL,
    seq       BIGINT       NOT NULL,
    PRIMARY KEY (store, queue_key, part, seq)
) ENGINE = InnoDB;

CREATE TABLE queue_ledger_readers
(
    store       VARCHAR(128) NOT NULL,
    queue_key   VARCHAR(255) NOT NULL,
    reader      VARCHAR(255) NOT NULL,
    place       BIGINT       NOT NULL,
    update_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    PRIMARY KEY (store, queue_key, reader)
) ENGINE = InnoDB;

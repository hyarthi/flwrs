-- An operator's moves, until the assigner has carried them out (one per
-- scene, the latest). `target`: {"instance": id} or {"requires": {…}} (any
-- instance meeting it).
CREATE TABLE move_orders
(
    scene_id   VARCHAR(64) NOT NULL PRIMARY KEY,
    order_id   VARCHAR(64) NOT NULL,
    target     LONGTEXT    NOT NULL CHECK (JSON_TYPE(target) = 'OBJECT'),
    order_time DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
) ENGINE = InnoDB;

-- Where an operator wants a scene kept (the same targets): it runs elsewhere
-- only while no instance of the target can run it.
CREATE TABLE scene_pins
(
    scene_id VARCHAR(64) NOT NULL PRIMARY KEY,
    target   LONGTEXT    NOT NULL CHECK (JSON_TYPE(target) = 'OBJECT'),
    pin_time DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
) ENGINE = InnoDB;

-- An out-of-band rebalancing pass asked for and not made yet (one row).
CREATE TABLE rebalance_orders
(
    id         INTEGER     NOT NULL PRIMARY KEY CHECK (id = 1),
    order_id   VARCHAR(64) NOT NULL,
    order_time DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
) ENGINE = InnoDB;

-- An operator's moves, until the assigner has carried them out (one per
-- scene, the latest). `target`: {"instance": id} or {"requires": {…}} (any
-- instance meeting it).
CREATE TABLE move_orders
(
    scene_id   TEXT        PRIMARY KEY,
    order_id   TEXT        NOT NULL,
    target     TEXT        NOT NULL CHECK (json_typeof(target::json) = 'object'),
    order_time TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Where an operator wants a scene kept (the same targets): it runs elsewhere
-- only while no instance of the target can run it.
CREATE TABLE scene_pins
(
    scene_id TEXT        PRIMARY KEY,
    target   TEXT        NOT NULL CHECK (json_typeof(target::json) = 'object'),
    pin_time TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- An out-of-band rebalancing pass asked for and not made yet (one row).
CREATE TABLE rebalance_orders
(
    id         INTEGER     PRIMARY KEY CHECK (id = 1),
    order_id   TEXT        NOT NULL,
    order_time TIMESTAMPTZ NOT NULL DEFAULT now()
);

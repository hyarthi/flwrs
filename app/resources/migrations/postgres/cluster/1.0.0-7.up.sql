-- Rebalancing. An assignment made to even the load out says so (`cause`
-- 'rebalance'), and whether its owner may abandon it (`abandonable`: the
-- scene drains first, and losing what didn't drain in time isn't allowed).
ALTER TABLE assignments ADD COLUMN cause TEXT;
ALTER TABLE assignments ADD COLUMN abandonable BOOLEAN NOT NULL DEFAULT FALSE;

-- A move its owner gave up (its drain ran out of time): the instance keeps
-- running the scene at its lease's epoch, and the assigner puts the
-- assignment back. Written by the owner, cleared by the assigner.
CREATE TABLE move_abandons
(
    scene_id     TEXT        PRIMARY KEY,
    instance_id  TEXT        NOT NULL,
    epoch        BIGINT      NOT NULL,
    abandon_time TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- The rebalancer's state as the assigner last wrote it (one row): the
-- imbalance, the moves it plans or suggests, the recent moves.
CREATE TABLE rebalance_state
(
    id          INTEGER     PRIMARY KEY CHECK (id = 1),
    state       TEXT        NOT NULL CHECK (json_typeof(state::json) = 'object'),
    update_time TIMESTAMPTZ NOT NULL DEFAULT now()
);

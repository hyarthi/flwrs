-- Probes uploaded through the API: programs that report what a machine
-- offers (libraries, accelerators, devices, labels). Kept in the database,
-- so every server sharing it runs the same ones (those for its OS and
-- architecture).
CREATE TABLE probes
(
    "name"      TEXT        PRIMARY KEY,
    os          TEXT,
    arch        TEXT,
    content     BYTEA       NOT NULL,
    sha256      TEXT        NOT NULL,
    "size"      BIGINT      NOT NULL CHECK ("size" >= 0),
    create_time TIMESTAMPTZ NOT NULL DEFAULT now(),
    update_time TIMESTAMPTZ NOT NULL DEFAULT now()
);

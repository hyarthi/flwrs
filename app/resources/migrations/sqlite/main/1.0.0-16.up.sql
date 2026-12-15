-- Probes uploaded through the API: programs that report what a machine
-- offers (libraries, accelerators, devices, labels). Kept in the database,
-- so every server sharing it runs the same ones (those for its OS and
-- architecture).
CREATE TABLE IF NOT EXISTS probes
(
    "name"      TEXT     NOT NULL PRIMARY KEY,
    os          TEXT,
    arch        TEXT,
    content     BLOB     NOT NULL,
    sha256      TEXT     NOT NULL,
    "size"      INTEGER  NOT NULL CHECK ("size" >= 0),
    create_time DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    update_time DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
);

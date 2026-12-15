-- Probes uploaded through the API: programs that report what a machine
-- offers (libraries, accelerators, devices, labels). Kept in the database,
-- so every server sharing it runs the same ones (those for its OS and
-- architecture).
CREATE TABLE probes
(
    "name"      VARCHAR(255) NOT NULL PRIMARY KEY,
    os          VARCHAR(32),
    arch        VARCHAR(32),
    content     LONGBLOB     NOT NULL,
    sha256      VARCHAR(64)  NOT NULL,
    "size"      BIGINT       NOT NULL CHECK ("size" >= 0),
    create_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    update_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
) ENGINE = InnoDB;

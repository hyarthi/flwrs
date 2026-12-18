CREATE TABLE IF NOT EXISTS migrations
(
    id            BIGINT       NOT NULL AUTO_INCREMENT PRIMARY KEY,
    version_major BIGINT       NOT NULL,
    version_minor BIGINT       NOT NULL,
    version_patch BIGINT       NOT NULL,
    build_number  BIGINT       NOT NULL,
    file_name     VARCHAR(255) NOT NULL,
    file_hash     VARCHAR(255) NOT NULL,
    start_time    DATETIME(6)  NOT NULL,
    finish_time   DATETIME(6)  NULL,
    state         BIGINT       NOT NULL, -- ENUM
    breaking      BIGINT       NOT NULL DEFAULT 0, -- 1: raises the schema's compatibility floor
    UNIQUE KEY migrations__uniq_idx (version_major, version_minor, version_patch, build_number),
    KEY migrations__file_name_idx (file_name),
    KEY migrations__state_idx (state)
) ENGINE = InnoDB;

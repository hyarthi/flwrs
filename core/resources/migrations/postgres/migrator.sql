CREATE TABLE IF NOT EXISTS migrations
(
    id            BIGINT      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    version_major BIGINT      NOT NULL,
    version_minor BIGINT      NOT NULL,
    version_patch BIGINT      NOT NULL,
    build_number  BIGINT      NOT NULL,
    file_name     TEXT        NOT NULL,
    file_hash     TEXT        NOT NULL,
    start_time    TIMESTAMPTZ NOT NULL,
    finish_time   TIMESTAMPTZ NULL,
    state         BIGINT      NOT NULL, -- ENUM
    breaking      BIGINT      NOT NULL DEFAULT 0 -- 1: raises the schema's compatibility floor
);

-- Tables made before the column existed.
ALTER TABLE migrations ADD COLUMN IF NOT EXISTS breaking BIGINT NOT NULL DEFAULT 0;

CREATE UNIQUE INDEX IF NOT EXISTS migrations__uniq_idx ON migrations (version_major, version_minor, version_patch, build_number);
CREATE INDEX IF NOT EXISTS migrations__file_name_idx ON migrations (file_name);
CREATE INDEX IF NOT EXISTS migrations__state_idx ON migrations (state);

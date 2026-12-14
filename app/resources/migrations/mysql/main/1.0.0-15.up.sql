-- The main database on MySQL / MariaDB, as the SQLite chain has it at
-- 1.0.0-15 (one script: there's no older MySQL schema to upgrade). Same
-- tables, columns and rules; integers are BIGINT, times DATETIME(6) in UTC,
-- names VARCHAR (indexed text has a length in MySQL), and JSON is kept as
-- the text the server wrote (checked to parse), as in SQLite. Connections
-- run with ANSI_QUOTES, so "name" quotes a name. The database is utf8mb4
-- with binary collation (text compares as in SQLite and Postgres).

CREATE TABLE scenes
(
    id          VARCHAR(255) NOT NULL PRIMARY KEY,
    "name"      VARCHAR(512) NOT NULL,
    enabled     BOOLEAN      NOT NULL DEFAULT FALSE,
    max_hops    BIGINT       CHECK (max_hops IS NULL OR max_hops BETWEEN 1 AND 10000),
    defaults    LONGTEXT     NOT NULL DEFAULT ('{}') CHECK (JSON_TYPE(defaults) = 'OBJECT'),
    "groups"    LONGTEXT     NOT NULL DEFAULT ('[]') CHECK (JSON_TYPE("groups") = 'ARRAY'),
    revision    BIGINT       NOT NULL DEFAULT 0,
    create_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    update_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    KEY scenes__name_idx ("name"),
    KEY scenes__create_time_idx (create_time),
    KEY scenes__update_time_idx (update_time),
    KEY scenes__enabled_idx (enabled)
) ENGINE = InnoDB;

CREATE TABLE plugins
(
    id                 VARCHAR(255) NOT NULL PRIMARY KEY,
    "name"             VARCHAR(512) NOT NULL,
    "version"          VARCHAR(255) NOT NULL,
    "type"             VARCHAR(16)  NOT NULL CHECK ("type" IN ('SOURCE', 'SINK', 'TRANSFORM')),
    description        LONGTEXT,
    manifest           LONGTEXT     NOT NULL CHECK (JSON_TYPE(manifest) = 'OBJECT'),
    launch_args_schema LONGTEXT     CHECK (launch_args_schema IS NULL OR JSON_VALID(launch_args_schema)),
    in_schema          LONGTEXT     CHECK (in_schema IS NULL OR JSON_VALID(in_schema)),
    out_schema         LONGTEXT     CHECK (out_schema IS NULL OR JSON_VALID(out_schema)),
    install_path       LONGTEXT     NOT NULL,
    archive_sha256     VARCHAR(255) NOT NULL,
    create_time        DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    update_time        DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    UNIQUE KEY plugins__id_type_idx (id, "type"),
    KEY plugins__name_idx ("name"),
    KEY plugins__type_idx ("type"),
    KEY plugins__create_time_idx (create_time),
    KEY plugins__update_time_idx (update_time)
) ENGINE = InnoDB;

-- Nodes name their plugin without a foreign key: an imported scene may name
-- plugins this server doesn't have.
CREATE TABLE scene_nodes
(
    id             VARCHAR(255) NOT NULL PRIMARY KEY,
    "name"         VARCHAR(512),
    scene_id       VARCHAR(255) NOT NULL,
    "type"         VARCHAR(16)  NOT NULL CHECK ("type" IN ('SOURCE', 'SINK', 'TRANSFORM')),
    plugin_id      VARCHAR(255) NOT NULL,
    plugin_version VARCHAR(255),
    config         LONGTEXT     NOT NULL DEFAULT ('{}') CHECK (JSON_TYPE(config) = 'OBJECT'),
    ui             LONGTEXT     CHECK (ui IS NULL OR JSON_TYPE(ui) = 'OBJECT'),
    create_time    DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    update_time    DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    UNIQUE KEY scene_nodes__scene_id_idx (scene_id, id),
    KEY scene_nodes__name_idx ("name"),
    KEY scene_nodes__type_idx ("type"),
    KEY scene_nodes__plugin_id_idx (plugin_id, "type"),
    KEY scene_nodes__create_time_idx (create_time),
    KEY scene_nodes__update_time_idx (update_time),
    CONSTRAINT scene_nodes__scene_fk FOREIGN KEY (scene_id) REFERENCES scenes (id) ON DELETE CASCADE
) ENGINE = InnoDB;

CREATE TABLE scene_edges
(
    id             VARCHAR(255) NOT NULL PRIMARY KEY,
    "name"         VARCHAR(512),
    scene_id       VARCHAR(255) NOT NULL,
    source_node_id VARCHAR(255) NOT NULL,
    target_node_id VARCHAR(255) NOT NULL,
    -- NULL: pass events through as-is.
    mapping        LONGTEXT     CHECK (mapping IS NULL OR JSON_TYPE(mapping) = 'OBJECT'),
    ui             LONGTEXT     CHECK (ui IS NULL OR JSON_TYPE(ui) = 'OBJECT'),
    create_time    DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    update_time    DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    UNIQUE KEY scene_edges__direction_idx (scene_id, source_node_id, target_node_id),
    KEY scene_edges__target_node_idx (scene_id, target_node_id),
    KEY scene_edges__name_idx ("name"),
    KEY scene_edges__create_time_idx (create_time),
    KEY scene_edges__update_time_idx (update_time),
    CONSTRAINT scene_edges__scene_fk FOREIGN KEY (scene_id) REFERENCES scenes (id) ON DELETE CASCADE,
    CONSTRAINT scene_edges__source_fk FOREIGN KEY (scene_id, source_node_id)
        REFERENCES scene_nodes (scene_id, id) ON DELETE CASCADE,
    CONSTRAINT scene_edges__target_fk FOREIGN KEY (scene_id, target_node_id)
        REFERENCES scene_nodes (scene_id, id) ON DELETE CASCADE
) ENGINE = InnoDB;

CREATE TABLE scene_node_uploads
(
    node_id     VARCHAR(255) NOT NULL,
    "name"      VARCHAR(512) NOT NULL,
    -- Lowercase hex SHA-256 of the content.
    sha256      CHAR(64)     NOT NULL CHECK (CHAR_LENGTH(sha256) = 64),
    "size"      BIGINT       NOT NULL CHECK ("size" >= 0),
    create_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    PRIMARY KEY (node_id, "name"),
    KEY scene_node_uploads__file_idx ("name", sha256),
    CONSTRAINT scene_node_uploads__node_fk FOREIGN KEY (node_id) REFERENCES scene_nodes (id) ON DELETE CASCADE
) ENGINE = InnoDB;

CREATE TABLE scene_drafts
(
    scene_id        VARCHAR(255) NOT NULL PRIMARY KEY,
    -- The live revision the draft is based on (or was last rebased onto).
    base_revision   BIGINT       NOT NULL,
    "name"          VARCHAR(512) NOT NULL,
    max_hops        BIGINT       CHECK (max_hops IS NULL OR max_hops BETWEEN 1 AND 10000),
    defaults        LONGTEXT     NOT NULL DEFAULT ('{}') CHECK (JSON_TYPE(defaults) = 'OBJECT'),
    "groups"        LONGTEXT     NOT NULL DEFAULT ('[]') CHECK (JSON_TYPE("groups") = 'ARRAY'),
    -- Hash of the live settings at the base (to tell who changed what).
    base_hash       VARCHAR(255) NOT NULL,
    -- Set by a rebase when the draft and live both changed the settings.
    conflict        VARCHAR(32)  CHECK (conflict IS NULL OR conflict = 'changed_both'),
    history_at      BIGINT       NOT NULL DEFAULT 0,
    -- A submit its pre-flight check held back.
    submit_state    VARCHAR(16)  CHECK (submit_state IN ('WAITING', 'FAILED')),
    submit_problems LONGTEXT     CHECK (submit_problems IS NULL OR JSON_TYPE(submit_problems) = 'ARRAY'),
    submit_message  LONGTEXT,
    submit_time     DATETIME(6),
    submit_id       VARCHAR(255),
    create_time     DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    update_time     DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    CONSTRAINT scene_drafts__scene_fk FOREIGN KEY (scene_id) REFERENCES scenes (id) ON DELETE CASCADE
) ENGINE = InnoDB;

CREATE TABLE scene_draft_nodes
(
    id             VARCHAR(255) NOT NULL PRIMARY KEY,
    "name"         VARCHAR(512),
    scene_id       VARCHAR(255) NOT NULL,
    "type"         VARCHAR(16)  NOT NULL CHECK ("type" IN ('SOURCE', 'SINK', 'TRANSFORM')),
    plugin_id      VARCHAR(255) NOT NULL,
    plugin_version VARCHAR(255),
    config         LONGTEXT     NOT NULL DEFAULT ('{}') CHECK (JSON_TYPE(config) = 'OBJECT'),
    ui             LONGTEXT     CHECK (ui IS NULL OR JSON_TYPE(ui) = 'OBJECT'),
    create_time    DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    update_time    DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    base_hash      VARCHAR(255),
    removed        BOOLEAN      NOT NULL DEFAULT FALSE,
    conflict       VARCHAR(32)  CHECK (conflict IS NULL OR conflict IN ('changed_both', 'removed_live', 'changed_live')),
    UNIQUE KEY scene_draft_nodes__scene_id_idx (scene_id, id),
    CONSTRAINT scene_draft_nodes__draft_fk FOREIGN KEY (scene_id) REFERENCES scene_drafts (scene_id) ON DELETE CASCADE
) ENGINE = InnoDB;

-- Edges are unique per direction among rows not removed: MySQL has no
-- partial indexes, so a generated column is NULL for tombstones (NULLs
-- don't clash in a unique index).
CREATE TABLE scene_draft_edges
(
    id             VARCHAR(255) NOT NULL PRIMARY KEY,
    "name"         VARCHAR(512),
    scene_id       VARCHAR(255) NOT NULL,
    source_node_id VARCHAR(255) NOT NULL,
    target_node_id VARCHAR(255) NOT NULL,
    mapping        LONGTEXT     CHECK (mapping IS NULL OR JSON_TYPE(mapping) = 'OBJECT'),
    ui             LONGTEXT     CHECK (ui IS NULL OR JSON_TYPE(ui) = 'OBJECT'),
    create_time    DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    update_time    DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    base_hash      VARCHAR(255),
    removed        BOOLEAN      NOT NULL DEFAULT FALSE,
    conflict       VARCHAR(32)  CHECK (conflict IS NULL OR conflict IN ('changed_both', 'removed_live', 'changed_live')),
    present        TINYINT      AS (IF(removed, NULL, 1)) STORED,
    UNIQUE KEY scene_draft_edges__direction_idx (scene_id, source_node_id, target_node_id, present),
    KEY scene_draft_edges__target_node_idx (scene_id, target_node_id),
    CONSTRAINT scene_draft_edges__source_fk FOREIGN KEY (scene_id, source_node_id)
        REFERENCES scene_draft_nodes (scene_id, id) ON DELETE CASCADE,
    CONSTRAINT scene_draft_edges__target_fk FOREIGN KEY (scene_id, target_node_id)
        REFERENCES scene_draft_nodes (scene_id, id) ON DELETE CASCADE
) ENGINE = InnoDB;

CREATE TABLE scene_draft_node_uploads
(
    node_id     VARCHAR(255) NOT NULL,
    "name"      VARCHAR(512) NOT NULL,
    sha256      CHAR(64)     NOT NULL CHECK (CHAR_LENGTH(sha256) = 64),
    "size"      BIGINT       NOT NULL CHECK ("size" >= 0),
    create_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    PRIMARY KEY (node_id, "name"),
    KEY scene_draft_node_uploads__file_idx ("name", sha256),
    CONSTRAINT scene_draft_node_uploads__node_fk FOREIGN KEY (node_id)
        REFERENCES scene_draft_nodes (id) ON DELETE CASCADE
) ENGINE = InnoDB;

CREATE TABLE scene_draft_history
(
    scene_id    VARCHAR(255) NOT NULL,
    seq         BIGINT       NOT NULL,
    -- What the change that led here was (e.g. "Add Ticker").
    label       LONGTEXT     NOT NULL,
    -- Requests sent with the same undo group make one step.
    undo_group  VARCHAR(255),
    snapshot    LONGTEXT     NOT NULL CHECK (JSON_VALID(snapshot)),
    "size"      BIGINT       NOT NULL,
    create_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    PRIMARY KEY (scene_id, seq),
    CONSTRAINT scene_draft_history__draft_fk FOREIGN KEY (scene_id)
        REFERENCES scene_drafts (scene_id) ON DELETE CASCADE
) ENGINE = InnoDB;

CREATE TABLE scene_draft_history_uploads
(
    scene_id VARCHAR(255) NOT NULL,
    seq      BIGINT       NOT NULL,
    "name"   VARCHAR(512) NOT NULL,
    sha256   CHAR(64)     NOT NULL,
    KEY scene_draft_history_uploads__entry_idx (scene_id, seq),
    CONSTRAINT scene_draft_history_uploads__entry_fk FOREIGN KEY (scene_id, seq)
        REFERENCES scene_draft_history (scene_id, seq) ON DELETE CASCADE
) ENGINE = InnoDB;

CREATE TABLE scene_node_configure_warnings
(
    node_id  VARCHAR(255) NOT NULL,
    args_key VARCHAR(255) NOT NULL,
    warnings LONGTEXT     NOT NULL CHECK (JSON_TYPE(warnings) = 'ARRAY'),
    errors   LONGTEXT     NOT NULL DEFAULT ('[]') CHECK (JSON_TYPE(errors) = 'ARRAY'),
    run_time DATETIME(6)  NOT NULL,
    PRIMARY KEY (node_id, args_key)
) ENGINE = InnoDB;

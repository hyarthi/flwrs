-- The main database on Postgres, as the SQLite chain has it at 1.0.0-15
-- (one script: there's no older Postgres schema to upgrade). Same tables,
-- columns and rules; integers are BIGINT, times TIMESTAMPTZ, and JSON is
-- kept as the text the server wrote (checked to parse), as in SQLite.

CREATE TABLE scenes
(
    id          TEXT        PRIMARY KEY,
    "name"      TEXT        NOT NULL,
    enabled     BOOLEAN     NOT NULL DEFAULT FALSE,
    max_hops    BIGINT      CHECK (max_hops IS NULL OR max_hops BETWEEN 1 AND 10000),
    defaults    TEXT        NOT NULL DEFAULT '{}' CHECK (json_typeof(defaults::json) = 'object'),
    "groups"    TEXT        NOT NULL DEFAULT '[]' CHECK (json_typeof("groups"::json) = 'array'),
    revision    BIGINT      NOT NULL DEFAULT 0,
    create_time TIMESTAMPTZ NOT NULL DEFAULT now(),
    update_time TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX scenes__name_idx ON scenes ("name");
CREATE INDEX scenes__create_time_idx ON scenes (create_time);
CREATE INDEX scenes__update_time_idx ON scenes (update_time);
CREATE INDEX scenes__enabled_idx ON scenes (enabled);

CREATE TABLE plugins
(
    id                 TEXT        PRIMARY KEY,
    "name"             TEXT        NOT NULL,
    "version"          TEXT        NOT NULL,
    "type"             TEXT        NOT NULL CHECK ("type" IN ('SOURCE', 'SINK', 'TRANSFORM')),
    description        TEXT,
    manifest           TEXT        NOT NULL CHECK (json_typeof(manifest::json) = 'object'),
    launch_args_schema TEXT        CHECK (launch_args_schema IS NULL OR launch_args_schema::json IS NOT NULL),
    in_schema          TEXT        CHECK (in_schema IS NULL OR in_schema::json IS NOT NULL),
    out_schema         TEXT        CHECK (out_schema IS NULL OR out_schema::json IS NOT NULL),
    install_path       TEXT        NOT NULL,
    archive_sha256     TEXT        NOT NULL,
    create_time        TIMESTAMPTZ NOT NULL DEFAULT now(),
    update_time        TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (id, "type")
);
CREATE INDEX plugins__name_idx ON plugins ("name");
CREATE INDEX plugins__type_idx ON plugins ("type");
CREATE INDEX plugins__create_time_idx ON plugins (create_time);
CREATE INDEX plugins__update_time_idx ON plugins (update_time);

-- Nodes name their plugin without a foreign key: an imported scene may name
-- plugins this server doesn't have.
CREATE TABLE scene_nodes
(
    id             TEXT        PRIMARY KEY,
    "name"         TEXT,
    scene_id       TEXT        NOT NULL REFERENCES scenes (id) ON DELETE CASCADE,
    "type"         TEXT        NOT NULL CHECK ("type" IN ('SOURCE', 'SINK', 'TRANSFORM')),
    plugin_id      TEXT        NOT NULL,
    plugin_version TEXT,
    config         TEXT        NOT NULL DEFAULT '{}' CHECK (json_typeof(config::json) = 'object'),
    ui             TEXT        CHECK (ui IS NULL OR json_typeof(ui::json) = 'object'),
    create_time    TIMESTAMPTZ NOT NULL DEFAULT now(),
    update_time    TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (scene_id, id)
);
CREATE INDEX scene_nodes__scene_idx ON scene_nodes (scene_id);
CREATE INDEX scene_nodes__name_idx ON scene_nodes ("name");
CREATE INDEX scene_nodes__type_idx ON scene_nodes ("type");
CREATE INDEX scene_nodes__plugin_id_idx ON scene_nodes (plugin_id, "type");
CREATE INDEX scene_nodes__create_time_idx ON scene_nodes (create_time);
CREATE INDEX scene_nodes__update_time_idx ON scene_nodes (update_time);

CREATE TABLE scene_edges
(
    id             TEXT        PRIMARY KEY,
    "name"         TEXT,
    scene_id       TEXT        NOT NULL REFERENCES scenes (id) ON DELETE CASCADE,
    source_node_id TEXT        NOT NULL,
    target_node_id TEXT        NOT NULL,
    -- NULL: pass events through as-is.
    mapping        TEXT        CHECK (mapping IS NULL OR json_typeof(mapping::json) = 'object'),
    ui             TEXT        CHECK (ui IS NULL OR json_typeof(ui::json) = 'object'),
    create_time    TIMESTAMPTZ NOT NULL DEFAULT now(),
    update_time    TIMESTAMPTZ NOT NULL DEFAULT now(),
    FOREIGN KEY (scene_id, source_node_id) REFERENCES scene_nodes (scene_id, id) ON DELETE CASCADE,
    FOREIGN KEY (scene_id, target_node_id) REFERENCES scene_nodes (scene_id, id) ON DELETE CASCADE,
    UNIQUE (scene_id, source_node_id, target_node_id)
);
CREATE INDEX scene_edges__target_node_idx ON scene_edges (scene_id, target_node_id);
CREATE INDEX scene_edges__name_idx ON scene_edges ("name");
CREATE INDEX scene_edges__create_time_idx ON scene_edges (create_time);
CREATE INDEX scene_edges__update_time_idx ON scene_edges (update_time);

CREATE TABLE scene_node_uploads
(
    node_id     TEXT        NOT NULL REFERENCES scene_nodes (id) ON DELETE CASCADE,
    "name"      TEXT        NOT NULL,
    -- Lowercase hex SHA-256 of the content.
    sha256      TEXT        NOT NULL CHECK (length(sha256) = 64),
    "size"      BIGINT      NOT NULL CHECK ("size" >= 0),
    create_time TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (node_id, "name")
);
CREATE INDEX scene_node_uploads__file_idx ON scene_node_uploads ("name", sha256);

CREATE TABLE scene_drafts
(
    scene_id        TEXT        PRIMARY KEY REFERENCES scenes (id) ON DELETE CASCADE,
    -- The live revision the draft is based on (or was last rebased onto).
    base_revision   BIGINT      NOT NULL,
    "name"          TEXT        NOT NULL,
    max_hops        BIGINT      CHECK (max_hops IS NULL OR max_hops BETWEEN 1 AND 10000),
    defaults        TEXT        NOT NULL DEFAULT '{}' CHECK (json_typeof(defaults::json) = 'object'),
    "groups"        TEXT        NOT NULL DEFAULT '[]' CHECK (json_typeof("groups"::json) = 'array'),
    -- Hash of the live settings at the base (to tell who changed what).
    base_hash       TEXT        NOT NULL,
    -- Set by a rebase when the draft and live both changed the settings.
    conflict        TEXT        CHECK (conflict IS NULL OR conflict = 'changed_both'),
    history_at      BIGINT      NOT NULL DEFAULT 0,
    -- A submit its pre-flight check held back.
    submit_state    TEXT        CHECK (submit_state IN ('WAITING', 'FAILED')),
    submit_problems TEXT        CHECK (submit_problems IS NULL OR json_typeof(submit_problems::json) = 'array'),
    submit_message  TEXT,
    submit_time     TIMESTAMPTZ,
    submit_id       TEXT,
    create_time     TIMESTAMPTZ NOT NULL DEFAULT now(),
    update_time     TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE scene_draft_nodes
(
    id             TEXT        PRIMARY KEY,
    "name"         TEXT,
    scene_id       TEXT        NOT NULL REFERENCES scene_drafts (scene_id) ON DELETE CASCADE,
    "type"         TEXT        NOT NULL CHECK ("type" IN ('SOURCE', 'SINK', 'TRANSFORM')),
    plugin_id      TEXT        NOT NULL,
    plugin_version TEXT,
    config         TEXT        NOT NULL DEFAULT '{}' CHECK (json_typeof(config::json) = 'object'),
    ui             TEXT        CHECK (ui IS NULL OR json_typeof(ui::json) = 'object'),
    create_time    TIMESTAMPTZ NOT NULL DEFAULT now(),
    update_time    TIMESTAMPTZ NOT NULL DEFAULT now(),
    base_hash      TEXT,
    removed        BOOLEAN     NOT NULL DEFAULT FALSE,
    conflict       TEXT        CHECK (conflict IS NULL OR conflict IN ('changed_both', 'removed_live', 'changed_live')),
    UNIQUE (scene_id, id)
);
CREATE INDEX scene_draft_nodes__scene_idx ON scene_draft_nodes (scene_id);

CREATE TABLE scene_draft_edges
(
    id             TEXT        PRIMARY KEY,
    "name"         TEXT,
    scene_id       TEXT        NOT NULL REFERENCES scene_drafts (scene_id) ON DELETE CASCADE,
    source_node_id TEXT        NOT NULL,
    target_node_id TEXT        NOT NULL,
    mapping        TEXT        CHECK (mapping IS NULL OR json_typeof(mapping::json) = 'object'),
    ui             TEXT        CHECK (ui IS NULL OR json_typeof(ui::json) = 'object'),
    create_time    TIMESTAMPTZ NOT NULL DEFAULT now(),
    update_time    TIMESTAMPTZ NOT NULL DEFAULT now(),
    base_hash      TEXT,
    removed        BOOLEAN     NOT NULL DEFAULT FALSE,
    conflict       TEXT        CHECK (conflict IS NULL OR conflict IN ('changed_both', 'removed_live', 'changed_live')),
    FOREIGN KEY (scene_id, source_node_id) REFERENCES scene_draft_nodes (scene_id, id) ON DELETE CASCADE,
    FOREIGN KEY (scene_id, target_node_id) REFERENCES scene_draft_nodes (scene_id, id) ON DELETE CASCADE
);
CREATE UNIQUE INDEX scene_draft_edges__direction_idx
    ON scene_draft_edges (scene_id, source_node_id, target_node_id) WHERE removed = FALSE;
CREATE INDEX scene_draft_edges__target_node_idx ON scene_draft_edges (scene_id, target_node_id);

CREATE TABLE scene_draft_node_uploads
(
    node_id     TEXT        NOT NULL REFERENCES scene_draft_nodes (id) ON DELETE CASCADE,
    "name"      TEXT        NOT NULL,
    sha256      TEXT        NOT NULL CHECK (length(sha256) = 64),
    "size"      BIGINT      NOT NULL CHECK ("size" >= 0),
    create_time TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (node_id, "name")
);
CREATE INDEX scene_draft_node_uploads__file_idx ON scene_draft_node_uploads ("name", sha256);

CREATE TABLE scene_draft_history
(
    scene_id    TEXT        NOT NULL REFERENCES scene_drafts (scene_id) ON DELETE CASCADE,
    seq         BIGINT      NOT NULL,
    -- What the change that led here was (e.g. "Add Ticker").
    label       TEXT        NOT NULL,
    -- Requests sent with the same undo group make one step.
    undo_group  TEXT,
    snapshot    TEXT        NOT NULL CHECK (snapshot::json IS NOT NULL),
    "size"      BIGINT      NOT NULL,
    create_time TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (scene_id, seq)
);

CREATE TABLE scene_draft_history_uploads
(
    scene_id TEXT   NOT NULL,
    seq      BIGINT NOT NULL,
    "name"   TEXT   NOT NULL,
    sha256   TEXT   NOT NULL,
    FOREIGN KEY (scene_id, seq) REFERENCES scene_draft_history (scene_id, seq) ON DELETE CASCADE
);
CREATE INDEX scene_draft_history_uploads__entry_idx ON scene_draft_history_uploads (scene_id, seq);

CREATE TABLE scene_node_configure_warnings
(
    node_id  TEXT        NOT NULL,
    args_key TEXT        NOT NULL,
    warnings TEXT        NOT NULL CHECK (json_typeof(warnings::json) = 'array'),
    errors   TEXT        NOT NULL DEFAULT '[]' CHECK (json_typeof(errors::json) = 'array'),
    run_time TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (node_id, args_key)
);

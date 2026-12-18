-- Each scene's check as last run (written by the server's checker after
-- the scene, a scene it shares something with, or a plugin it uses
-- changed), so lists and the overview read it instead of checking.
-- `revision` / `enabled`: the scene as checked; a scene whose row differs
-- (or has none) is checked again.
CREATE TABLE IF NOT EXISTS scene_checks
(
    scene_id      TEXT     NOT NULL PRIMARY KEY REFERENCES scenes (id) ON DELETE CASCADE,
    revision      INTEGER  NOT NULL,
    enabled       BOOLEAN  NOT NULL,
    problem_count INTEGER  NOT NULL CHECK (problem_count >= 0),
    warning_count INTEGER  NOT NULL CHECK (warning_count >= 0),
    problems      TEXT     NOT NULL CHECK (json_valid(problems) AND json_type(problems) = 'array'),
    warnings      TEXT     NOT NULL CHECK (json_valid(warnings) AND json_type(warnings) = 'array'),
    -- `2 problems: <the first>`; NULL without problems.
    summary       TEXT,
    check_time    DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE INDEX IF NOT EXISTS scene_checks__problem_count_idx ON scene_checks (problem_count);

-- What a scene's live nodes hold that other scenes' checks compare with:
-- `listen:<port>`, `device:<class>:<name>`, `path:/a/b/`, `location:…/`,
-- `tunnel:<broadcast id>`. Paths and locations end in `/`, so a prefix
-- match finds the ones inside.
CREATE TABLE IF NOT EXISTS scene_check_keys
(
    scene_id  TEXT NOT NULL REFERENCES scenes (id) ON DELETE CASCADE,
    check_key TEXT NOT NULL,
    PRIMARY KEY (scene_id, check_key)
);
CREATE INDEX IF NOT EXISTS scene_check_keys__check_key_idx ON scene_check_keys (check_key);

-- What the director reports of the scenes it runs, written when it
-- changes: no row = not running. `instance_id`: the instance running it
-- (cluster mode; '' on a single server). `level` / `reason`: why it needs
-- attention (NULL: it doesn't).
CREATE TABLE IF NOT EXISTS scene_states
(
    scene_id    TEXT     NOT NULL PRIMARY KEY REFERENCES scenes (id) ON DELETE CASCADE,
    instance_id TEXT     NOT NULL,
    state       TEXT     NOT NULL CHECK (state IN ('RUNNING', 'WAITING', 'FAILED')),
    level       TEXT CHECK (level IN ('danger', 'warn')),
    reason      TEXT,
    update_time DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE INDEX IF NOT EXISTS scene_states__instance_id_idx ON scene_states (instance_id);

-- Each scene's check as last run (written by the server's checker after
-- the scene, a scene it shares something with, or a plugin it uses
-- changed), so lists and the overview read it instead of checking.
-- `revision` / `enabled`: the scene as checked; a scene whose row differs
-- (or has none) is checked again.
CREATE TABLE scene_checks
(
    scene_id      VARCHAR(255) NOT NULL PRIMARY KEY,
    revision      BIGINT       NOT NULL,
    enabled       BOOLEAN      NOT NULL,
    problem_count BIGINT       NOT NULL CHECK (problem_count >= 0),
    warning_count BIGINT       NOT NULL CHECK (warning_count >= 0),
    problems      LONGTEXT     NOT NULL CHECK (JSON_TYPE(problems) = 'ARRAY'),
    warnings      LONGTEXT     NOT NULL CHECK (JSON_TYPE(warnings) = 'ARRAY'),
    -- `2 problems: <the first>`; NULL without problems.
    summary       LONGTEXT,
    check_time    DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    KEY scene_checks__problem_count_idx (problem_count),
    CONSTRAINT scene_checks__scene_fk FOREIGN KEY (scene_id) REFERENCES scenes (id) ON DELETE CASCADE
) ENGINE = InnoDB;

-- What a scene's live nodes hold that other scenes' checks compare with:
-- `listen:<port>`, `device:<class>:<name>`, `path:/a/b/`, `location:…/`,
-- `tunnel:<broadcast id>`. Paths and locations end in `/`, so a prefix
-- match finds the ones inside. Keys are cut at 500 characters (a prefix
-- still finds a superset).
CREATE TABLE scene_check_keys
(
    scene_id  VARCHAR(255) NOT NULL,
    check_key VARCHAR(500) NOT NULL,
    PRIMARY KEY (scene_id, check_key),
    KEY scene_check_keys__check_key_idx (check_key),
    CONSTRAINT scene_check_keys__scene_fk FOREIGN KEY (scene_id) REFERENCES scenes (id) ON DELETE CASCADE
) ENGINE = InnoDB;

-- What the director reports of the scenes it runs, written when it
-- changes: no row = not running. `instance_id`: the instance running it
-- (cluster mode; '' on a single server). `level` / `reason`: why it needs
-- attention (NULL: it doesn't).
CREATE TABLE scene_states
(
    scene_id    VARCHAR(255) NOT NULL PRIMARY KEY,
    instance_id VARCHAR(255) NOT NULL,
    state       VARCHAR(16)  NOT NULL CHECK (state IN ('RUNNING', 'WAITING', 'FAILED')),
    level       VARCHAR(16)  CHECK (level IN ('danger', 'warn')),
    reason      LONGTEXT,
    update_time DATETIME(6)  NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    KEY scene_states__instance_id_idx (instance_id),
    CONSTRAINT scene_states__scene_fk FOREIGN KEY (scene_id) REFERENCES scenes (id) ON DELETE CASCADE
) ENGINE = InnoDB;

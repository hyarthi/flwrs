-- The change log: what each change counted in `changes.version` was about,
-- so instances read only what changed since they last looked. Every
-- transaction that bumps the counter adds its rows here with the new
-- version (the counter's row lock orders them: a version seen means every
-- lower one is committed). `topic`: scenes, plugins, probes (the main
-- database's), member, lease, assignment, order; `item`: the scene,
-- instance or resource, NULL for "anything in the topic".
CREATE TABLE change_log (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY,
    version BIGINT NOT NULL,
    topic VARCHAR(32) NOT NULL,
    item VARCHAR(512),
    change_time DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    INDEX change_log__version_idx (version),
    INDEX change_log__change_time_idx (change_time)
) ENGINE = InnoDB;

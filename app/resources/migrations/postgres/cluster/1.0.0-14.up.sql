-- The change log: what each change counted in `changes.version` was about,
-- so instances read only what changed since they last looked. Every
-- transaction that bumps the counter adds its rows here with the new
-- version (the counter's row lock orders them: a version seen means every
-- lower one is committed). `topic`: scenes, plugins, probes (the main
-- database's), member, lease, assignment, order; `item`: the scene,
-- instance or resource, NULL for "anything in the topic".
CREATE TABLE change_log (
    id BIGSERIAL PRIMARY KEY,
    version BIGINT NOT NULL,
    topic VARCHAR(32) NOT NULL,
    item VARCHAR(512),
    change_time TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX change_log__version_idx ON change_log (version);
CREATE INDEX change_log__change_time_idx ON change_log (change_time);
-- Leases are looked up by prefix (a scene's slot leases, `scene/<id>/`):
-- `LIKE 'prefix%'` reads a range of this index whatever the collation.
CREATE INDEX leases__resource_prefix_idx ON leases (resource text_pattern_ops);

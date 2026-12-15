-- Change counters per topic, bumped inside the main database's write
-- transactions (by qualified name: this database shares the main database's
-- store), so a change and its notice commit together. Instances re-read
-- what they show when a topic's version moves: `scenes` (scenes, their
-- graphs, drafts and uploads), `plugins` (the registry), `probes` (uploaded
-- probes). A bump also bumps `changes`, the counter change notices carry.
CREATE TABLE feed
(
    topic   VARCHAR(64) NOT NULL PRIMARY KEY,
    version BIGINT      NOT NULL
) ENGINE = InnoDB;
INSERT INTO feed (topic, version) VALUES ('scenes', 0), ('plugins', 0), ('probes', 0);

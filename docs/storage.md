# Storage

Where the server keeps its data, and how to put it in PostgreSQL, MySQL or MariaDB instead of files. Every key is in the [configuration reference](configuration.md#stores).

| Data | Kept in | Set with |
|---|---|---|
| Scenes, nodes, drafts, plugins | The main database | `[db.main] store` |
| Events waiting in node queues | A queue store | `[director] queue_store`, or one per kind of queue |
| Tunnel logs | A store | `[director] tunnel_store` |
| Plugins' state kept on the server | A store | `[plugins] state_store` |
| Uploaded files, plugin packages, node folders | Folders | `[director] files_dir`, `nodes_dir`, `[plugins] dir` |

**Which one?** A single server needs nothing set up: SQLite files work out of the box, also on small devices. Use a database when you already run and back one up, or when you run a [cluster](cluster.md), which requires one.

- [Choosing stores](#choosing-stores)
- [PostgreSQL](#postgresql)
- [MySQL and MariaDB](#mysql-and-mariadb)
- [Message brokers](#message-brokers)
- [Good to know](#good-to-know)

## Choosing stores

Data lives in named stores. `[stores.<name>]` defines one: its `backend`, and that backend's settings. A store named `sqlite` (files on this machine) always exists, so a config without `[stores]` works as is.

| `backend` | What it is | In builds |
|---|---|---|
| `sqlite` | Files on this machine | all |
| `postgres` | PostgreSQL 12 or newer | `single` and up |
| `mysql` | MySQL 8.0+ or MariaDB 10.6+ | `single` and up |
| `nats`, `kafka` | A [message broker](#message-brokers), for some queues only | `single` and up |

- **Queues** use `[director] queue_store`, unless their scene (`defaults.queue_store`) or node (`runtime.queue.store`) names another. Each kind of queue (spill, durable, cool) can also have [its own](configuration.md#director).
- **Two disks:** a SQLite store's `dir` is the base folder of its features' relative file settings (`[db.main] filename`, `[director] spool_dir`), so two SQLite stores can keep queues on different disks.
- **Moving a node to another queue store** gives it a fresh queue: what its durable queue held in the old store is dropped.
- **A store the server doesn't have** is a problem in the scene's check, and the scene won't start.

```toml
[stores.fast]
backend = "sqlite"
dir = "/mnt/ssd/flwrs"     # queue files under /mnt/ssd/flwrs/<spool_dir>

[stores.pg]
backend = "postgres"
url = "postgres://flwrs@db.example.com:5432/flwrs"
password_file = "/run/secrets/flwrs-pg"   # or password = "…" (a secret on the server page)
# tls = "verify_full"; ca = "/etc/flwrs/pg-ca.pem"; client_cert = "…"; client_key = "…"
# max_connections = 20; connect_timeout_ms = 10000; direct_url = "…" (the server itself, when url is a pooler's)

[stores.my]
backend = "mysql"          # MySQL 8.0+ or MariaDB 10.6+
url = "mysql://flwrs@db.example.com:3306"
# password_file = "…"; tls = "verify_full"; ca = "…" (as for Postgres)

[db.main]
store = "pg"               # scenes, nodes, drafts, plugins: in schema flwrs_main

[director]
queue_store = "fast"       # spill and durable queues go there unless a node or scene says otherwise
```

## PostgreSQL

Name the store in `[db.main]`, `[director]` or both, as above. Complete configs: [`postgres.toml`](config-examples/postgres.toml), [`mixed-stores.toml`](config-examples/mixed-stores.toml).

- **Schemas:** each feature keeps its tables in a schema of its own, created if it's missing: the main database in `[db.main] schema` (default `flwrs_main`), node queues in `[director] queue_schema` (default `flwrs_queues`). So one database can serve several features, or several servers, each with its own schemas.
- **Connection:** TLS with the server's certificate and name checked (`tls = "verify_full"`, against `ca` or the public roots; `client_cert` / `client_key` for servers that ask for one), or plain TCP with `tls = "disable"`.
- **Durability:** durable queues' events are committed to Postgres before their producer is told they're taken. Spill queues' overflow goes to unlogged tables, which are lost on a database crash, like a spill file on a server restart.
- **Behind PgBouncer:** see [poolers](cluster-deploying.md#poolers).

### Without the right to create tables

By default each queue gets a table of its own (`[director] queue_tables = "per_queue"`), named `queue_<n>` after its row in the schema's `queues` registry (which says what scene and node it belongs to; so does the table's comment). Postgres keeps a file per table, so a busy queue's churn stays out of the others' way, and a queue's space comes back when it's emptied or dropped. That needs the right to create tables in the schema. For a role without it, `queue_tables = "shared"` keeps every queue's events in two shared tables, which an administrator can create beforehand:

```sql
CREATE SCHEMA flwrs_queues;  -- [director] queue_schema
SET search_path = flwrs_queues;
CREATE SEQUENCE queue_seq;
CREATE TABLE queues (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, store TEXT NOT NULL,
    scene_id TEXT NOT NULL, node_id TEXT NOT NULL, durable BOOLEAN NOT NULL,
    layout TEXT NOT NULL DEFAULT 'shared' CHECK (layout IN ('shared', 'per_queue')),
    owner TEXT);
CREATE INDEX queues__node_idx ON queues (store, scene_id, node_id);
CREATE TABLE slot_fences (
    store TEXT NOT NULL, scene_id TEXT NOT NULL, slot INTEGER NOT NULL, epoch BIGINT NOT NULL,
    PRIMARY KEY (store, scene_id, slot));
CREATE TABLE durable_events (
    queue_id BIGINT NOT NULL REFERENCES queues (id) ON DELETE CASCADE,
    seq BIGINT NOT NULL DEFAULT nextval('queue_seq'), enqueue_time BIGINT NOT NULL,
    size BIGINT NOT NULL, header BYTEA NOT NULL, event BYTEA NOT NULL,
    slot INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (queue_id, seq));
CREATE UNLOGGED TABLE spill_events (
    queue_id BIGINT NOT NULL,
    seq BIGINT NOT NULL DEFAULT nextval('queue_seq'), enqueue_time BIGINT NOT NULL,
    size BIGINT NOT NULL, header BYTEA NOT NULL, event BYTEA NOT NULL,
    slot INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (queue_id, seq));
-- Cool scenes' shared queues (cluster mode).
CREATE TABLE pull_queues (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, store TEXT NOT NULL,
    scene_id TEXT NOT NULL, node_id TEXT NOT NULL,
    layout TEXT NOT NULL CHECK (layout IN ('shared', 'per_queue')),
    UNIQUE (store, scene_id, node_id));
CREATE TABLE pull_events (
    queue_id BIGINT NOT NULL REFERENCES pull_queues (id) ON DELETE CASCADE,
    seq BIGINT NOT NULL DEFAULT nextval('queue_seq'), enqueue_time BIGINT NOT NULL,
    size BIGINT NOT NULL, header BYTEA NOT NULL, event BYTEA NOT NULL,
    attempt INTEGER NOT NULL, visible_time TIMESTAMPTZ NOT NULL DEFAULT now(),
    lease_token TEXT, part INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (queue_id, seq));
CREATE TABLE pull_fences (
    queue_id BIGINT NOT NULL REFERENCES pull_queues (id) ON DELETE CASCADE,
    part INTEGER NOT NULL, epoch BIGINT NOT NULL, PRIMARY KEY (queue_id, part));
CREATE TABLE pull_readers (
    queue_id BIGINT NOT NULL REFERENCES pull_queues (id) ON DELETE CASCADE,
    reader TEXT NOT NULL, seq BIGINT NOT NULL,
    update_time TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (queue_id, reader));
CREATE TABLE pull_depths (
    queue_id BIGINT NOT NULL PRIMARY KEY REFERENCES pull_queues (id) ON DELETE CASCADE,
    events BIGINT NOT NULL DEFAULT 0, bytes BIGINT NOT NULL DEFAULT 0,
    count_time TIMESTAMPTZ NOT NULL DEFAULT '1970-01-01T00:00:00Z');
CREATE TABLE dedup_keys (
    store TEXT NOT NULL, scene_id TEXT NOT NULL, node_id TEXT NOT NULL,
    dedup_key BYTEA NOT NULL, seen_time BIGINT NOT NULL,
    PRIMARY KEY (store, scene_id, node_id, dedup_key));
CREATE INDEX dedup_keys__seen_time_idx ON dedup_keys (store, scene_id, node_id, seen_time);
GRANT USAGE ON SCHEMA flwrs_queues TO flwrs;
GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA flwrs_queues TO flwrs;
GRANT USAGE ON SEQUENCE queue_seq TO flwrs;
```

## MySQL and MariaDB

A `mysql` store works the same way, with a database in place of each schema (`[db.main] schema`, `[director] queue_schema`; created if missing, `utf8mb4` with binary collation). Its connection is TLS by default as above. A complete config: [`mysql.toml`](config-examples/mysql.toml).

Two differences: MySQL has no unlogged tables, so spill queues are written like durable ones, and its DDL isn't transactional, so a database upgrade that fails halfway may leave part of its changes.

For a user that may not create tables or databases, set `queue_tables = "shared"` with these made beforehand:

```sql
CREATE DATABASE flwrs_queues CHARACTER SET utf8mb4 COLLATE utf8mb4_bin;  -- [director] queue_schema
USE flwrs_queues;
CREATE TABLE flwrs_write_lock (id TINYINT PRIMARY KEY) ENGINE = InnoDB;
INSERT INTO flwrs_write_lock (id) VALUES (1);
CREATE TABLE queues (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY, store VARCHAR(255) NOT NULL,
    scene_id VARCHAR(255) NOT NULL, node_id VARCHAR(255) NOT NULL, durable BOOLEAN NOT NULL,
    layout VARCHAR(16) NOT NULL CHECK (layout IN ('shared', 'per_queue')),
    owner VARCHAR(255) NULL,
    KEY queues__node_idx (store, scene_id, node_id)) ENGINE = InnoDB;
CREATE TABLE queue_seq (id TINYINT NOT NULL PRIMARY KEY, next BIGINT NOT NULL) ENGINE = InnoDB;
INSERT INTO queue_seq (id, next) VALUES (1, 0);
CREATE TABLE slot_fences (
    store VARCHAR(255) NOT NULL, scene_id VARCHAR(255) NOT NULL, slot INT NOT NULL,
    epoch BIGINT NOT NULL, PRIMARY KEY (store, scene_id, slot)) ENGINE = InnoDB;
CREATE TABLE durable_events (
    queue_id BIGINT NOT NULL, seq BIGINT NOT NULL, enqueue_time BIGINT NOT NULL,
    size BIGINT NOT NULL, header LONGBLOB NOT NULL, event LONGBLOB NOT NULL,
    slot INT NOT NULL DEFAULT 0, PRIMARY KEY (queue_id, seq),
    FOREIGN KEY (queue_id) REFERENCES queues (id) ON DELETE CASCADE) ENGINE = InnoDB;
CREATE TABLE spill_events (
    queue_id BIGINT NOT NULL, seq BIGINT NOT NULL, enqueue_time BIGINT NOT NULL,
    size BIGINT NOT NULL, header LONGBLOB NOT NULL, event LONGBLOB NOT NULL,
    slot INT NOT NULL DEFAULT 0, PRIMARY KEY (queue_id, seq)) ENGINE = InnoDB;
-- Cool scenes' shared queues (cluster mode).
CREATE TABLE pull_queues (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY, store VARCHAR(255) NOT NULL,
    scene_id VARCHAR(255) NOT NULL, node_id VARCHAR(255) NOT NULL,
    layout VARCHAR(16) NOT NULL CHECK (layout IN ('shared', 'per_queue')),
    UNIQUE KEY pull_queues__node_idx (store, scene_id, node_id)) ENGINE = InnoDB;
CREATE TABLE pull_events (
    queue_id BIGINT NOT NULL, seq BIGINT NOT NULL, enqueue_time BIGINT NOT NULL,
    size BIGINT NOT NULL, header LONGBLOB NOT NULL, event LONGBLOB NOT NULL,
    attempt INT NOT NULL, visible_time DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    lease_token VARCHAR(64) NULL, part INT NOT NULL DEFAULT 0, PRIMARY KEY (queue_id, seq),
    CONSTRAINT pull_events__queue_fk FOREIGN KEY (queue_id) REFERENCES pull_queues (id)
        ON DELETE CASCADE) ENGINE = InnoDB;
CREATE TABLE pull_fences (
    queue_id BIGINT NOT NULL, part INT NOT NULL, epoch BIGINT NOT NULL,
    PRIMARY KEY (queue_id, part)) ENGINE = InnoDB;
CREATE TABLE pull_readers (
    queue_id BIGINT NOT NULL, reader VARCHAR(255) NOT NULL, seq BIGINT NOT NULL,
    update_time DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    PRIMARY KEY (queue_id, reader)) ENGINE = InnoDB;
CREATE TABLE pull_depths (
    queue_id BIGINT NOT NULL PRIMARY KEY, events BIGINT NOT NULL DEFAULT 0,
    bytes BIGINT NOT NULL DEFAULT 0,
    count_time DATETIME(6) NOT NULL DEFAULT '1970-01-01 00:00:01') ENGINE = InnoDB;
CREATE TABLE dedup_keys (
    store VARCHAR(255) NOT NULL, scene_id VARCHAR(128) NOT NULL,
    node_id VARCHAR(128) NOT NULL, dedup_key VARBINARY(16) NOT NULL,
    seen_time BIGINT NOT NULL,
    PRIMARY KEY (store, scene_id, node_id, dedup_key),
    KEY dedup_keys__seen_time_idx (store, scene_id, node_id, seen_time)) ENGINE = InnoDB;
GRANT SELECT, INSERT, UPDATE, DELETE ON flwrs_queues.* TO 'flwrs'@'%';
```

## Message brokers

Durable queues, and the shared queues of [cool scenes](hot-and-cool-scenes.md#cool-scenes), can also live in **NATS JetStream** or **Apache Kafka** (`backend = "nats"` / `"kafka"`, in `single` builds and up). Spill queues and the main database can't. A sample config is [`brokers.toml`](config-examples/brokers.toml).

## Good to know

- **Changing `queue_tables`** keeps durable queues' events: each queue is moved to the new layout when its scene next starts.
- **Free space** is the database administrator's job: `spill_min_free_bytes` guards file stores only.
- **Moving an existing server's data** from SQLite to Postgres or MySQL isn't supported yet. A new store starts empty: [export scenes](scenes.md#moving-scenes-between-servers) as `.far` files and import them.

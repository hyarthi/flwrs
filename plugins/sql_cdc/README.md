# SQL changes

Streams a PostgreSQL, MySQL or MariaDB database's changes as events, as
they're committed: each row inserted, updated or deleted, and each table
truncated, in the order the database committed them. It reads what the
database writes for its replicas (PostgreSQL: the logical replication
stream, a publication saying which tables and a replication slot keeping
the changes until the node has handed them on; MySQL / MariaDB: the binary
log, read as a replica reads it), so it needs no triggers, no polling and
no timestamp columns, and it sees every change, deletes included.

For polling a query instead (any database view, a report on a schedule, a
table without changes of its own), use the SQL reader.

## PostgreSQL

| Needs | |
|---|---|
| PostgreSQL 14 or newer | The changes come in the binary format. |
| `wal_level = logical` | In `postgresql.conf`, then a restart. Managed services have a switch for it (RDS / Aurora: `rds.logical_replication`; Cloud SQL: `cloudsql.logical_decoding`; Azure: `wal_level`). |
| A user with `REPLICATION` | `ALTER ROLE flwrs REPLICATION` (or the service's replication role). To make the publication, the user must own the tables; otherwise an administrator makes it. |

`connection`: `{"type": "postgres", "url": "postgres://user@host:5432/db"}`
(libpq's `key=value` form works too), as the other SQL plugins have it.
`password` is a secret, given to the plugin in its environment
(`SQL_PASSWORD`), never part of the URL. `tls`: `verify_full` (default; the
server's certificate checked against the `tls_ca` upload, else the public
roots, and its name) or `disable`; `tls_cert` + `tls_key` for a server that
asks for a client certificate. Logins by SCRAM-SHA-256 (the default), MD5 or
a plain password.

The plugin starts while the database is down; it connects again (every
second at first, then less often) until it's back.

| Setting | |
|---|---|
| `publication` | Required. The publication whose tables are streamed: `CREATE PUBLICATION orders FOR TABLE orders, items` (or `FOR ALL TABLES`, or `FOR TABLES IN SCHEMA sales`). Its tables, and with PostgreSQL 15 its column lists and row filters, decide what comes. |
| `tables` | If the publication doesn't exist, the plugin makes it with these tables (`table` or `schema.table`). An existing publication is used as it is. |
| `slot` | The replication slot (made if missing; a logical `pgoutput` slot in this database). Default: `flwrs_` and the node's id. Two nodes must never share one. |

**A slot keeps the database's WAL until the node reads it.** While the node
is stopped, the database keeps every change since, and its disk fills up
over time. Drop the slot when you remove the node or stop using it for long:
`SELECT pg_drop_replication_slot('flwrs_…')`. PostgreSQL 13+ can cap what a
slot keeps (`max_slot_wal_keep_size`); a slot past the cap is lost and the
node reports it until a new one is named.

## MySQL / MariaDB

| Needs | |
|---|---|
| A binary log in ROW format | `log_bin` on and `binlog_format = ROW` (MySQL 8's defaults; MariaDB: `log_bin` and `binlog_format = ROW` in its settings). `binlog_row_image = FULL` (the default) for whole old rows. Managed services: RDS / Aurora keep the binlog only with automated backups on (and `binlog_format` in the parameter group); Cloud SQL with point-in-time recovery. |
| A user that may read it | `GRANT REPLICATION SLAVE, REPLICATION CLIENT ON *.* TO flwrs` (MariaDB 10.5+: `REPLICATION SLAVE, BINLOG MONITOR`), and `SELECT` on the tables. |

`connection`: `{"type": "mysql", "url": "mysql://user@host:3306/db"}`, as
the other SQL plugins have it, with the same `password`, `tls` and
certificate settings.

| Setting | |
|---|---|
| `tables` | Required. The tables whose changes stream: `table` (in the URL's database) or `database.table`. |
| `server_id` | The replica id the node reads the binary log as (default: a number from the node's id). It must differ from the server's own and from every other replica's: a second reader with the same id makes the server drop the first. |
| `position` | How the node finds its place again: `auto` (default: by GTID where the server has them, else by file and offset), `file`, or `gtid` (refused where the server has none). |

The node keeps its place in the binary log (the file and offset after the
last transaction it handed on, and the transactions handed on as GTIDs
where the server has them) where `state.backend` says: `local` (the
default: `.flwrs-sql-cdc.json` in its folder), `server` (by the server) or
`database` (tables of the node's own, with `state.database`); the last two
move with the scene to another server of a cluster (see [where a node keeps
its state](../../docs/plugins.md#where-a-node-keeps-its-state)). In a scene that
several instances run at once it has to be `server`, and the node runs on one of
them at a time ([sources that remember their
place](../../docs/hot-and-cool-scenes.md#sources-that-remember-their-place)).
A new node starts at the log's end, so changes from then on stream.
The server doesn't keep the log for the node: it purges old files on its
own schedule (`binlog_expire_logs_seconds`, `expire_logs_days`), and a node
stopped longer than that can't go on (the server says it can't find the
log file, or the GTIDs it needs): empty the node's folder to start again
from the log's end.

A file and offset belong to one server. GTIDs (global transaction ids) are
the same on every server a transaction reaches, so with them the node asks
for the transactions it doesn't have yet, from whichever server the URL
leads to: after a failover to a replica (RDS Multi-AZ, Aurora, Cloud SQL,
InnoDB Cluster, Galera, an orchestrator moving the address), from a replica
instead of the primary, through a proxy. MariaDB always has them; MySQL
with `gtid_mode = ON` (and `enforce_gtid_consistency = ON`; managed services
have a parameter for it). With `position: auto` the node goes by GTID
whenever its checkpoint has them, and logs which server it goes on with;
without them, a checkpoint of another server is dropped and the node starts
at that server's log end. A failover loses nothing only if the new server
has every transaction the node handed on (semi-synchronous replication, a
cluster); that's the database's to promise. MySQL checkpoints written
before the server had GTIDs stay by file and offset until the node's folder
is emptied (MariaDB works out the GTIDs of a file position).

Each transaction's changes are held until its commit comes (the server
writes a transaction to the binary log whole, when it commits, so they
come together anyway). Column values are read as the table's columns'
fields; the binary log has no column names or signedness unless
`binlog_row_metadata = FULL`, so the plugin reads the table's description
for them (when a change first comes, and again after DDL). After an `ALTER
TABLE`, changes still waiting in the log are read with the new
description; with `binlog_row_metadata = FULL` they're matched by name.
`TRUNCATE TABLE` comes as a `truncate` event. MySQL's partial JSON updates
(`binlog_row_value_options = PARTIAL_JSON`: a `JSON_SET`, `JSON_REPLACE`
or `JSON_REMOVE` logged as diffs) come as the whole new document, the diffs
applied to the old one, which the log has with `binlog_row_image = FULL`;
with another row image it hasn't, and the column is null, with a WARN.

## Both

| Setting | |
|---|---|
| `operations` | Which changes become events: `insert`, `update`, `delete`, `truncate` (default: all four). The others are read and skipped. |
| `max_in_flight` | Events waiting for the hub's answer at most (256). |
| `snapshot` | Send the rows the tables already have before the changes (off). |
| `snapshot_chunk` | Rows read at a time in the snapshot (1000). |

The stream needs the server itself, never a pooler (PgBouncer, ProxySQL).
With `pooler` on in the connection, the plugin uses its `direct_url` for
everything.

### The initial snapshot

With `snapshot: true`, each table's rows are sent first, one event per row
with `op: snapshot` (`new` the row; `lsn`, `commit_lsn` empty, `xid` 0,
`commit_time` when the row was read), then the changes stream. The stream's
start is fixed before any row is read (PostgreSQL: the slot is made;
MySQL / MariaDB: the binlog position is saved), and the rows are read in
chunks of `snapshot_chunk` in primary-key order, each chunk a statement of
its own (no long transaction, no locks). So a change made while the rows
are read comes again afterwards, from the stream, in order: a consumer that
upserts by key ends with the tables' state, as with any redelivery.

Progress is kept with the binlog position (as `state.backend` says,
PostgreSQL too): which tables were read, and the key of the last row the hub confirmed
in the one being read, so a restart goes on from there. Each table is read
once; one added to the node later is read when it first streams; starting
the node's state over (emptying its folder, for `local`) reads them all again. A table without a primary key is
read in one statement, and again from its start after a restart.

## The events

| Field | |
|---|---|
| `op` | `insert`, `update`, `delete` or `truncate`; `snapshot` for the initial snapshot's rows. |
| `schema`, `table` | The table (MySQL / MariaDB: `schema` is its database). |
| `new` | The row after an insert or update, under its schema and table: `new.public.orders.id`. |
| `old` | The row before an update or delete. PostgreSQL: by default only its key columns are set (the primary key; the others are null), and updates have it only when the key changed; with `ALTER TABLE … REPLICA IDENTITY FULL`, every column, for every update and delete. MySQL / MariaDB: the whole row with `binlog_row_image = FULL`, else its key. |
| `unchanged` | Columns an update didn't send, null in `new`. PostgreSQL: columns it left alone whose values are large (TOASTed). MySQL / MariaDB: with `binlog_row_image` other than `FULL`, the columns it didn't change. |
| `lsn`, `commit_lsn` | The change's place in the database's log, and its transaction's commit. PostgreSQL: LSNs (`16/B374D848`); together they tell changes apart (a key for idempotent writes downstream). MySQL / MariaDB: where the change's event and the commit end in the binary log (`binlog.000042:1187`); one event may hold several rows, so add a key column to tell them apart. |
| `xid`, `commit_time` | The transaction's id (MySQL / MariaDB: its XID, 0 for a `TRUNCATE` or a table that isn't transactional) and when it committed (MySQL / MariaDB: to the second). |

Each table's columns are fields typed as the database describes them (the
configurator writes `out_schema` from the streamed tables, reading
nothing), as the other SQL plugins type them. PostgreSQL: booleans, integers, floats, `numeric` (as text, to keep every
digit), text, `bytea`, `json` / `jsonb` (as their JSON text), `uuid`, dates
and times (`timestamptz` and `timestamp` as DATETIME; `date`, `time` and
`interval` as text), `inet`, `cidr`, `macaddr`, enums, arrays, composite
types and domains; generated columns aren't streamed. MySQL / MariaDB:
`TINYINT(1)` / `BOOL` and `BIT(1)` as booleans, integers by size and
signedness, `FLOAT` / `DOUBLE`, `DECIMAL` as text, `DATETIME` and
`TIMESTAMP` as DATETIME (in UTC), `DATE`, `TIME`, `JSON`, `ENUM` and `SET`
as text, text columns as text and binary ones as bytes. A value the plugin
can't read is sent as null, with a WARN.

When a streamed table's columns change (`ALTER TABLE`), or the publication
gets another table, the plugin WARNs once (PostgreSQL): configure the node again for the
new schema (meanwhile, new columns are left out and a new table's changes
come without rows). The pre-flight check refuses to start a node whose
tables no longer fit its schema.

## Delivery

Each change is sent at least once. A transaction counts as handed on only
once the hub confirmed every one of its events, so after a restart (of the
node, the hub, the connection or the database) whatever wasn't comes again.
PostgreSQL: the slot is the checkpoint (transactions are confirmed to it);
nothing is kept in the node's folder. MySQL / MariaDB: the position in the
node's folder is the checkpoint, written at most once a second and when a
run ends, so a kill can send up to a second's worth again. A change the hub
refuses for good is logged and counts as sent.

Large transactions come whole, after their commit, one event per row; `max_in_flight` bounds the events waiting
for the hub, and the connection waits meanwhile (the plugin keeps telling
the database it's alive).

Not yet: `pg_logical_emit_message` messages.

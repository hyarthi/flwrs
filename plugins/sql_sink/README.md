# SQL writer

Writes each event to a SQL database: as a row of a table (inserted, upserted
or deleted), or by a statement of your own with the event's fields as its
parameters. Events are written in batches, one transaction each, and
acknowledged once it commits. PostgreSQL, MySQL, MariaDB or a SQLite file;
other databases will follow behind the same settings.

## The database

### PostgreSQL

`connection`: `{"type": "postgres", "url": "postgres://user@host:5432/db"}`
(libpq's `key=value` form works too). `password` is a secret, given to the
plugin in its environment (`SQL_PASSWORD`), never part of the URL.

| Setting | |
|---|---|
| `tls` | `verify_full` (default): TLS, the server's certificate checked against `tls_ca` (an uploaded PEM file; else the public roots) and its name. `disable`: plain TCP. `tls_cert` + `tls_key` for a server that asks for a client certificate. |
| `max_connections` | Connections kept open at most (4). |
| `connect_timeout_ms` | 10000. |
| `statement_timeout_ms` | The longest a statement may run (30000; 0: no limit). |
| `pooler` | `true` when the URL is a pooler's that lends connections per transaction, such as PgBouncer (off). See [poolers](../../docs/cluster-deploying.md#sql-nodes-behind-a-pooler). |
| `application_name` | `flwrs`: what `pg_stat_activity` shows. |

The plugin starts while the database is down; its events are refused as
retryable (the hub sends them again) until it's back.

### MySQL / MariaDB

`connection`: `{"type": "mysql", "url": "mysql://user@host:3306/db"}`
(MySQL 8 or MariaDB 10.6 and newer). `password` is a secret, as for
PostgreSQL (`SQL_PASSWORD`), never part of the URL.

| Setting | |
|---|---|
| `tls` | `verify_full` (default): TLS, the server's certificate checked against `tls_ca` (an uploaded PEM file; else the public roots) and its name. `disable`: plain TCP. `tls_cert` + `tls_key` for a server that asks for a client certificate. |
| `max_connections` | Connections kept open at most (4). |
| `connect_timeout_ms` | 10000. |
| `statement_timeout_ms` | The longest a statement may take (30000; 0: no limit). MariaDB stops any statement past it (`max_statement_time`); MySQL stops only `SELECT`s (`max_execution_time`). |
| `pooler` | `true` when the URL is ProxySQL's (off). See [poolers](../../docs/cluster-deploying.md#sql-nodes-behind-a-pooler). |

The plugin's sessions run in UTC (`time_zone = '+00:00'`): `DATETIME` and
`TIMESTAMP` columns come as DATETIME, taken as UTC, and datetimes go in as
UTC (microseconds kept). Fields: `TINYINT(1)` / `BOOL` and `BIT(1)` → BOOL,
other integers → I32 / U32 (`BIGINT`: I64 / U64) by signedness, `YEAR` →
I32, `FLOAT` → F32, `DOUBLE` → F64, `DECIMAL` → STRING (every digit kept;
`CAST(… AS SIGNED)` or `CAST(… AS DOUBLE)` in the SQL for a number), `DATE`,
`TIME`, `JSON`, `ENUM` and `SET` → STRING, text → STRING, binary columns
(`BLOB`, `VARBINARY`, `BINARY`) → BYTES. Comparisons and `EXISTS (…)` are
integers in MySQL: `row_schema` may type such a column as BOOL (0 and 1 are
read as false and true). MySQL doesn't say what type a parameter takes, so
parameters go in as the event's values are (objects and arrays as JSON
text). Write `:name` parameters (MySQL's own `?` aren't taken); the SQL is
read as MySQL reads it (backslash escapes in quoted strings, `` `names` ``,
`#` and `-- ` comments).

With `op: upsert` the statement is MySQL's `INSERT … ON DUPLICATE KEY
UPDATE`, which matches a row by any unique key of the table, not only by
`keys`.

### SQLite

`connection`: `{"type": "sqlite", "path": "/var/lib/app/app.db"}`: a database
file on the machine the node runs on, an absolute path. It must exist (the
plugin doesn't make databases), and other programs may use it at the same
time. No password and no TLS.

| Setting | |
|---|---|
| `read_only` | `false`; `true` opens the file read-only (writes are refused). |
| `busy_timeout_ms` | How long a statement waits while another connection or program holds the file's lock (5000). |
| `statement_timeout_ms` | The longest a statement may run (30000; 0: no limit); one that runs longer is interrupted and tried again. |
| `max_connections` | Connections kept open at most (4; SQLite writes one at a time whatever this is). |
| `foreign_keys` | `true`: foreign keys enforced on the plugin's connections (SQLite's own default is off). |

Parameters go in as the event's values are: integers, floats, text, bytes,
booleans as 0 / 1, datetimes as SQLite's own UTC text (`2026-12-13
10:00:00.25`, so they compare with `CURRENT_TIMESTAMP` and work with its date
functions), objects and arrays as JSON text.

## A table

`table` (`schema.table`, or `table`: found by the search path) and `op`:

| `op` | |
|---|---|
| `insert` (default) | A row per event. |
| `upsert` | A row per event, or the row with the same `keys` updated (`INSERT … ON CONFLICT (keys) DO UPDATE`: the keys must be a unique index's or the primary key's columns). |
| `delete` | The row with the event's `keys` removed. |

`columns` maps a column to what goes in it: the event's field (a dot path,
`reading.value`) or its metadata, `@event_id`, `@trace_id`,
`@origin_node_id`, `@create_time`, and `@payload` (the whole event as JSON).
Left out, each field of the input that's named like a column is written
there (the configurator lists the fields that aren't).

## A statement

Or `statement`: one SQL statement run per event. `:name` is the event's
field (dot paths too); a field the event doesn't have is `NULL`. The
metadata as above, with a colon: `:@event_id`. `::` casts are left alone
(`:value::float8`), and so are `:=` and text inside quotes, quoted names,
dollar quotes and comments. A parameter whose type the database can't tell
needs a cast. Rows the statement returns are ignored.

## The statement run

The configurator makes the statement the node runs (`sql`, shown with the
node's settings: what table mode wrote) and checks it against the database:
the table and its columns, each parameter's type, the fields it reads in
`in_schema`. A database it can't reach refuses the settings: they can't be
checked without it. Values convert to the column's type where nothing is lost
(an integer into a `float8`, text into a `uuid`, `date` or `numeric`, an
OBJECT into `json`); one that doesn't fit refuses its event.

## Batches

Events wait up to `batch_wait_ms` (20) for others, `batch_size` (100) at
most, and are written in one transaction. If the database refuses one of
them, the batch is undone and its events are written one by one: only the
refused one fails. `on_error`: `nack` (default: it's refused, the error catch
reports it) or `drop` (acknowledged and left out, with a WARN). A database
that can't be reached, a broken connection, a timeout, a deadlock or a
serialization failure is always retried, the whole batch.

## Exactly once?

The hub delivers each event at least once: after a crash or a lost
connection, an event may be written again. Make the writes idempotent with
the event's id: `upsert` with `keys: ["id"]` and `columns: {"id":
"@event_id", …}`, or a statement with `ON CONFLICT (event_id) DO NOTHING`
(MySQL / MariaDB: `ON DUPLICATE KEY UPDATE event_id = event_id`).

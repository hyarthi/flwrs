# SQL reader

Turns a SQL query's rows into events, one per row, the columns as its
fields. The query runs on a schedule, once, or when the database notifies
the node (`LISTEN` / `NOTIFY`), and sends every row, only the rows past a
cursor (new orders, new log lines), or only the rows that changed. What the
hub confirmed is kept (in the node's folder, by the server or in a
database: `state`, see *Where the progress is kept*), so a restart goes on
where it left off. PostgreSQL, MySQL, MariaDB or a SQLite file; other databases will
follow behind the same settings.

## The database

### PostgreSQL

`connection`: `{"type": "postgres", "url": "postgres://user@host:5432/db"}`
(libpq's `key=value` form works too). `password` is a secret, given to the
plugin in its environment (`SQL_PASSWORD`), never part of the URL.

| Setting | |
|---|---|
| `tls` | `verify_full` (default): TLS, the server's certificate checked against `tls_ca` (an uploaded PEM file; else the public roots) and its name. `disable`: plain TCP. `tls_cert` + `tls_key` for a server that asks for a client certificate. |
| `max_connections` | Connections kept open at most (4; `listen` opens one more of its own). |
| `connect_timeout_ms` | 10000. |
| `statement_timeout_ms` | The longest a run of the query may take (30000; 0: no limit). |
| `pooler` | `true` when the URL is a pooler's that lends connections per transaction, such as PgBouncer (off). See [poolers](../../docs/cluster-deploying.md#sql-nodes-behind-a-pooler). |
| `direct_url` | With `pooler`: the server's own URL, which `listen` needs (its connection stays its own). |
| `application_name` | `flwrs`: what `pg_stat_activity` shows. |

The plugin starts while the database is down; its runs fail and are tried
again (every second at first, then less often) until it's back.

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

SQLite keeps a type per value, not per column, so a column's field comes
from what it's declared as: `INTEGER` → I64, `REAL` / `FLOAT` / `DOUBLE` →
F64, `TEXT` / `VARCHAR` → STRING, `BLOB` → BYTES, `BOOLEAN` → BOOL,
`DATETIME` / `TIMESTAMP` → DATETIME (stored as text such as `2026-12-13
10:00:00`, as Unix seconds or as Julian days), `JSON` → STRING (`row_schema`
can decode it), other names (`NUMERIC`, `DECIMAL`) → F64. An expression
(`count(*)`, `a + b`) or a column declared without a type has none: it comes
as text unless `row_schema` gives its type.

`trigger: listen` is PostgreSQL's; with MySQL, MariaDB or SQLite, run the
query on an interval or a cron schedule.

## When it runs

| `trigger` | |
|---|---|
| `interval` (default) | Every `interval` (`10s`; `500ms`, `5m`, `1h30m`), the first at the start. |
| `cron` | On a cron pattern (`cron`: 5 fields, or 6 with seconds), in `timezone` (default: the system's). |
| `once` | When the node starts; again only after it restarts. |
| `listen` | On a `NOTIFY` on one of the `channels`, at the start, and every `interval` if one is given (a safety net). Notifications that come together run the query once. A trigger on the table can notify: `PERFORM pg_notify('orders_changed', '')`. Notifications sent while the node was disconnected are lost, which the run at the start makes up for. |

## Which rows

| `emit` | |
|---|---|
| `all` (default) | Every row of every run: a snapshot, a periodic report. |
| `new` | The rows past the cursor. `cursor` names a column that only grows (an id from a sequence, an insertion time); the query reads `:@cursor`, the last confirmed row's value, and orders its rows by it: `SELECT … WHERE id > :@cursor ORDER BY id`. Before the first row `:@cursor` is `cursor_start` (default null: `WHERE :@cursor IS NULL OR id > :@cursor`). After a run that sent rows the query runs again at once, so with a `LIMIT` it catches up in pages. |
| `changes` | The rows whose content changed since they were last sent (or that are new), told apart by the `key` columns. A hash of each row is kept per key; rows that disappear aren't reported. |

A row is sent at least once: an event the hub didn't confirm (a lost
connection, a restart) is sent again. A row the hub refuses for good is
logged and counts as sent. Changing the query, `emit`, `cursor` or `key`
starts the kept progress over (a WARN says so).

A time column as cursor needs care: rows committed late with an earlier
time are missed. A sequence is safer; so is reading only rows older than a
few seconds (`AND create_time < now() - interval '5 seconds'`).

## Where the progress is kept

The cursor (`new`) or the rows' hashes (`changes`) are kept where
`state.backend` says: `local` (the default: `.flwrs-sql-source.db` in the
node's folder), `server` (by the server) or `database` (tables of the
node's own, with `state.database`). The last two move with the scene to
another server of a cluster; see [where a node keeps its
state](../../docs/plugins.md#where-a-node-keeps-its-state). Changing the
query, `emit`, the cursor or the key columns starts it over.

## The events

Each row's columns are the event's fields, typed as the database describes
them (the configurator writes `out_schema` from the query, which it prepares
but never runs). Booleans, integers, floats, `numeric` (as text, to keep
every digit: declare F64 in `row_schema` for a number), text, `bytea`,
`json` / `jsonb` (as their JSON text, or an OBJECT in `row_schema`), `uuid`,
dates and times (`timestamptz` and `timestamp` as DATETIME; `date`, `time`
and `interval` as text), `inet`, `cidr`, `macaddr`, arrays, composite types
and domains. A column of another type is refused with a hint: cast it to
text in the query. `row_schema` gives the fields when the columns as they
come won't do (a subset, other types).

`max_in_flight` (256): events waiting for the hub's answer at most. The
plugin checks the query again when it starts: if the table changed so that
the rows don't fit the configured schema, it reports it until the node is
configured again.

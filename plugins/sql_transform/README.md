# SQL query

Runs a SQL statement for each event, with the event's fields as its
parameters, and adds what the statement returns to the event: lookups
(enrich a reading with its device's row), checks against a table, writes that
return rows (`INSERT … RETURNING`), or plain writes counted. PostgreSQL,
MySQL, MariaDB or a SQLite file; other databases will follow behind the same
settings.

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
| `statement_timeout_ms` | The longest a statement may run (30000; 0: no limit). A statement that runs longer is cancelled and the event tried again. |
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

`result: count` counts the rows a statement matched, as the other databases
do (an `UPDATE` that sets a value a row already has counts it too).
MariaDB has `INSERT … RETURNING`; MySQL doesn't (use `count`, or a lookup
after the write).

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

Parameters go in as the event's values are: integers, floats, text, bytes,
booleans as 0 / 1, datetimes as SQLite's own UTC text (`2026-12-13
10:00:00.25`, so they compare with `CURRENT_TIMESTAMP` and work with its date
functions), objects and arrays as JSON text.

## The statement

`query` is one statement. `:name` is the event's field of that name; dot
paths reach into objects and lists (`:reading.value`, `:items[0]`). A field
the event doesn't have is `NULL`. The event's metadata: `:@event_id`,
`:@trace_id`, `:@origin_node_id`, `:@create_time`, and `:@payload`, the whole
event as JSON text. `::` casts are left alone (`:value::float8` casts the
parameter); `:=` and text inside quotes, quoted names, dollar quotes and
comments too. Positional parameters (`$1`) are refused.

The database tells the configurator the parameters' and the columns' types
(the statement is prepared, never run), so a parameter whose type it can't
tell needs a cast. Types: booleans, integers, floats, `numeric` (as text, to
keep every digit: declare F64 in `row_schema` to have a number), text,
`bytea`, `json` / `jsonb` (as their JSON), `uuid`, dates and times
(`timestamptz` and `timestamp` as DATETIME, `date`, `time` and `interval` as
text), `inet`, `cidr`, `macaddr`, arrays, composite types and domains. A
column of another type is refused with a hint: cast it to text in the query.

## The result

| `result` | |
|---|---|
| `first` (default) | The first row's columns are added to the event (a column replaces a field of the same name), or put in `output` as an OBJECT. |
| `all` | Every row: an ARRAY of OBJECTs in `output`. |
| `each` | An event per row, each made as `first` makes it. |
| `count` | The number of rows the statement changed, an I64 in `output`: for `INSERT`, `UPDATE`, `DELETE` without `RETURNING`. |

`on_empty` (`first`, `each`): an event whose statement returns no row is sent
on with the row's fields null (`emit`, default), left out (`drop`) or refused
(`nack`). `max_rows` (`all`, `each`; 1000): more rows refuse the event.

`row_schema` gives the rows' fields when the columns as they come won't do:
a subset of them, or other types the values convert to (`numeric` as F64,
`json` as an OBJECT of declared fields).

The node's input is `in_schema`; its output is the input with the result.
The configurator writes both into `schemas`, from the statement as the
database describes it. The plugin checks the statement again when it starts:
if the table changed so that the rows don't fit any more, its events are
refused until the node is configured again.

## When the database refuses

A statement that fails (a constraint, a value of the wrong type): `on_error`
`nack` (default: refused, the error catch reports it), `drop` (left out,
with a WARN), or `emit` (sent on with the message in `error_field`, default
`sql_error`; route it with an edge's `when`). A database that can't be
reached, a broken connection, a timeout, a deadlock or a serialization
failure is always retried.

## Exactly once?

The hub delivers each event at least once: a write may run again after a
crash or a lost connection. Make writes idempotent with the event's id:

```sql
INSERT INTO readings (event_id, device, value)
VALUES (:@event_id, :device, :value)
ON CONFLICT (event_id) DO NOTHING
```

(`result: count` then says 0 for a redelivery.)

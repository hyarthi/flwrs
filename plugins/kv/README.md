# Key-value store

Reads and writes a key-value store for each event, and adds what it found
to the event: lookups (enrich a reading with its device's settings), counters
(events per device, per hour), seen-before checks (first time this id?),
last values (the previous reading, for a change). Each event's steps are
applied **atomically and exactly once**.

## The store

| `backend` | |
|---|---|
| `{"type": "sqlite"}` | A SQLite file on this machine: `path` (default `kv.db`; relative: in the node's folder), `sync` (`normal`, or `full`: every event's changes on disk before it's acknowledged). The node **reserves the file**: no other node may use it while it runs. |
| `{"type": "redis", "urls": ["redis://host:6379/0"]}` | A Redis server, or Valkey, KeyDB and other compatible servers. `mode`: `standalone` (one URL), `cluster` (seed nodes) or `sentinel` (the sentinels, with `master`). `username` for an ACL user; `timeout_ms` (5000) for connecting, reading and writing. `rediss://` for TLS. Not reserved: a server is meant to be shared. |
| `{"type": "server"}` | Kept by the server, in its state store: nothing to set up, and the keys move with the scene to another server of a cluster. Each event is a round trip through the hub. |
| `{"type": "database", "connection": {…}, "schema": "kv"}` | Tables of the node's own in a PostgreSQL or MySQL / MariaDB database (`connection` as the SQL plugins', `schema`, `create_schema`, `name`): the keys move with the scene, as long as every server reaches the database. |

Redis and database credentials and TLS: `redis_password` / `database_password`
(secrets, given to the plugin in its environment), `tls_ca` (an uploaded PEM
file; default: the system's roots), `tls_cert` + `tls_key` for mTLS.

`namespace` (default `kv`) prefixes the keys. Only in Redis do nodes **share
keys**: nodes with the same server and namespace see each other's (one
counts, another reads the count). A key is `{namespace}:key` there, a plain
string value other clients can read: the namespace is a hash tag, so all of
a node's keys live on one cluster slot. A SQLite file is reserved by its
node, and the `server` and `database` stores keep each node's keys apart
(see [where a node keeps its state](../../docs/plugins.md#where-a-node-keeps-its-state)).

**On several instances of a cluster:** with `redis`, the node may run on any
number of them at once. With `server`, it may too, if its events are split by
a key that decides the kv key: see [state split by
key](../../docs/hot-and-cool-scenes.md#state-split-by-key). `sqlite` and
`database` need a node that runs on one.

## Steps

`steps`, in order; each sees what the ones before it did. Every step has a
`key`, a template: `{field}` (a dot path into the payload), `{field|default}`
(when it's missing or null), `{event_id}`; `{{` and `}}` for braces.

| `op` | | Output (a top-level field) |
|---|---|---|
| `get` | Reads a value. `required`: a missing key stops the batch; `default`: the output when it's missing (else null). | the value |
| `set` | Writes `value` (a constant) or `from` (a field, or `.` for the whole payload). `ttl` (`30s`, `7d`), `when`: `always`, `if_absent`, `if_present`. | BOOL: written |
| `delete` | Removes the key. | BOOL: it was there |
| `exists` | | BOOL |
| `incr` | Adds `by` (default 1) or `by_field` to a counter; a missing key counts as 0. `float` for a float counter. `ttl`: given when the counter is created (a counter per hour: `count:{device}` with `ttl: 1h`). | I64 (F64) |

Values are stored by `encoding`: `json` (default; a `get` declares the
value's type in `schema`, a field definition), `string`, `bytes`, `integer`
or `number` (decimal text, what `incr` reads).

The node's input is `in_schema`; its output is the input plus the steps'
outputs (an output may replace an input field). The configurator writes both
into `schemas`.

## When a batch stops

A required key that's missing, an `incr` on a value that isn't a number, or
an event without a field a key needs **stops** the batch: the steps before it
stay done, the rest don't run. `on_stopped`: `nack` (default: the event is
refused, the error catch reports it), `drop` (left out, a WARN), or `emit`
(sent on with the outputs it got and the reason in `error_field`, default
`kv_error`; route it with an edge's `when`).

A store that can't be reached (a Redis server down, a full disk) makes a
retryable NACK: the hub sends the event again later.

## Exactly once

Each event's results are kept under its id for `applied_window` (`1h`). A
redelivered event (after a lost connection or a crash) gets the same results
again and changes nothing: a counter counts it once. `0s` turns this off.

## Configuring

The configurator sets `schemas` from the settings and checks that the keys'
fields and the steps' sources are in the input. Its pre-flight check
(before a scene starts) checks that an absolute SQLite file's folder exists
(a missing one may be a mount not there yet, so it's tried again), or that
the Redis server answers (unreachable: tried again; a server that refuses the
check, which doesn't get the client key, is a warning).

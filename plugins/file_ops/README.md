# File operations

Runs file operations per event: reads, stats, lists, writes, deletes, copies
and moves files at paths made from the event, and adds the results to it.
For a file a message names (read it, or move it once handled), a folder to
look into on demand, or content to put somewhere without a sink.

Files are on a **location**: a folder on this machine, or an object store
(S3 and S3-compatible services, Google Cloud Storage, Azure Blob Storage),
with the same settings as the file source and sink.

## Where

| Setting | |
|---|---|
| `location` | `{"type": "local", "root": "/data"}` (relative: in the node's folder, made if missing); `{"type": "s3", "bucket": …, "prefix": …}`, `gcs`, `azure`: as for the file source and sink. |
| `location_secret` | An object store's secret (S3's secret access key; Azure's key, SAS token or client secret), given to the plugin in an environment variable. |
| `location_credentials`, `location_ca` | Uploads: a GCS service account key; CAs an object store's certificate is checked with. |
| `timezone` | The time zone of `{time}` in paths (default UTC). |

Every path is below the root. Paths are templates made from each event, as
the file sink's: `{device}`, `{a.b}`, `{device|unknown}`, `{time:%Y/%m/%d}`
(the event's create time), `{event_id}`, `{trace_id}`, `{node_id}`, `{ulid}`.
What a field gives is cleaned to one safe path segment.

The node **reserves its root** (a folder, or a bucket's prefix): while it
runs, no other node may read or write there.

## Steps

`steps` run in order, at most 16. Each has an `op`, a `path` and, for most,
an `output`: the top-level field its result goes to (replacing a field of the
event with that name).

| `op` | Does | `output` |
|---|---|---|
| `read` | Reads the file. `as_text` (STRING, UTF-8), `max_bytes` (16 MiB; larger fails), `required` (default true; false: a missing file gives null). | BYTES (a BLOB_REF with `binary_as: blob`) or STRING (needed) |
| `stat` | Looks the file up. | an object `{path, name, size, modify_time, etag}`, null when missing (needed) |
| `list` | Lists the folder `path` (`""`: the root): `recursive`, `include` / `exclude` globs (relative to the folder), `max_entries` (1000; more fails). By path. | a list of `stat`'s objects (needed) |
| `write` | Writes the field `from` (BYTES, STRING or BLOB_REF; a dot path) as the file, whole. `if_exists`: `overwrite` (default), `skip`, `fail`, `unique`. | the path written; null when skipped |
| `delete` | Deletes the file (a missing one is fine). | whether it was there |
| `copy` | Copies the file to `to` (a template). `if_exists`. | the path written; null when skipped |
| `move` | Moves the file to `to`. `if_exists`. | the path written; null when skipped |

The node's input is `in_schema` (the fields the paths and writes read); its
output is that plus the steps' outputs. The configurator works them out and
checks that every field a template reads is text or a number, and that
`write`'s `from` is BYTES, STRING or BLOB_REF.

## Blobs

`binary_as` (default `bytes`) says how a `read`'s contents are declared and
made: `bytes` puts them in the event; `blob` puts them in the server's blob
store and the event carries a reference (`BLOB_REF`), which the nodes after
it read only where they use the bytes. Worth it for large files, which
otherwise travel in every event (and every queue) on the way. `max_bytes`
applies either way. A `read` with `as_text` stays a STRING.

A `write` takes BYTES, STRING or a BLOB_REF in `from`, whatever its schema
says (an unmapped edge passes values as their producer made them); a
reference is read from the blob store before the file is written.

On an object store, a copy goes through a file in the node's folder
(`.flwrs-file-ops/`), and large files are uploaded in parts; a move is a copy
and a delete.

## Delivery

A step that fails stops the steps after it; the ones before it stay done. A
failure that may pass (the network, a busy store, a full disk) is a retryable
NACK, so the hub sends the event again and every step runs again. Any other
(a missing file, a missing field, `if_exists: fail`, a file too large) goes
by `on_error`. A blob that can't be read or made because of the connection
to the server is a retryable NACK too; one the server refuses (gone, too
large) goes by `on_error`.

| `on_error` | |
|---|---|
| `nack` (default) | The event is refused for good (the error catch reports it). |
| `drop` | Left out, logged (at most once a minute). |
| `emit` | Sent on with `error_field` (default `file_error`) set to why: route it with an edge's `when`. |

Steps aren't atomic, and a redelivered event runs them again: a `write` with
`overwrite` writes the same file, but a `move` finds its file gone the
second time. Order steps so a repeat is harmless (a `move` last, or `required:
false` reads).

## Configuring

The configurator sets `schemas` (in and out) and `reservations` (an object
store's URL, which the server reserves). Its pre-flight check (before a scene
starts) opens and lists an object store, or checks that an absolute local
root is a folder; a missing folder may be a mount not there yet, so the check
is tried again.

# File sink

Writes what it receives to files, at paths made from each event: one file
per event, appended to one by one, or batches of records written together
(CSV, JSON, XML, YAML, MessagePack, spreadsheets, Parquet, Avro, Protobuf).

Files go to a **location**: a folder on this machine, or an object store
(S3 and S3-compatible services, Google Cloud Storage, Azure Blob Storage),
with the same settings as the file source (SFTP and FTP may follow).

## Where

| Setting | |
|---|---|
| `location` | `{"type": "local", "root": "/data/out"}`: the folder (relative: in the node's folder, made if missing). |
| | `{"type": "s3", "bucket": "b", "prefix": "out"}`: S3 or an S3-compatible service (`provider`: `aws` (default), `r2` (`account_id`), `b2`, `wasabi`, `spaces` (`region`), `minio`, `custom` (`endpoint`); `region`, `endpoint`, `path_style`, `conditional_writes`; `auth`: `key` (`access_key_id` and the secret) or `identity`; unset: the key if there is one, else what the environment (`AWS_*`) or the machine has). |
| | `{"type": "gcs", "bucket": "b", "prefix": "out"}`: Google Cloud Storage (`endpoint` for an emulator). |
| | `{"type": "azure", "account": "a", "container": "c", "prefix": "out"}`: Azure Blob Storage (`auth`: `identity` (default), `key`, `sas`, `client_secret` with `client_id` and `tenant_id`; `endpoint`). |
| `location_secret` | A secret, given to the plugin in an environment variable (never on its command line): S3's secret access key; Azure's account key, SAS token or client secret. Not needed with S3's `auth` `identity`: the IAM role of the pod, task or machine the server runs on. |
| `location_credentials` | An uploaded GCS service account key (JSON). Without one: `GOOGLE_APPLICATION_CREDENTIALS`, or the instance's. |
| `location_ca` | An uploaded PEM file: CAs an object store's certificate is checked with, besides the system's. |
| `path` | The file's path below the root, a template made from each event. |
| `timezone` | The time zone of `{time}` (default UTC). |

`path` placeholders:

| | |
|---|---|
| `{device}`, `{a.b}`, `{items[0]}` | A payload field (text, a number, a boolean, a time); a missing one refuses the event |
| `{device\|unknown}` | … or this when it's missing or null |
| `{time}`, `{time:%Y/%m/%d}` | The event's create time (when it entered the hub), in `strftime` form; `{time}` is `20260301T102000Z` |
| `{event_id}`, `{trace_id}`, `{node_id}` | The event's ids, the node's id |
| `{ulid}` | A new ULID |
| `{{`, `}}` | Braces |

What a field gives is cleaned to one safe path segment (`/` and `..` can't
climb out of the root), so `{device}` can't become a folder of its own.

The node **reserves its root**: while it runs, no other node may read or
write in it, or in a folder (or prefix) that contains it or that it contains.
An object store's root is reserved by its URL, which the configurator sets
(`reservations`). To hand records from one scene to another, use a tunnel,
not a shared folder.

## What

`write: content` (default): a field's bytes as they are: `field` (default
`content`), BYTES, or STRING with `as_text`. The node's input is that field
plus the top-level fields the path reads (as text).

`binary_as: blob` declares the content field a blob reference (`BLOB_REF`)
instead of BYTES: the bytes stay in the server's blob store until the node
reads them to write the file, so a large file doesn't travel in the event
(or wait in its queue) on the way. Whatever it declares, the node takes
BYTES, STRING or a blob reference in the field (an unmapped edge passes
values as their producer made them). With `as_text` the field is STRING
and `binary_as` isn't set.

`write: record`: the event is a record, encoded in `format` with its options
(`csv`, `xml`, `spreadsheet`, `parquet`, `avro`, `protobuf`, `proto_files`:
as for the codec transform; `json_lines`: JSON one value per line). The
records' fields are the node's input: `record_schema`, else the format's own
schema (Avro, Protobuf), else inferred by the configurator from an uploaded
`sample` file. Every field the path reads must be one of them.

## How

| `mode` | |
|---|---|
| `per_event` (default) | A file per event, written whole: a temporary file, then renamed, so readers never see half a file. `if_exists`: `overwrite` (default), `skip`, `fail` (the event is refused) or `unique` (`name-1.ext`, `name-2.ext`, …). |
| `append` | Each event added to its file, synced before it's acknowledged. Content (with `separator` after each, e.g. a line end), or records in a format that appends: `json_lines`, CSV (the header when the file is new), MessagePack, YAML. Up to `max_open_files` (64) files are kept open. Local files only: objects are written whole. |
| `batch` | Records collected per file (per rendered path) and written together, as one document (a CSV, a Parquet file, a JSON list, …), once a batch holds `max_records` (10 000) records or `max_bytes` (64 MiB, counted as JSON), or `max_age` (`1m`) after its first record. Written like `per_event`, with `if_exists` (`unique` for paths that repeat, such as `{time:%Y%m%d%H}.parquet`). |

In batch mode an event is **acknowledged once spooled**: its record is
written (and synced) to a spool file in the node's folder
(`.flwrs-file-sink/`). Spooled batches survive a crash or a restart and are
written in time; open batches are written when the node stops. A batch that
can't be written for now (a full disk) is tried again every 5 s, new records
joining it; one that never can be (`if_exists: fail` with the file there, a
record the format can't hold) is kept in `.flwrs-file-sink/failed/` and logged.
In a cluster the spool stays with the server: a scene moved elsewhere stops
the node gracefully first, so its batches are written; only after a crash
does a batch wait there until the node runs on that server again.

On an object store, a batch's file of 16 MiB or more is uploaded in parts,
and what's uploaded is noted beside its spool file: an upload cut off (the
network, a restart) goes on from the last part done, as long as no record
joined the batch meanwhile. Writes that mustn't replace an object
(`if_exists` other than `overwrite`) are conditional where the service
supports it (`conditional_writes`), else it looks first.

## Delivery

At least once: an event is acknowledged once written (or spooled). A failure
that may pass (a full disk, an I/O error) is a retryable NACK, so the hub
sends the event again; one that won't (a missing field, a path that can't be
made, `if_exists: fail`) is final. A blob that can't be read because of the
connection to the server is retryable; one the server refuses (gone) is
final. A redelivered event is written again:
`per_event` with `overwrite` writes the same file, `append` adds it twice.
Events are written one at a time, in order.

## Configuring

The configurator sets `in_schema` from the settings, and `reservations`. Its
pre-flight check (before a scene starts) opens and lists an object store
(unreachable: tried again; refused credentials or a missing bucket: a
problem), or checks that an absolute `root` is a folder this machine can
write in; a missing one may be a mount not there yet, so the check is tried
again.

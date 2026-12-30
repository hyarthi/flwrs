# File source

Reads files and turns them into events: when they appear (the folder is
watched), on a schedule, or once. An event can hold a file's metadata, its
content, one line (files are followed as they grow, like `tail -f`), or one
record streamed from the file's format: CSV, JSON, XML, YAML, MessagePack,
spreadsheets, Parquet, Avro or Protobuf. Large files are read record by
record, so a file can be far larger than an event.

Files are on a **location**: a folder on this machine, or an object store
(S3 and S3-compatible services, Google Cloud Storage, Azure Blob Storage),
with the same settings around them (SFTP and FTP may follow).

## Where

| Setting | |
|---|---|
| `location` | `{"type": "local", "root": "/data/in"}`: the folder (relative: in the node's folder, made if missing). `follow_links`: symbolic links are followed, also out of the folder (else they're left out). |
| | `{"type": "s3", "bucket": "b", "prefix": "in"}`: S3 or an S3-compatible service (`provider`: `aws` (default), `r2` (`account_id`), `b2`, `wasabi`, `spaces` (`region`), `minio`, `custom` (`endpoint`); `region`, `endpoint`, `path_style`, `conditional_writes`; `auth`: `key` (`access_key_id` and the secret) or `identity`; unset: the key if there is one, else what the environment (`AWS_*`) or the machine has). |
| | `{"type": "gcs", "bucket": "b", "prefix": "in"}`: Google Cloud Storage (`endpoint` for an emulator). |
| | `{"type": "azure", "account": "a", "container": "c", "prefix": "in"}`: Azure Blob Storage (`auth`: `identity` (default), `key`, `sas`, `client_secret` with `client_id` and `tenant_id`; `endpoint`). |
| `location_secret` | A secret, given to the plugin in an environment variable (never on its command line): S3's secret access key; Azure's account key, SAS token or client secret. Not needed with S3's `auth` `identity`: the IAM role of the pod, task or machine the server runs on. |
| `location_credentials` | An uploaded GCS service account key (JSON). Without one: `GOOGLE_APPLICATION_CREDENTIALS`, or the instance's. |
| `location_ca` | An uploaded PEM file: CAs an object store's certificate is checked with, besides the system's. |
| `recursive` | Files in its subfolders too. |
| `include`, `exclude` | Globs on a file's path below the root: `*` within a folder, `**` across folders, `?`, `[…]`, `{a,b}`. No include: every file. Excludes win. Files whose names start with `.flwrs-` are never read. |

The node **reserves its root**: while it runs, no other node may read or
write in it, or in a folder (or prefix) that contains it or that it contains
(the server refuses to enable a scene that would). An object store's root is
reserved by its URL (`s3://host/bucket/prefix`), which the configurator sets
(`reservations`). To hand records from one scene to another, use a tunnel,
not a shared folder.

## When

| `trigger` | |
|---|---|
| `watch` | As files change (the OS's notifications), and every `interval` besides (notifications can be lost). Local files only: the default for them. |
| `interval` | Every `interval` (default `1m`; `30s`, `5m`, `1h30m`), the first look at start. The default for object stores (listed each time). |
| `cron` | On the `cron` pattern (5 fields, or 6 with seconds first) in `timezone` (default UTC). |
| `once` | Once when the node starts, then nothing (also after a reconnect). |

Each look is a **run**. Its events carry `run_id` (a ULID), `run_time`,
`count` (the files it reads) and each file's `index` in it. With `run_end`, a
last event (`event_type: run_end`) says the run has read its files.

| `emit` | Which files a run reads |
|---|---|
| `new` (default) | Each file once. |
| `changes` | New files, and files whose size or modify time changed since they were read. |
| `all` | Every file, every run (re-emits the whole folder; `after` must be `keep`). |

`min_age` (default `1s`): a file must be unchanged this long before it's read,
so files still being written wait. Writers that write a temporary name and
rename it when done are safe with `0s`.

What was read is kept across restarts, where `state.backend` says: in
`.flwrs-file-source.db` in the node's folder (`local`, the default; wiping
the folder starts over), by the server (`server`) or in tables of the node's
own in a database (`database`, with `state.database`); the last two move with
the scene to another server of a cluster (see [where a node keeps its
state](../../docs/plugins.md#where-a-node-keeps-its-state)).

## What

| `read` | One event per | Fields |
|---|---|---|
| `metadata` | file | the common fields |
| `content` (default) | file | `content`: BYTES (a BLOB_REF with `binary_as: blob`), or STRING with `as_text`; files over `max_content_bytes` (8 MiB) are errors |
| `lines` | line | `line` (without `\n` / `\r\n`), `line_number` (from 1) |
| `records` | record | `record` (an object, typed by the out schema), `record_index` (from 0) |

Every event has `event_type` (`file`, `line`, `record`, `error`, `run_end`),
`path` (below the root), `name`, `size`, `modify_time`, and the run's fields.

**Content as blobs**: with `binary_as: blob` the content goes into the
server's blob store and the event carries a reference to it (`BLOB_REF`),
which the nodes after it read only where they use the bytes, so a large file
doesn't travel in the event (or wait in queues) on the way. A local file goes
into the store straight from the file, never whole in the plugin's memory;
an object store's file is read as with `bytes`, then stored. Either way
`max_content_bytes` applies (raise it for large files: with blobs the hub's
event size limit doesn't). `as_text` keeps STRING content (no `binary_as`).

**Lines** follow files as they grow: each look reads what was added since.
A file that was replaced (its first bytes differ) or cut short is read from
its start. `start_at: end` skips what a file already holds when it's first
seen (only lines added later). An unfinished last line waits until the file
has been still for `min_age`. `emit` doesn't apply, except `all` (every line
again each run).

**Records** need a `format` (`json`, `yaml`, `msgpack`, `csv`, `xml`,
`spreadsheet`, `parquet`, `avro`, `protobuf`) with its options (`csv`, `xml`,
`spreadsheet`, `parquet`, `avro`, `protobuf`, `proto_files`: as for the codec
transform) and optionally `records_path`. What streams (one record in
memory):

- CSV rows;
- JSON: an array's items, or values one after another (JSON lines), also at
  a `records_path` of keys (`data.items`);
- MessagePack values one after another;
- XML: the elements at `records_path` below the root (`entry`, `channel.item`);
- Avro container files, block by block;
- Parquet files, row group by row group.

The rest (YAML, spreadsheets, Protobuf, XML without a path, paths with an
index) is read whole, up to `max_document_bytes` (64 MiB). A JSON or XML
record may be at most 16 MiB.

On an object store, every format but Parquet streams from the object.
Parquet needs to seek, so the object is downloaded into the node's folder
(`.flwrs-file-source/downloads/`) first; an interrupted download goes on from
where it stopped, as long as the object is unchanged (its ETag), and the copy
is removed once read. Lines are followed the same way: each look reads from
where the last one stopped (a ranged read).

The records' fields come from `record_schema`, else the format's own schema
(Avro's `avro.schema`), else an uploaded `sample` file (the configurator
infers them from its first 1000 records). Each record is fitted to them as
the codec transform fits decoded values (CSV text read as numbers, …).

## Afterwards

`after`: `keep` (default), `delete`, or `move` into `move_to` (a folder below
the root, keeping the file's path below it; a name taken gets `-1`, `-2`, …).
Files in `move_to` aren't read. It happens once every event of the file is
confirmed.

## Errors and delivery

`on_error`: a file that can't be read (missing permissions, not the format, too
large) is logged and passed over (`skip`, the default), or named in an event
with `event_type: error` and `error` (`emit`). Either way it's tried again
once it changes. With `emit`, a record that doesn't fit the record schema is
an error event too (else it's logged and passed over). Errors that may pass
(a full disk, an I/O error, a blob that can't be stored because of the
connection to the server) end the run instead, and it's tried again; a blob
the server refuses (too large, no store) is an error of the file.

Delivery is **at least once**: up to `max_in_flight` (256) events are in
flight, and how far a file was read is recorded (about once a second) up to
the last event the hub confirmed. After a crash or a lost connection, reading
resumes there: a few events may come twice, none are lost. An event the hub
refuses for good is logged and counted as delivered.

## Configuring

The configurator sets `out_schema` from the settings (and the records'
fields), and `reservations`. Its pre-flight check (before a scene starts)
opens and lists an object store (unreachable: tried again; refused
credentials or a missing bucket: a problem), or checks that an absolute
`root` is a folder this machine can read; a missing one may be a mount not
there yet, so the check is tried again.

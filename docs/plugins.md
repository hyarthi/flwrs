# Plugins

The plugins that come with flwrs, and the node types built into the server. Each plugin lives in its own folder under [`plugins/`](../plugins), with a README covering its settings, its payloads and how it behaves; package one with `cargo trellis package plugins/<folder>` and upload the ZIP (see the [README](../README.md#plugin-packages)).

In the web UI's scene editor, the palette lists every installed plugin by its first category. Press `/` on the canvas to search it by name, id or category.

## Sources

| Plugin | Id | What it does |
|---|---|---|
| [Ticker](../plugins/ticker) | `ticker` | Ticks at an interval or on a cron schedule, with a policy for missed ticks. |
| [HTTP source](../plugins/http_source) | `http-source` | Serves an OpenAPI 3.1 API; requests become typed events. Flavours: `-edge` (no Swagger UI), `-server`. |
| [WebSocket source](../plugins/ws_source) | `ws-source` | A WebSocket server typed by an AsyncAPI 3.x document; messages become typed events. |
| [MQTT source](../plugins/mqtt_source) | `mqtt-source` | Turns MQTT messages into events, acknowledged to the broker once the hub has them; shared subscriptions (on several instances of a cluster at once, one shared subscription among them). |
| [Kafka source](../plugins/kafka_source) | `kafka-source` | Apache Kafka records as events, from a consumer group, a share group (Kafka 4.2+) or assigned partitions; offsets committed (share groups: records acknowledged) once the hub has the events; keys, headers and values as bytes or text, or values decoded from JSON, Avro, Protobuf and the codec's other formats (also through a schema registry). On several instances of a cluster at once, the group shares the partitions among them. |
| [NATS source](../plugins/nats_source) | `nats-source` | NATS messages as events: core subjects (wildcards, queue groups; a request's reply subject carried, for a sink to answer), JetStream consumers (acknowledged once the hub has the events, redelivered when it refuses them for now), KV bucket changes and object store objects (their place kept in the node folder, by the server or in a database: `state.backend`); data as bytes or text, or decoded by the codec's formats. |
| [File source](../plugins/file_source) | `file-source` | Reads files from a folder or an object store (S3 and S3-compatible, GCS, Azure Blob Storage) as they appear (watched, or listed on a schedule), on a schedule or once: their metadata, contents, lines (following files as they grow) or records streamed from CSV, JSON, XML, YAML, MessagePack, spreadsheets, Parquet, Avro or Protobuf; files kept, deleted or moved once read; on several instances of a cluster at once, each reads its slots' share of the files. |
| [SQL reader](../plugins/sql_source) | `sql-source` | A SQL query's rows as events (PostgreSQL, MySQL, MariaDB or a SQLite file), run on a schedule, once or on `NOTIFY` (PostgreSQL): every row, the new rows past a cursor column, or the rows that changed; progress kept across restarts; on several instances of a cluster at once, each emits its slots' share of the rows. |
| [SQL changes](../plugins/sql_cdc) | `sql-cdc` | A PostgreSQL, MySQL or MariaDB database's changes as they're committed (PostgreSQL: logical replication through a publication and a slot; MySQL / MariaDB: the binary log, read as a replica): rows inserted, updated and deleted, tables truncated, with the old and new rows; each sent at least once, the position handed on once the hub confirmed them. |
| [Serial source](../plugins/serial_source) | `serial-source` | A serial port's messages as bytes, or decoded by a [packet schema](serial-packet-schema.md) with message types. Local and remote (`serial-source-remote`) flavours. |
| [Vision source](../plugins/cv_source) | `cv-source` | A graph of ONNX models on a camera (USB, built-in, CSI through V4L2 or libcamera), an IP camera (RTSP, H.264 / H.265), a GStreamer pipeline, a video or an image folder, with tracking, rules and Lua. |

## Transforms

| Plugin | Id | What it does |
|---|---|---|
| [Script transform](../plugins/script_transform) | `script-transform` | Runs a Lua script per event; keyed state, changed exactly once. |
| [File operations](../plugins/file_ops) | `file-ops` | Runs file operations per event at paths made from it: read, stat, list, write, delete, copy, move, in a folder or an object store (S3, GCS, Azure); results added to the event. |
| [Key-value store](../plugins/kv) | `kv` | Reads and writes a key-value store (a SQLite file, or Redis / Valkey: standalone, Sentinel, Cluster) per event: lookups, counters, seen-before checks, last values; atomic and exactly once. |
| [SQL query](../plugins/sql_transform) | `sql-transform` | Runs a SQL statement per event (PostgreSQL, MySQL, MariaDB or a SQLite file) with the event's fields as parameters, and adds its rows: the first row's columns, all rows, an event per row, or the count of rows changed. |
| [NATS request](../plugins/nats_request) | `nats-request` | Sends each event as a NATS request and outputs the reply (its data, headers and time) with fields kept from the event; requests and replies as bytes or text, or encoded and decoded by the codec's formats; no responders or a timeout refused for a retry. |
| [Codec](../plugins/codec) | `codec` | Decodes JSON, YAML, MessagePack, CSV, XML, spreadsheet (XLSX, XLS, ODS), Parquet, Avro or Protobuf documents (also through a schema registry) into typed records (one event each, if asked), or encodes values into documents; schemas from a sample, a declaration or a JSON Schema, with an optional validate step. |
| [Validate](../plugins/validate) | `validate` | Checks events against a JSON Schema (ranges, patterns, enums, required fields, formats) and refuses, drops or annotates the ones that fail; the schema can also type the node. |
| [Crypto](../plugins/crypto) | `crypto` | Steps on payload fields: SHA-2 hashes and checksums, HMAC signing and webhook signature checks (GitHub, Slack style), AES-256-GCM / ChaCha20-Poly1305 encryption, gzip / zstd / brotli / LZ4 / Snappy compression, hex and base64. |
| [Accumulator](../plugins/accumulator) | `accumulator` | Per-key aggregates over tumbling, hopping or session windows (Lua `init` / `step` / `finish`), timers and scheduled outputs. |
| [Serial transform](../plugins/serial_transform) | `serial-transform` | Commands in, the device's replies out, its unsolicited messages as events. Local and remote (`serial-transform-remote`) flavours. |

### Flow control (presets)

Ready-made nodes with plain settings, no code: each runs the accumulator, and its configurator writes the accumulator's Lua from the settings (shown read-only under *Generated*). Listed in the palette's *Flow* category. Routing by condition (a switch) and templates are edge mapping features, not nodes (`when` and `template` rules; see the [README](../README.md)).

| Plugin | Id | What it does |
|---|---|---|
| [Delay](../plugins/delay) | `delay` | A fixed delay, a rate limit (queue or drop, per group) or a debounce. |
| [Dedupe](../plugins/dedupe) | `dedupe` | Drops an event whose key (a field, or the whole payload) was seen within a time. |
| [Split](../plugins/split) | `split` | One event per element of an array, with its position. |
| [Join](../plugins/join) | `join` | Collects events per group into one with a list: by count, a count field, or a timeout. |
| [Trigger](../plugins/trigger) | `trigger` | A watchdog for silence (alarm and recovery), or a trigger with a timed second output. |

## Sinks

| Plugin | Id | What it does |
|---|---|---|
| [Debug sink](../plugins/debug_sink) | `debug-sink` | Keeps the events it receives in rotating SQLite files, to look through, search and watch in the web UI. |
| [HTTP sink](../plugins/http_sink) | `http-sink` | Sends an HTTP request per event. |
| [HTTP push sink](../plugins/http_push_sink) | `http-push-sink` | Broadcasts events to subscribers over Server-Sent Events and long polling, with replay. |
| [WebSocket sink](../plugins/ws_sink) | `ws-sink` | Sends each event as a WebSocket message; acknowledged when written, or when the server replies. |
| [WebSocket push sink](../plugins/ws_push_sink) | `ws-push-sink` | Broadcasts events to connected WebSocket clients, with replay. |
| [MQTT sink](../plugins/mqtt_sink) | `mqtt-sink` | Publishes each event to an MQTT broker (MQTT 5 or 3.1.1), acknowledged once the broker has it. |
| [Kafka sink](../plugins/kafka_sink) | `kafka-sink` | Writes each event as an Apache Kafka record (topic, key, partition, headers, timestamp), with the idempotent producer or in transactions, acknowledged once the brokers have it; values as bytes or text, or encoded by the codec's formats. |
| [NATS sink](../plugins/nats_sink) | `nats-sink` | Sends each event to NATS: a core publish, a reply to a request, a request (acknowledged on its reply), a JetStream publish (deduplicated by event id), a KV write (put, create, update at a revision, delete, purge) or an object store put; data as bytes or text, or encoded by the codec's formats. |
| [File sink](../plugins/file_sink) | `file-sink` | Writes files, in a folder or an object store (S3 and S3-compatible, GCS, Azure Blob Storage), at paths made from each event: one per event (atomically), appended to, or batches of records (CSV, JSON lines, Parquet, Avro, …) rolled by count, size and age, spooled until written; large uploads resume where they stopped. |
| [SQL writer](../plugins/sql_sink) | `sql-sink` | Writes events to a SQL database (PostgreSQL, MySQL, MariaDB or a SQLite file): rows of a table inserted, upserted or deleted, or a statement per event, in batches of one transaction (a refused event fails alone). |
| [Serial sink](../plugins/serial_sink) | `serial-sink` | Writes events to a device as commands, encoded by the packet schema or Lua, acknowledged by the device's reply. Local and remote (`serial-sink-remote`) flavours. |

## Where a node keeps its state

The plugins that remember something per node (the script transform, the accumulator and its presets, the kv transform, the file source, the SQL source, the change stream's MySQL / MariaDB position and the NATS source's KV and object store watches) let each node choose where with its `state.backend` setting (the kv transform: its `backend`):

| Backend | Where | When the scene moves to another server of a cluster |
|---|---|---|
| `local` (the default) | A file in the node's folder. The fastest. | The node starts over (its state stays behind): lossy. The scene check flags such nodes and keeps rebalancing from moving them, except the NATS source's KV and object store watches, which aren't flagged yet. |
| `server` | The server's state store (`[plugins] state_store`, [configuration](configuration.md)). Nothing to set up. | It goes with the node. Each read and write is a round trip through the hub, so it costs more under load than the other two. |
| `database` | Tables of the node's own (a set per node, so nodes don't slow each other down) in a PostgreSQL or MySQL / MariaDB database: `state.database` names the connection (as the SQL plugins' `connection`), the `schema` (the database, for MySQL) and whether it may be made (`create_schema`, default true; else a missing one is a pre-flight problem). Its password is the `state_password` secret, its TLS files the `state_tls_ca` / `state_tls_cert` / `state_tls_key` uploads. | It goes with the node, as long as every server reaches the database. A node that has moved can't write over its successor's state (each commit checks the node's ownership epoch). |

A node's tables are named after its id (`state.database.name` overrides that, e.g. for remote nodes sharing a remote id). Removing a node doesn't drop them: that's the database's administrator's job. Changing a node's backend starts its state over: nothing is copied from one place to the other (the save that changes it says so, and so does the draft's check). The kv transform's keys follow the same rules, so they're the node's alone; nodes that share keys use Redis.

## Built into the server

These run inside the server: nothing to install, and they can't be upgraded or deleted. They're listed with the plugins (in the palette's *Flow* category).

| Node type | Id | What it does |
|---|---|---|
| Tunnel sink | `flwrs.tunnel-sink` | Publishes the events it receives under a broadcast id (unique on the server), to every tunnel source with that id, in this scene or others, on this instance or others in a cluster. Declares the events' payload schema and the transport: push (to the sources running) or a log in a store (each source reads it from its own place). |
| Tunnel source | `flwrs.tunnel-source` | Emits the events of the tunnel sink with its broadcast id, through its own edges: a scene's events can feed other scenes, or another part of the same one. From a log, it starts from now or the log's start (`start_from`), then reads on from its place. |
| Error catch | `flwrs.error-catch` | Turns failures in its scene into events: dead letters, mapping errors and plugin errors (and, when asked, dropped events and node failures), from every node or chosen nodes and groups. A failed event's trace goes on, and its payload comes along as JSON. |

Any node with an output can also be sent test events (**inject**), once or on a repeat, from its node window or the API; that's a server feature, not a node type.

## Other languages

[`examples/plugins/`](../examples/plugins) has minimal, unsupported demo plugins (HTTP sinks in Python, Go, TypeScript and Java). Writing your own: see the [README](../README.md#writing-a-plugin), the [plugin protocol](protocol.md) and the [plugin specification](plugin-spec.md).

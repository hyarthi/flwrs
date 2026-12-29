# NATS sink

Sends each event to [NATS](https://nats.io), in one of six modes:

| Mode | Sends | The event is acknowledged |
|---|---|---|
| `publish` | a core message to a subject | once the server has it (a round trip), or once written (`fire_and_forget`) |
| `jetstream` | a message to a stream, its id the event id | once the stream stored it |
| `kv` | a KV write: put, create, update (at a revision), delete, purge | once written |
| `object` | an object store put | once the object is stored |
| `reply` | the answer to a request (the event's `reply` subject, e.g. from the NATS source) | as `publish` |
| `request` | a request | once it's answered |

Data is the event's `data` field: bytes (BYTES), text (`as_text`: STRING), a blob
(`binary_as: blob`: BLOB_REF), or a typed record encoded by a **codec** (the codec
plugin's formats: JSON, YAML, MessagePack, CSV, XML, Avro, Protobuf, also through a
schema registry). The node's in schema is written by the plugin's configurator from
these settings.

**Blobs.** With `binary_as: blob` (default `bytes`; not with `as_text` or a codec),
`data` is declared a blob reference: large data stays in the server's blob store
until the sink reads it. Whatever it declares, data that comes as a blob reference
is read from the hub before it's sent, in every mode; the object store (which sends
an object in chunks) suits large blobs best. In the other modes a blob larger than
the server takes in a message (its `max_payload`) is refused for good before it's
read. A read that may work later is NACKed retryably, a blob the hub no longer has
for good.

## Settings

The connection (group *NATS connection*): `url` (servers, comma-separated),
`user` + `password` (secret, `NATS_PASSWORD`), `token` (secret, `NATS_TOKEN`),
`nkey_seed` (secret, `NATS_NKEY_SEED`), `credentials` (a `.creds` file, upload),
`tls` (`auto`, `required`, `first`), `tls_ca`, `tls_cert`, `tls_key` (uploads),
`connect_timeout_ms`, `api_timeout_ms`. One way of signing in at most.

| Setting | Modes | Meaning |
|---|---|---|
| `subject` | publish, jetstream, request | the subject, unless the event names one |
| `allowed_subjects` | publish, jetstream, request | the subjects an event's `subject` may name (wildcards); empty: events can't name one |
| `headers` | all but kv | headers every message carries (name → value or values) |
| `allow_duplicates` | jetstream | no message id from the event id (default off: a redelivered event is stored once, within the stream's duplicate window) |
| `expected_stream` | jetstream | the stream the subject must belong to |
| `bucket` | kv, object | the KV bucket or object store |
| `key` | kv | the key, unless the event names one |
| `operation` | kv | `put` (default), `create`, `update`, `delete`, `purge`, unless the event names one |
| `name` | object | the object's name, unless the event names one |
| `request_timeout_ms` | request | how long to wait for the reply (5 s) |
| `fire_and_forget` | publish, reply | acknowledge once written to the connection |
| `as_text` | all | data as text |
| `binary_as` | all | `bytes` (default) or `blob`: data declared a blob reference (without a codec) |
| `max_in_flight` | all | events sent at once (64); 1 keeps them in order |
| `codec` | all | the codec plugin's settings but `mode`, `input`, `output`, `keep`, `schemas` (the plugin encodes the record in `data`); its files are the uploads `codec_sample`, `codec_proto_files`, `codec_registry_ca`, and `codec_registry_secret` (env `CODEC_REGISTRY_SECRET`) |

The events' fields, by mode (all optional but what the mode needs):

- publish, request: `subject`, `headers` (name → values), `data`;
- jetstream: also `msg_id` (instead of the event id) and `expected_last_sequence`
  (the stream's last sequence must be this, else the event is refused for good);
- kv: `key`, `operation`, `revision` (for `update`; for `delete` and `purge` if
  given), `data`;
- object: `name`, `description`, `metadata` (name → text), `headers`, `data`;
- reply: `reply` (the request's reply subject), `headers`, `data`.

## Delivery

An event is acknowledged to the hub once its message is sent by its mode's rules.
Failures that may pass are NACKed **retryably**, so the hub sends the event again
later (within its delivery attempts): not connected to the server, no answer in
time, a stream or bucket the server doesn't have yet, a request nobody answers or
answered with a service error (`Nats-Service-Error` header). Failures that won't
pass are NACKed for good: a subject outside `allowed_subjects`, a wrong
`expected_last_sequence`, a `create` of a key that has a value, an `update` at
another revision, a message over the server's size limit, data the codec can't
encode, a blob the hub no longer has.

A redelivered event may be sent twice in `publish`, `reply`, `kv` and `object`
modes; in `jetstream` mode the event id makes the stream keep it once.

The sink runs on every instance of a spread scene: each sends the events it gets.

## Tracing

When the server records the event's trace ([`[telemetry.traces]`](../../docs/configuration.md#telemetrytraces)), the message or object carries it on in a header named `traceparent` (W3C Trace Context); key-value entries have no headers. A `traceparent` the event itself brings stays, unless it's of the same trace.

## Pre-flight check

Before a node starts, its configurator checks that the settings still give the
configured in schema, that the server answers (else: retry later) and that the
bucket or the expected stream exists (else: a problem to fix).

NATS and the NATS logo are trademarks of The Linux Foundation (CNCF).

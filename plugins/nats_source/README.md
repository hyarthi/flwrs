# NATS source

Turns [NATS](https://nats.io) messages into events. It reads in one of four modes:

| Mode | Reads | Delivery |
|---|---|---|
| `core` | subscriptions to subjects (wildcards), optionally in a queue group | at most once |
| `jetstream` | a stream through a pull consumer (durable or ephemeral) | at least once |
| `kv` | a KV bucket's changes (puts, deletes, purges) | at least once |
| `object` | an object store's objects (metadata, or their content too) | at least once |

Data comes as bytes (`data`, BYTES), as text (`as_text`: STRING), or decoded by a
**codec**: the codec plugin's formats (JSON, YAML, MessagePack, CSV, XML, Avro,
Protobuf, also through a schema registry) turn `data` into a typed record (an
OBJECT in `data`, the message's other fields beside it). The node's out schema is written by the plugin's
configurator from these settings.

A message header named `traceparent` (W3C Trace Context), in core and JetStream mode, goes along with the event, so a server that traces events ([`[telemetry.traces]`](../../docs/configuration.md#telemetrytraces)) continues the publisher's trace.

## Settings

The connection (group *NATS connection*):

| Setting | Meaning |
|---|---|
| `url` | the servers, comma-separated (`nats://host:4222`, `tls://…`) |
| `user` + `password` | user name and password (the password a secret, `NATS_PASSWORD`) |
| `token` | a token (secret, `NATS_TOKEN`) |
| `nkey_seed` | an NKey seed (secret, `NATS_NKEY_SEED`) |
| `credentials` | a `.creds` file (upload): a JWT and its NKey |
| `tls` | `auto` (TLS when the server asks for it or the URL says `tls://`), `required`, `first` (TLS before the server's greeting) |
| `tls_ca`, `tls_cert`, `tls_key` | the server's CA, a client certificate and its key (uploads); without a CA the usual public roots |
| `connect_timeout_ms`, `api_timeout_ms` | 10 s each |

One way of signing in at most: a token, an NKey seed, a credentials file or a user
name (with a password).

**Core** (`mode: core`): `subjects` (`*` stands for one token, `>` at the end for
the rest), `queue_group`. Events: `subject`, `reply` (a request's reply subject:
a sink in `reply` mode answers it), `headers` (name → values), `receive_time`,
`data`.

**JetStream** (`mode: jetstream`): `stream`; `consumer` (a durable consumer's name,
default `flwrs-<node id>`), `ephemeral` (a consumer the server names, dropped five
minutes after it's last used), `bind` (use a consumer someone else made, as it is);
for a consumer the plugin makes: `filter_subjects`, `deliver` (`all`, `last`,
`new`, `by_start_sequence` + `start_sequence`, `by_start_time` + `start_time`,
`last_per_subject`; where a new consumer starts), `ack_wait_ms` (30 s),
`max_deliver`, `max_ack_pending` (1000), `nak_delay_ms` (1 s). A durable
consumer's settings are updated at each start. Events: `subject`, `headers`,
`stream`, `consumer`, `stream_sequence`, `consumer_sequence`, `delivered` (1 the
first time), `pending`, `timestamp` (when the stream stored it), `receive_time`,
`data`.

**KV** (`mode: kv`): `bucket`, `keys` (as subjects; default all), `start`
(`current`: each key's latest value, then changes; `history`: everything the bucket
keeps; `new`: changes only), `ignore_deletes`. Events: `bucket`, `key`,
`revision`, `operation` (`put`, `delete`, `purge`), `timestamp`, `receive_time`,
`data` (null for deletes).

**Object store** (`mode: object`): `bucket`, `start`, `ignore_deletes`, `emit`
(`metadata`, or `content`: the object's bytes in `data` up to `max_object_bytes`,
16 MiB; larger ones come without). Events: `bucket`, `name`, `description`,
`size`, `chunks`, `digest`, `modified`, `deleted`, `metadata`, `headers`,
`revision`, `timestamp`, `receive_time` (+ `data`).

Also: `as_text`, `max_in_flight` (256: events sent and not confirmed yet), and
`codec` (the codec plugin's settings but `mode`, `input`, `output`, `keep`,
`schemas`, which the plugin fills in: it decodes `data` into `data` and keeps the
message's other fields; its files are the uploads `codec_sample`, `codec_proto_files` and
`codec_registry_ca`, the registry's secret `codec_registry_secret`, env
`CODEC_REGISTRY_SECRET`). With `records: split` a message makes an event per
record. Data that doesn't decode goes by the codec's `on_error`.

## Delivery

- **core**: NATS keeps nothing; a message is emitted as it comes, and messages that
  arrive while the plugin isn't connected to the server are lost.
- **jetstream**: a message is acknowledged once the hub confirmed every event it
  made. Refused by the hub for now (a full queue) or with the hub gone, it's NAKed
  and comes again after `nak_delay_ms`; refused for good, it's terminated (not
  delivered again) with a WARN. A message whose events never get an answer (the
  plugin killed) comes again after `ack_wait_ms`.
- **kv / object**: the plugin keeps its place, the last revision whose events the
  hub confirmed (written at most once a second while it moves, and when a watch
  ends or the plugin stops; changing the bucket or keys starts over). After a
  restart, or after the hub refused something for now, it goes on from there, so a
  change may come twice, never not at all (within what the bucket keeps).

  Where the place is kept is `state.backend`'s: in `.flwrs-nats-source.json` in
  the node's folder (`local`, the default; wiping the folder starts over), by the
  server (`server`) or in tables of the node's own in a database (`database`, with
  `state.database`: PostgreSQL or MySQL / MariaDB; its password `state_password`,
  TLS files `state_tls_ca`, `state_tls_cert`, `state_tls_key`). The last two move
  with the scene to another server of a cluster (see [where a node keeps its
  state](../../docs/plugins.md#where-a-node-keeps-its-state)); with `local`, a
  moved watch starts over by `start`, so `local` is lossy in a cluster. The
  scene's check and the Cluster page don't say so yet for this plugin: they
  count a KV or object watch on `local` as moving without loss, and
  rebalancing may move it. Use `server` or `database` where a watch must keep
  its place across moves. Core and JetStream nodes keep no place of their own
  (`state` is refused for them): a JetStream consumer's is on the NATS server,
  so they move without losing anything.

## On several instances

In a partitioned scene the node runs on one instance (manifest `partitioning:
one_host`). Set it to run on every host (the node's *Runs on*), or give it several
replicas in a cool scene, and each instance runs a copy:

- core: they join one queue group (`flwrs-<node id>` unless `queue_group` is set),
  so each message goes to one of them;
- jetstream: they share the durable consumer (an ephemeral one is refused), so each
  message goes to one of them;
- kv and object watches can't be shared: every host is refused for them. In a
  partitioned or a cool scene they run on one instance at a time, with
  `state.backend: server`, so that the next one goes on from their place.

## Pre-flight check

Before a node starts, its configurator checks that the settings still give the
configured out schema, that the server answers (else: retry later) and that the
stream, the bound consumer or the bucket exists (else: a problem to fix), and with
`state.backend: database` that the state database answers and its schema is there
or may be made.

NATS and the NATS logo are trademarks of The Linux Foundation (CNCF).

# Kafka source

Turns [Apache Kafka](https://kafka.apache.org/) records into events. It reads
as a member of a **consumer group**, a **share group** (Kafka 4.2+), or the
**partitions** you list, and commits a record only once the hub has its
event.

Apache Kafka and the Kafka logo are trademarks of the Apache Software
Foundation. This plugin isn't endorsed by it.

## Events

| Field | Type | |
|---|---|---|
| `topic` | STRING | The record's topic |
| `partition` | I32 | Its partition |
| `offset` | I64 | Its offset |
| `timestamp` | DATETIME | Its timestamp; null when it has none |
| `timestamp_type` | STRING | `create_time` (the producer's) or `log_append_time` (the broker's) |
| `key` | BYTES (STRING with `key_as_text`) | Null without a key |
| `headers` | ARRAY of `{key, value}` | In order; a key may repeat; a value may be null |
| `receive_time` | DATETIME | When the plugin received the record |
| `value` | BYTES (STRING with `value_as_text`), or the decoded record | Null for a tombstone |

With a `codec`, `value` is the record the codec decoded (and, with
`on_error: emit`, the error field is added). The configurator works out the
node's out schema from the settings.

A record header named `traceparent` (W3C Trace Context) goes along with the event, so a server that traces events ([`[telemetry.traces]`](../../docs/configuration.md#telemetrytraces)) continues the producer's trace.

## Settings

**Connection** (shared with the Kafka sink): `bootstrap` (`host:port`,
comma-separated), `client_id` (default `flwrs-<node id>`),
`connect_timeout_ms`, `request_timeout_ms`; SASL `sasl_mechanism` (`plain`,
`scram_sha256`, `scram_sha512`), `username` and `password` (a secret,
delivered as `KAFKA_PASSWORD`); TLS `tls`, `tls_ca`, `tls_cert` + `tls_key`
(uploaded PEM files; mTLS), `insecure_skip_verify` (development only). TLS is
rustls on aws-lc-rs. Topics are never created.

**Reading:**

- `mode`: `group` (default), `share` or `assign`.
- `topics` (group, share) or `topic_pattern` (group: a regular expression
  matched against whole topic names, also topics made later).
- `partitions` (assign): `[{"topic": "orders", "partitions": [0, 1]}]`.
- `group_id`: the group (assign: where the offsets are kept). Default
  `flwrs-<node id>`.
- `start`: where a partition without a committed offset starts: `earliest`,
  `latest` (default) or `timestamp` with `start_time` (RFC 3339; not for
  share groups).
- `isolation`: `read_committed` (default: records of transactions that
  weren't committed are skipped) or `read_uncommitted`.
- `group_protocol` (mode group): `auto` (default: the consumer protocol,
  KIP-848, where the brokers have it), `consumer` or `classic`;
  `session_timeout_ms` (classic only, 45 000).
- `max_in_flight` (256): records held at once, received and not confirmed
  yet; past it the partitions are paused. `max_poll_records` (500).

**Values:** `key_as_text`, `value_as_text`, and `codec`: the
[codec plugin](../codec/README.md)'s settings for decoding each value: `format`
(`json`, `yaml`, `msgpack`, `csv`, `xml`, `avro`, `protobuf`), its options
(`csv`, `xml`, `avro`, `protobuf`, `registry` for the Confluent framings),
`record_schema`, `records_path`, `validate`, `on_error` (`drop`, the default,
or `emit`) and `error_field`. Its files are settings of their own:
`codec_sample` (a sample value the record's fields are inferred from),
`proto_files`, `registry_ca`, and `registry_secret` (delivered as
`CODEC_REGISTRY_SECRET`).

## Delivery

At least once. Several events are in flight at a time; each record is
settled by its event's confirmation:

- **Groups and assign:** a partition's offset is committed past a record only
  once it and every record before it in the partition were confirmed
  (commits every half second, and when partitions are revoked or the node
  stops). An event the hub refuses for good is skipped with a warning
  (committed), or the partition would stop there forever. A retryable
  refusal, or a lost hub connection, sends the unconfirmed records again.
  After a crash, what wasn't committed is read again.
- **Share groups:** each record is acknowledged on its own: accepted once
  confirmed, rejected when refused for good, released (back to the group,
  for any member) when it couldn't be sent. A poll's records are all
  settled before the next poll. Share groups need Kafka 4.2+ (the brokers'
  `share.version` feature): without it the node fails with a clear message
  (also in its pre-flight check).

A record whose value doesn't decode is dropped with a warning (`on_error:
drop`) or sent with the error (`emit`); a schema registry that doesn't
answer reads the record again later.

A node that stops leaves its group at once. One that crashes keeps its
partitions until its session ends: with the consumer protocol (KIP-848,
`group_protocol: auto` on Kafka 4.0+) the brokers' session timeout (45 s by
default); with `group_protocol: classic`, `session_timeout_ms`.

## On several instances

In a cluster the node runs on every instance running its scene (manifest
`partitioning: every_host`): in `group` and `share` modes the instances are
members of the same group and split the partitions (or share the records);
each instance's member has its own static id. `assign` reads its partitions
alone: it refuses to start on several instances (set the node to run on one
host).

## Pre-flight check

The configurator's pre-flight check connects: brokers that don't answer are
a retryable problem (they may come up), a missing topic or no share groups a
permanent one.

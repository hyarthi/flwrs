# Kafka sink

Writes each event to [Apache Kafka](https://kafka.apache.org/) as a record,
with the idempotent producer or in transactions, and acknowledges the event
once the brokers have it.

Apache Kafka and the Kafka logo are trademarks of the Apache Software
Foundation. This plugin isn't endorsed by it.

## Events

| Field | Type | |
|---|---|---|
| `topic` | STRING | The topic (only without a fixed `topic` setting) |
| `key` | BYTES (STRING with `key_as_text`) | Null: no key |
| `partition` | I32 | Null: by the key's hash (spread without a key) |
| `headers` | ARRAY of `{key, value}` | In order; a key may repeat; a value may be null |
| `timestamp` | DATETIME | Null: when it's sent |
| `value` | BYTES (STRING with `value_as_text`, BLOB_REF with `binary_as: blob`), or a typed record with a codec | Null: a tombstone |

With a `codec`, `value` is a record the codec encodes. The configurator
works out the node's in schema from the settings.

**Blobs.** With `binary_as: blob` (default `bytes`; not with
`value_as_text` or a codec), `value` is declared a blob reference
(`BLOB_REF`): large values stay in the server's blob store until the sink
reads them. Whatever it declares, a value that comes as a blob reference is
read from the hub and written as the record's bytes (a null value is still a
tombstone). A read that may work later is NACKed retryably, a blob the hub no
longer has for good; the brokers' size limit applies as to any value.

## Settings

**Connection** (shared with the Kafka source): `bootstrap` (`host:port`,
comma-separated), `client_id` (default `flwrs-<node id>`),
`connect_timeout_ms`, `request_timeout_ms`; SASL `sasl_mechanism` (`plain`,
`scram_sha256`, `scram_sha512`), `username` and `password` (a secret,
delivered as `KAFKA_PASSWORD`); TLS `tls`, `tls_ca`, `tls_cert` + `tls_key`
(uploaded PEM files; mTLS), `insecure_skip_verify` (development only). TLS is
rustls on aws-lc-rs. Topics are never created.

**Writing:**

- `topic`: the topic every event goes to; left out, each event's `topic`.
- `allowed_topics`: the topics events may name, names or prefixes ending in
  `*` (`audit-*`); an event naming another is refused for good.
- `acks`: `all` (default), `leader` or `none`.
- `idempotence`: `on` (default: the producer's own retries never write a
  record twice; needs `acks: all`) or `off`.
- `compression`: `none` (default), `gzip`, `snappy`, `lz4`, `zstd`.
- `linger_ms`, `batch_bytes`: batching per partition; `delivery_timeout_ms`:
  how long a record may take, retries included.
- `max_in_flight` (64): events produced at once. Records of one partition
  keep the order they were produced in; with more than one in flight, events
  may be produced in a slightly different order than they came: set 1 for
  strict order.

**Transactions:** `transactional` writes events in transactions of up to
`transaction_events` (100), gathered for `transaction_wait_ms` (20) after the
first; each event is acknowledged once its transaction committed. The
transactional id is `flwrs-<node id>` (and the instance's id when the node
runs on several instances): a restarted node's producer fences its previous
one, whose open transaction is aborted. Consumers reading `read_committed`
(the Kafka source's default) see the records once committed.

**Values:** `key_as_text`, `value_as_text`, `binary_as` (`bytes` or
`blob`: how `value` is declared without a codec), and `codec`: the
[codec plugin](../codec/README.md)'s settings for encoding each value:
`format` (`json`, `yaml`, `msgpack`, `csv`, `xml`, `avro`, `protobuf`), its
options (`csv`, `xml`, `avro`, `protobuf`, `registry` for the Confluent
framings), `record_schema`, `validate` and `on_error` (`nack`, the default:
the event is refused; `drop`: acknowledged without a record). Its files are
settings of their own: `codec_sample` (a sample record the fields are
inferred from), `proto_files`, `registry_ca`, and `registry_secret`
(delivered as `CODEC_REGISTRY_SECRET`).

## Delivery

At least once: an event is acknowledged once the brokers have its record
(with `acks: all`, every in-sync replica), or its transaction committed.

- Broker errors that may pass (a broker away, a leader moving, a timeout, a
  fenced or aborted transaction) refuse the event as retryable: the hub
  sends it again.
- Records that can't be written (no topic, a topic not allowed, a negative
  partition, a record too large, not authorized) refuse the event for good.
- A transaction that fails is aborted; its events are refused (retryable),
  but for one refused on its own.

A record written whose acknowledgement was lost (the sink crashed between
the two) is written again when the event comes back: transactions don't
change that, they only keep uncommitted records from `read_committed`
readers.

## Tracing

When the server records the event's trace ([`[telemetry.traces]`](../../docs/configuration.md#telemetrytraces)), the record carries it on in a header named `traceparent` (W3C Trace Context). A `traceparent` the event itself brings stays, unless it's of the same trace.

## On several instances

In a cluster the node runs on every instance running its scene: each writes
the events it gets. With transactions, each instance has its own
transactional id (the node's id and the instance's).

## Pre-flight check

The configurator's pre-flight check connects: brokers that don't answer are
a retryable problem, a missing fixed topic a permanent one.

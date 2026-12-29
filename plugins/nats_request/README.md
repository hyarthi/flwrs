# NATS request

A transform that sends a [NATS](https://nats.io) request for each event and emits
the reply as an event: its data, its headers, the time it came, and the event's
fields it's told to keep (an id to tell replies apart, say). The reply continues the
event's trace.

Data is bytes (BYTES), text (`as_text`: STRING), or a typed record both ways: a
**request codec** encodes the event's `data` record into the request, a **codec**
decodes the reply's data into a record in the output's `data` (the codec plugin's
formats: JSON, YAML, MessagePack, CSV, XML, Avro, Protobuf, also through a schema
registry). The node's in and out schemas are written by the plugin's configurator
from these settings.

## Settings

The connection (group *NATS connection*): `url` (servers, comma-separated),
`user` + `password` (secret, `NATS_PASSWORD`), `token` (secret, `NATS_TOKEN`),
`nkey_seed` (secret, `NATS_NKEY_SEED`), `credentials` (a `.creds` file, upload),
`tls` (`auto`, `required`, `first`), `tls_ca`, `tls_cert`, `tls_key` (uploads),
`connect_timeout_ms`, `api_timeout_ms`. One way of signing in at most.

| Setting | Meaning |
|---|---|
| `subject` | where requests go, unless the event names a subject |
| `allowed_subjects` | the subjects an event's `subject` may name (wildcards); empty: events can't name one |
| `headers` | headers every request carries (name → value or values) |
| `request_timeout_ms` | how long to wait for the reply (5 s) |
| `keep` | the event's fields copied to the output, with their types: `{"fields": [{"key": "id", "type": "U64"}]}` |
| `as_text` | without codecs: data as text, both ways |
| `on_error` | `nack` (default), `drop` or `emit`: see below |
| `error_field` | `on_error: emit`: the field holding the error (`nats_error`) |
| `request_codec`, `codec` | the codec plugin's settings but `mode`, `input`, `output`, `keep`, `schemas`, which the plugin fills in; their files are the uploads `codec_sample`, `codec_proto_files`, `codec_registry_ca`, and `codec_registry_secret` (env `CODEC_REGISTRY_SECRET`), shared by both |

Events in: the kept fields, `subject` (optional), `headers` (optional: added to the
request's), `data`. Events out: the kept fields, `subject` (where the request
went), `headers` (the reply's), `receive_time`, `data` (the reply's), and with
`on_error: emit` the error field. With a codec's `records: split`, a reply makes an
event per record.

## Delivery

Each event's request is sent once its previous one is answered (in order). An
event is acknowledged once its reply's events are out.

- **No responders, no reply in time, or no connection to the server**: the event is
  refused for now (a retryable NACK), whatever `on_error` says; the hub sends it
  again later, within its delivery attempts.
- **A reply with a service's error** (the `Nats-Service-Error` header of the NATS
  service framework), **a subject outside `allowed_subjects`**, or **data a codec
  refuses for good**: by `on_error`: `nack` refuses the event (retryably for a
  service's error, for good otherwise), `drop` leaves it out, `emit` sends an event
  with the error in `error_field`, the kept fields and the subject.

A redelivered event sends its request again: the service sees it twice.

The transform runs on every instance of a spread scene: each sends the requests of
the events it gets.

## Tracing

When the server records the event's trace ([`[telemetry.traces]`](../../docs/configuration.md#telemetrytraces)), the request carries it on in a header named `traceparent` (W3C Trace Context), and the trace shows how long the reply took. A `traceparent` the event itself brings stays, unless it's of the same trace.

## Pre-flight check

Before a node starts, its configurator checks that the settings still give the
configured schemas and that the server answers (else: retry later).

NATS and the NATS logo are trademarks of The Linux Foundation (CNCF).

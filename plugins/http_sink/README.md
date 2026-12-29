# HTTP sink (`flwrs-http-sink`)

A sink that sends an HTTP request for each event. Use it to call webhooks and REST APIs at the end of a workflow, or to hand events from an edge scene to a central one (with an HTTP source there).

## Input

| Field | Type | |
|---|---|---|
| `url` | STRING | Where to send the request. |
| `method` | STRING | `GET`, `POST`, `PUT`, … |
| `headers` | MAP of ARRAY of STRING | Request headers; a header can have several values. |
| `body` | BYTES | The request body (from a mapping, a string becomes its UTF-8 bytes; a blob reference from an unmapped edge is read too). |
| `body_blob` | BLOB_REF | The request body as a reference to the server's blob store, used instead of `body` (an event setting both is refused). Large bodies go this way without the server reading them into the event. A blob's media type becomes the `Content-Type` header when `headers` don't set one. |

An edge mapping usually builds these from the producer's fields, e.g. `{"rules": [{"target": "url", "value": "https://example.com/hook"}, {"target": "method", "value": "POST"}, {"target": "body", "source": "text"}]}`.

## Settings

`launch_args`, all optional:

| Key | Default | Meaning |
|---|---|---|
| `http_timeout_seconds` | `60` | Total time for one request. |
| `http_read_timeout_seconds` | `30` | Time to wait for the response. |
| `http_connect_timeout_seconds` | `30` | Time to connect. |
| `max_concurrent_requests` | `16` | Requests in flight at once (1–1024). Use `1` to keep the events' order. |
| `http_verbose_logging` | `false` | Log connection details. |

## Delivery

Each event is acknowledged once its response arrives with a success status. A network error, a timeout, `408`, `429` or a `5xx` answer is a retryable NACK: the server delivers the event again after the node's `retry_delay_ms`, up to `max_attempts`. An invalid request or another `4xx` is a NACK without retry (the event is dead-lettered). A body blob that can't be read is a retryable NACK when the connection to the server is the cause, else a NACK without retry. So delivery is at-least-once: a request that succeeded but whose answer was lost is sent again.

## Tracing

When the server records the event's trace ([`[telemetry.traces]`](../../docs/configuration.md#telemetrytraces)), the request carries it on in a W3C `traceparent` header, and the trace shows the request (host, status, time). A `traceparent` the event itself brings stays, unless it's of the same trace.

## Tests

`cargo test -p flwrs-http-sink`: unit tests, checks that the CLI flags and the package files agree, and `tests/trellis.rs` (the trellis audit, and `tests/trellis/delivery.test.toml` against a mock HTTP server: 200 → ACK, 503 → retryable NACK, 400 → NACK; `blob.test.toml`: a body from a blob, and an event with both bodies refused).

# flwrs plugin protocol, version 2

Status: **stable**. Version 2 is what flwrs has spoken since its first official release, 0.1.0. It grows by optional capabilities and new fields, which older plugins and servers can ignore ([versioning](#15-versioning-and-compatibility)). Feedback and ideas are welcome in [Discussions](https://github.com/hyarthi/flwrs/discussions).

[flwrs](https://github.com/hyarthi/flwrs) runs workflows ("scenes") made of plugins: **sources** produce events, **transforms** change them, **sinks** consume them. Every plugin is a separate process, written in any language. It talks to the flwrs server (the **hub**) over one TCP connection, using the framing and messages described here.

This document is the contract. The Rust SDK (`flwrs-plugin`) is one implementation of it. A plugin in another language needs only this document, the two `.proto` files in [`plugin/schema/`](../plugin/schema) and a protobuf library.

Contents:

1. [Design goals](#1-design-goals)
2. [Terms](#2-terms)
3. [Processes and connections](#3-processes-and-connections)
4. [Framing](#4-framing)
5. [Messages](#5-messages)
6. [Connection lifecycle](#6-connection-lifecycle)
7. [Data events](#7-data-events)
8. [Flow control](#8-flow-control)
9. [Acknowledgements and delivery](#9-acknowledgements-and-delivery)
10. [Heartbeats](#10-heartbeats)
11. [Payloads and schemas](#11-payloads-and-schemas)
12. [Limits](#12-limits)
13. [Errors and protocol violations](#13-errors-and-protocol-violations)
14. [Security](#14-security)
15. [Versioning and compatibility](#15-versioning-and-compatibility)
16. [Writing a minimal plugin](#16-writing-a-minimal-plugin)
17. [Possible extensions](#17-possible-extensions)
18. [Live feed](#18-live-feed-capability-live_feed)
19. [Event log](#19-event-log-capability-event_log)
20. [Reservations](#20-reservations-capability-reservations)
21. [Redirects](#21-redirects-capability-redirect)
22. [State](#22-state-capability-state)
23. [Fencing a plugin's own store](#23-fencing-a-plugins-own-store)
24. [Slots](#24-slots-capability-slots)
25. [Blobs](#25-blobs-capability-blob_ref)
26. [Distributed tracing](#26-distributed-tracing-capability-tracing)

The key words MUST, MUST NOT, SHOULD and MAY are used as in RFC 2119.

## 1. Design goals

- **Language-agnostic and small.** A minimal plugin in a new language is a few dozen lines on top of a protobuf library: plain TCP, a length-prefixed frame, a handful of messages. Everything beyond that is an optional capability.
- **Light enough for the edge.** The same runtime runs in a data centre and on a Raspberry Pi. No RPC framework, no HTTP/2: the useful parts of those (flow control, keepalive, negotiation) are built into the protocol directly.
- **The hub doesn't decode what it routes.** Routing metadata is in a small fixed header, so the hub can route, queue and forward event bodies as opaque bytes. It decodes a body only when an edge maps its fields.
- **Bounded everything.** Frame sizes, queues and in-flight events all have limits, and a slow consumer slows its producers down instead of filling memory.

Out of scope here: how scenes are configured, and how the hub queues events internally. Those are server features: see [Scenes](scenes.md) and [Event delivery](delivery.md).

## 2. Terms

| Term | Meaning |
|---|---|
| **Hub** | The flwrs server side that plugins connect to. |
| **Plugin** | An executable that speaks this protocol. Its **type** is SOURCE, TRANSFORM or SINK. |
| **Node** | One use of a plugin in a scene. Every connection belongs to exactly one node. |
| **Instance id** | How a plugin identifies its node: the node id (local plugins, passed as `--id`) or the node's `remote_id` (remote plugins). |
| **Producer / consumer** | A plugin that sends data events to the hub (sources, transforms) / receives them from the hub (sinks, transforms). A transform is both. |
| **Data event** | An `Event` frame: the only thing routed along a scene's edges. Everything else is a **system message** between one plugin and the hub. |
| **Frame** | One message on the wire: length, framing version, header, body. |

## 3. Processes and connections

Whoever starts a plugin gives it what it needs to speak the protocol:

```
--id <instance id> --host <hub host> --port <hub port> --log-level <trace|debug|info|warn|error>
```

and its **token**, in the environment variable `FLWRS_TOKEN` (or `--token`). The token is in the environment rather than the arguments because arguments are visible to other users in `ps`.

- **Local** nodes (the default): the hub starts the plugin as a child process, with a fresh token for each launch. How it's started (working directory, the node's own settings as arguments, environment variables and files, output, stopping) is the launch contract in the [plugin specification](plugin-spec.md#5-launching-a-local-plugin), together with packages and manifests.
- **Remote** nodes: an operator starts the plugin, possibly on another machine, with the same arguments pointing at the hub's reachable address, and authenticates it with the node's pre-shared token or with a client certificate ([section 14](#14-security)).

`--host` MAY list several hubs, separated by commas (the instances of a cluster; an IPv6 address bare or in brackets), and `--port` then one port for all of them or one per host, in the same order. A plugin that takes lists tries them in turn when it connects or reconnects, starting with the one it reached last and skipping those that don't answer; it waits a backoff delay ([section 6.5](#65-reconnecting)) only once none answered. A rejection by any of them stops it, as by a single hub. The server always passes one host and one port to the plugins it starts; lists are for operators starting remote plugins. A plugin that doesn't take lists needs one hub per start (a load balancer's address, for instance).

In both cases the plugin opens **one TCP connection** to the hub and keeps it for its whole run. Messages flow in both directions on it. If the connection drops, the plugin reconnects ([section 6.5](#65-reconnecting)).

To stop a plugin, the hub sends `Shutdown` ([section 6.4](#64-shutdown)). A local plugin that doesn't exit is then stopped by the OS ([plugin specification, section 5.4](plugin-spec.md#54-stopping)).

## 4. Framing

Every message is one frame. Integers are little-endian.

```
+------------+---------+------------+------------------------+----------------------+
| packet_len | version | header_len | header                 | body                 |
| u32 LE     | u8 = 2  | u32 LE     | FrameHeader (protobuf) | protobuf, per code   |
+------------+---------+------------+------------------------+----------------------+
             |<---------------------------- packet_len bytes -------------------------->|
```

- **`packet_len`** counts every byte after itself: `1 + 4 + header_len + body length`. It's at least 5.
- **`version`** is the framing version: the layout of this frame. It's `2` for everything in this document. A receiver that gets any other value MUST close the connection: it can't know where the frame ends. This byte lets the frame layout itself change in a later version. The **protocol** version (which messages exist, and the rules for them) is negotiated separately, in the handshake ([section 6.1](#61-handshake)).
- **`header_len`** is the length of the header, at most 4 KiB. It may be 0, since a header with every field at its default encodes to nothing, but a frame without a `code` is invalid.
- **`header`** is a `flwrs.protocol.FrameHeader`. Its `code` says which message the body holds.
- **`body`** is the protobuf encoding of the message type for `code`. It may be empty (a message with every field at its default).

Example: a `Ping` with nonce 1.

```
09 00 00 00   packet_len = 9
02            framing version 2
02 00 00 00   header_len = 2
08 0b         FrameHeader { code: PING (11) }
08 01         Ping { nonce: 1 }
```

Frames don't line up with reads: TCP is a stream, so one read may bring part of a frame, or several (the hub writes frames that are waiting together). Two habits make a plugin much cheaper to run under load:

- **Read through a buffer** (16 KiB, say). Reading a frame's lengths, header and body straight from the socket takes several system calls per event.
- **Write what's ready together:** a transform's output with the acknowledgement that follows it, or events that are already waiting. Never hold a frame back to wait for more.

### 4.1 Frame header

```proto
message FrameHeader {
  MsgCode.Enum code = 1;
  uint64 seq = 2;              // EVENT: sequence number (section 7.1)
  uint64 input_seq = 3;        // EVENT from a transform: its input's seq (section 7.3)
  EventMetadata metadata = 4;  // EVENT from the hub: routing metadata (section 7.2)
  uint32 attempt = 5;          // EVENT from the hub: delivery attempt (section 9.3)
  uint32 flags = 6;            // reserved, must be 0
  optional uint32 slot = 7;    // EVENT, with SLOTS: the event's slot (section 24)
  uint64 slot_epoch = 8;       // EVENT from the hub, with SLOTS: the slot's epoch here
  bool blob = 9;               // EVENT, with BLOB_REF: the body is a BlobRef (section 25)
  string traceparent = 10;     // EVENT from a plugin, starting a trace: its caller's (section 7.4)
  SpanContext span = 11;       // EVENT of a recorded trace: the span it belongs to (section 26)
}
```

Only `code` is used by every frame. The other fields are for `EVENT` frames, and a receiver ignores them on other codes. `flags` is reserved for features negotiated in a later version (batching, compression). A sender MUST leave it 0, and a receiver MUST treat any bit it doesn't know as a protocol violation, since it can't decode the body correctly without knowing what the bit means. `slot` and `slot_epoch` are only used with capability `SLOTS` ([section 24](#24-slots-capability-slots)), and `blob` only with `BLOB_REF` ([section 25](#25-blobs-capability-blob_ref)): a frame with `blob` set on a connection without it is a protocol violation. `span` from the hub needs no capability (a plugin may use or ignore it, [section 7.4](#74-distributed-tracing)); a plugin sets it only with `TRACING` ([section 26](#26-distributed-tracing-capability-tracing)).

### 4.2 Message codes

Each code names exactly one body type. The table also says who may send it.

| Code | Name | Body | Sender | Notes |
|---|---|---|---|---|
| 1 | `INITIALIZE` | `Initialize` | plugin | First frame on every connection. |
| 2 | `INITIALIZE_RESPONSE` | `InitializeResponse` | hub | The plugin is accepted. |
| 3 | `EVENT` | `Event` | both | Producers send, consumers receive (section 7). |
| 4 | `LOG` | `LogEvent` | plugin | |
| 5 | `ERROR` | `ErrorEvent` | plugin | |
| 6 | `SHUTDOWN` | `Shutdown` | hub | |
| 7 | `EXIT` | `Exit` | plugin | |
| 8 | `ACK` | `Ack` | both | Only with capability `ACKS`. |
| 9 | `NACK` | `Nack` | both | Only with capability `ACKS`. |
| 10 | `CREDIT` | `Credit` | hub | Only with capability `CREDITS`, to producers. |
| 11 | `PING` | `Ping` | both | |
| 12 | `PONG` | `Pong` | both | |
| 13 | `LIVE_FEED` | `LiveFeed` | plugin | Only with capability `LIVE_FEED` ([section 18](#18-live-feed-capability-live_feed)). |
| 14 | `LIVE_FEED_CONTROL` | `LiveFeedControl` | hub | Only with capability `LIVE_FEED`. |
| 15 | `EVENT_LOG_QUERY` | `EventLogQuery` | hub | Only with capability `EVENT_LOG` ([section 19](#19-event-log-capability-event_log)). |
| 16 | `EVENT_LOG_RESULT` | `EventLogResult` | plugin | Only with capability `EVENT_LOG`. |
| 17 | `EVENT_LOG_CANCEL` | `EventLogCancel` | hub | Only with capability `EVENT_LOG`. |
| 18 | `RESERVE` | `Reserve` | plugin | Only with capability `RESERVATIONS` ([section 20](#20-reservations-capability-reservations)). |
| 19 | `RESERVE_RESULT` | `ReserveResult` | hub | Only with capability `RESERVATIONS`. |
| 20 | `RELEASE` | `Release` | plugin | Only with capability `RESERVATIONS`. |
| 21 | `STATE_GET` | `StateGet` | plugin | Only with capability `STATE` ([section 22](#22-state-capability-state)). |
| 22 | `STATE_SCAN` | `StateScan` | plugin | Only with capability `STATE`. |
| 23 | `STATE_OUTBOX` | `StateOutbox` | plugin | Only with capability `STATE`. |
| 24 | `STATE_COMMIT` | `StateCommit` | plugin | Only with capability `STATE`. |
| 25 | `STATE_RESULT` | `StateResult` | hub | Only with capability `STATE`. |
| 26 | `SLOT_CLAIM` | `SlotClaim` | hub | Only with capability `SLOTS` ([section 24](#24-slots-capability-slots)). |
| 27 | `SLOT_RELEASE` | `SlotRelease` | hub | Only with capability `SLOTS`. |
| 28 | `SLOT_RELEASED` | `SlotReleased` | plugin | Only with capability `SLOTS`. |
| 29 | `BLOB_CREATE` | `BlobCreate` | plugin | Only with capability `BLOB_REF` ([section 25](#25-blobs-capability-blob_ref)). |
| 30 | `BLOB_CREATED` | `BlobCreated` | hub | Only with capability `BLOB_REF`. |
| 31 | `BLOB_WRITE` | `BlobWrite` | plugin | Only with capability `BLOB_REF`. |
| 32 | `BLOB_WRITTEN` | `BlobWritten` | hub | Only with capability `BLOB_REF`. |
| 33 | `BLOB_READ` | `BlobRead` | plugin | Only with capability `BLOB_REF`. |
| 34 | `BLOB_DATA` | `BlobData` | hub | Only with capability `BLOB_REF`. |
| 35 | `TRACE_CONTROL` | `TraceControl` | hub | Only with capability `TRACING`, to producers ([section 26](#26-distributed-tracing-capability-tracing)). |
| 36 | `SPANS` | `Spans` | plugin | Only with capability `TRACING`. |

Code `0` (`UNDEFINED`) is never valid. What each plugin type may send and receive after the handshake:

| | Source | Transform | Sink |
|---|---|---|---|
| plugin → hub | `EVENT`, `LOG`, `ERROR`, `EXIT`, `PING`, `PONG`, `LIVE_FEED`, `EVENT_LOG_RESULT`, `RESERVE`, `RELEASE`, the `STATE_*` requests, `SLOT_RELEASED`, `BLOB_CREATE`, `BLOB_WRITE`, `BLOB_READ`, `SPANS` | all of the source's, plus `ACK`, `NACK` | `LOG`, `ERROR`, `EXIT`, `PING`, `PONG`, `LIVE_FEED`, `EVENT_LOG_RESULT`, `RESERVE`, `RELEASE`, the `STATE_*` requests, `SLOT_RELEASED`, `BLOB_CREATE`, `BLOB_WRITE`, `BLOB_READ`, `SPANS`, `ACK`, `NACK` |
| hub → plugin | `SHUTDOWN`, `PING`, `PONG`, `CREDIT`, `ACK`, `NACK`, `LIVE_FEED_CONTROL`, `EVENT_LOG_QUERY`, `EVENT_LOG_CANCEL`, `RESERVE_RESULT`, `STATE_RESULT`, `SLOT_CLAIM`, `SLOT_RELEASE`, `BLOB_CREATED`, `BLOB_WRITTEN`, `BLOB_DATA`, `TRACE_CONTROL` | all of the source's, plus `EVENT` | `SHUTDOWN`, `PING`, `PONG`, `EVENT`, `LIVE_FEED_CONTROL`, `EVENT_LOG_QUERY`, `EVENT_LOG_CANCEL`, `RESERVE_RESULT`, `STATE_RESULT`, `SLOT_CLAIM`, `SLOT_RELEASE`, `BLOB_CREATED`, `BLOB_WRITTEN`, `BLOB_DATA` |

`ACK` and `NACK` go from consumers to the hub (for events the hub delivered), and from the hub to producers (for events they sent). A code outside its row is a protocol violation ([section 13](#13-errors-and-protocol-violations)).

## 5. Messages

The definitions are in [`plugin/schema/protocol.proto`](../plugin/schema/protocol.proto) (package `flwrs.protocol`) and [`plugin/schema/payload.proto`](../plugin/schema/payload.proto) (package `flwrs.payload`). Generate code with `protoc` or `buf`. In summary:

| Message | Fields |
|---|---|
| `Initialize` | `instance_id`, `plugin_version`, `plugin_type`, `token`, `in_schema`, `out_schema`, `min_protocol_version`, `max_protocol_version`, `capabilities`, `max_unacked`, `max_unacked_bytes`, `event_log` (`EventLogFeatures`: `text_search`) |
| `InitializeResponse` | `protocol_version`, `capabilities`, `heartbeat_interval_ms`, `max_unacked`, `fence`, `max_unacked_bytes`, `max_event_bytes`, `blob_fallback` (with `BLOB_REF`) |
| `Event` | `payload` (a `PluginPayload`) |
| `Ack` | `up_to`, `seqs` |
| `Nack` | `seq`, `reason`, `retry` |
| `Credit` | `events`, `bytes` (with `CREDIT_BYTES`) |
| `Ping`, `Pong` | `nonce` |
| `LogEvent` | `level`, `message`, `details` |
| `ErrorEvent` | `message`, `details` |
| `Shutdown` | `reason`, `redirect` (`Redirect`: `hubs`, each a `HubAddress`: `host`, `port`) |
| `Exit` | `code` (`OK`, `INTERRUPTED`, `ERROR`), `message` |
| `LiveFeed` | `channel`, `media_type`, `data`, `seq`, `capture_time` |
| `LiveFeedControl` | `channels` |
| `EventLogQuery` | `query_id`, `filter` (`EventLogFilter`: `after_seq`, `before_seq`, `from_time`, `to_time`, `event_ids`, `trace_ids`, `origin_node_ids`, `text`), `newest_first`, `limit`, `follow`, `max_payload_bytes` |
| `EventLogResult` | `query_id`, `log_id`, `entries` (`EventLogEntry`: `log_seq`, `receive_time`, `metadata`, `attempt`, `size`, `payload`, `payload_omitted`), `more`, `missed`, `error`, `done` |
| `EventLogCancel` | `query_id` |
| `BlobCreate`, `BlobCreated`, `BlobWrite`, `BlobWritten`, `BlobRead`, `BlobData` | [section 25](#25-blobs-capability-blob_ref) |
| `TraceControl`, `Spans` (`Span`) | [section 26](#26-distributed-tracing-capability-tracing) |

Every enum's zero value is `UNDEFINED`, so a field that was never set can't be mistaken for a real value. Enums are wrapped in a message (`MsgCode.Enum`, `PluginType.Enum`, …) to keep their value names scoped.

## 6. Connection lifecycle

```
plugin                                   hub
  | --- INITIALIZE ------------------------> |  first frame, within 10 s
  | <-- INITIALIZE_RESPONSE ---------------- |  accepted (or SHUTDOWN: rejected)
  | <-- CREDIT (with CREDITS) -------------- |
  | <== EVENT / ACK / NACK / LOG / ... ====> |  running
  | <-- PING / PONG -----------------------> |  heartbeats, either way
  | <-- SHUTDOWN --------------------------- |
  | --- EXIT ------------------------------> |
  close
```

### 6.1 Handshake

The plugin's first frame MUST be `INITIALIZE`, within 10 seconds of connecting and at most 1 MiB in size. Otherwise the hub closes the connection without a reply.

The hub may also close a new connection right away, before reading anything, when too many connections are still in their handshake (overall or from the plugin's address). A plugin treats this like any other lost connection and reconnects with backoff ([section 6.5](#65-reconnecting)).

`Initialize` carries:

- `instance_id`, `plugin_version`, `plugin_type` and `token` (empty when the node uses a client certificate instead, [section 14](#14-security));
- the payload schemas: `in_schema` for sinks and transforms, `out_schema` for sources and transforms ([section 11](#11-payloads-and-schemas));
- the protocol versions the plugin speaks, `min_protocol_version` ..= `max_protocol_version`. Version 2 is the one described here;
- the optional `capabilities` it supports (`ACKS`, `CREDITS`, `CREDIT_BYTES`, `LIVE_FEED`, `EVENT_LOG`, `RESERVATIONS`, `REDIRECT`, `STATE`, `SLOTS`, `BLOB_REF`), and, for a consumer with `ACKS`, its `max_unacked` and `max_unacked_bytes` windows; with `EVENT_LOG`, what its log offers (`event_log`); with `STATE`, how its outbox is kept (`state`).

The hub then checks, in order:

1. **Identity.** A node with this instance id is expected, and the credentials match: the token (compared in constant time), or the client certificate. Otherwise the reply is `Shutdown` with a short `reason`, and the attempt is logged (rate-limited). A plugin left over from an earlier server run gets the same answer, since its token is no longer valid.
2. **Protocol version.** The hub picks the highest version both sides speak. If there's none, the reply is `Shutdown` ("no common protocol version: hub speaks 2..2").
3. **Declaration.** `plugin_type` and `plugin_version` equal the installed plugin's manifest, and the declared schemas are well formed and structurally equal to the node's: the manifest's, or the node's own when the plugin takes its payload schemas from its settings ([plugin specification, section 3.5](plugin-spec.md#35-per-node-payload-schemas); [section 11.4](#114-schema-rules)). Otherwise the reply is `Shutdown` with every difference in `reason`. The hub doesn't relaunch a local plugin rejected this way: the same executable would fail the same way.

If all pass, the hub answers `InitializeResponse` with the protocol version in use, the capabilities enabled (a subset of those offered), its heartbeat interval, with `ACKS` the consumer window it will use, and `max_event_bytes`: the largest event body it takes from this plugin (the node's limit; 0 = not said, the limit of [section 12](#12-limits) applies). With `BLOB_REF`, `blob_fallback` says whether a producer may send a larger event as a blob instead ([section 25](#25-blobs-capability-blob_ref)). If the node already had a connection, the new one replaces it and the old one is closed ("newest connection wins"). This recovers from half-open connections.

### 6.2 Before and after acceptance

Between `INITIALIZE` and `INITIALIZE_RESPONSE`, a plugin MAY send `LOG`, `ERROR` and `EXIT`, but MUST NOT send `EVENT`, `ACK`, `NACK`, `PING` or `PONG`. The hub sends nothing but `INITIALIZE_RESPONSE` or `SHUTDOWN` until then, and anything else from it in that time is a protocol violation.

A plugin MUST honour `SHUTDOWN` at any time. When it comes **before** `INITIALIZE_RESPONSE`, the hub has rejected the plugin, unless it carries a `redirect` to a plugin that offered `REDIRECT`, or comes from a hub such a plugin was redirected to ([section 21](#21-redirects-capability-redirect)). The plugin MUST then stop and MUST NOT reconnect: retrying with the same token or declaration would fail again. It MAY send `EXIT` (code `ERROR`), and SHOULD log the `reason` and exit with a non-zero status, so an operator can tell a rejection from a normal stop.

### 6.3 Running

After `INITIALIZE_RESPONSE`, data flows ([sections 7 to 9](#7-data-events)), and either side may send `PING` ([section 10](#10-heartbeats)). The plugin reports logs with `LOG` and failures with `ERROR`. The hub writes both to the server log, tagged with the scene and node. An `ErrorEvent` doesn't change how the hub treats the plugin: it keeps running and isn't restarted. Besides the log, the server may hand it to the scene's error catch nodes as an event (its `message`, and its `details` as JSON), so keep secrets out of both. A record with level `UNDEFINED` is logged as a warning.

### 6.4 Shutdown

The hub sends `SHUTDOWN` to end a run. After that it sends no more events. The plugin SHOULD finish what it has in hand: a transform sends its remaining outputs, and a consumer with `ACKS` acks what it has finished. It SHOULD take no more than a few seconds for that: the hub waits 10 s by default (configurable per node) before it stops the process. Unacked events are delivered again later anyway, so it's better to stop than to overrun: a consumer holding an event it can't finish soon (e.g. waiting for something outside to take it) SHOULD `NACK` it with `retry` instead of waiting. Then it sends `EXIT` with a code (`OK`, `INTERRUPTED` or `ERROR`) and exits. The hub keeps reading the connection until the plugin closes it or its grace period runs out, and events that arrive meanwhile are still routed.

An `EXIT` the hub didn't ask for means the plugin is stopping on its own. The hub relaunches a local plugin after a delay, and waits for a remote one to reconnect.

### 6.5 Reconnecting

If the connection drops without a `SHUTDOWN`, the plugin keeps running and reconnects:

- with backoff, for example 1 s doubling to at most **30 s**, with some jitter. Jitter MUST NOT take a delay past 30 s. The hub relies on that maximum: it gives a local plugin 60 s by default to come back before it treats it as unhealthy and relaunches it;
- re-sending the **same** `Initialize` (same token);
- and waiting for `INITIALIZE_RESPONSE` again before sending data.

Everything tied to the old connection ends with it. Sequence numbers start again at 1, credit is 0 until the hub grants more, and the hub redelivers the events the plugin hadn't acked ([section 9](#9-acknowledgements-and-delivery)). A transform MUST NOT send outputs that refer to an input received on an earlier connection.

## 7. Data events

An `EVENT` frame carries an `Event { payload }` body. Its routing information is in the frame header.

### 7.1 Sequence numbers

Every `EVENT` frame has a `seq` in its header: the sender numbers its own events on each connection 1, 2, 3, … in the order it sends them, with no gaps. The two directions are numbered independently. `ACK`, `NACK` and `input_seq` refer to events by `seq`, and a receiver MUST treat a `seq` that isn't the previous one plus 1 as a protocol violation. Numbering starts at 1 again on every new connection.

`seq` never wraps around. The last usable value is 2⁶⁴ − 1 (the largest `uint64`). A sender that has used it MUST NOT send another `EVENT` on that connection: it closes the connection instead. The plugin then reconnects as after any other disconnect ([section 6.5](#65-reconnecting)), whichever side closed, and numbering starts at 1 again. Events that weren't acknowledged are handled as for any lost connection ([section 9.3](#93-redelivery)). A receiver MUST treat an `EVENT` after the one numbered 2⁶⁴ − 1 as a protocol violation. In practice no connection gets there (at a million events per second it takes over 500 000 years), but numbers that wrap to 0 would be ambiguous: `input_seq = 0` means "no input", and acks name events by `seq`.

### 7.2 Metadata

The hub owns each event's `EventMetadata`, and puts it in the header of every event it delivers:

| Field | Meaning |
|---|---|
| `event_id` | Unique per handover (a ULID). Kept on redelivery, so consumers can detect duplicates. |
| `trace_id` | Shared by every event derived from the same original source event. |
| `hops` | Handovers since the original source event. The hub drops events over its hop limit (32 by default, configurable per scene), which stops runaway loops in cyclic scenes. |
| `origin_node_id` | The node that produced the trace's original event. |
| `create_time` | When the trace's original event entered the hub. |
| `partition_key` | In a partitioned scene: the trace's partition key, which the hub read from the event that started it (canonical bytes, below). Empty otherwise. |
| `partition_hash` | Set with `partition_key` (absent otherwise): the key's 64-bit hash. The event belongs to slot `partition_hash mod <the scene's slot count>`; every event of the trace keeps it. |
| `sampled` | The trace is recorded (distributed tracing, [section 7.4](#74-distributed-tracing)). |
| `parent_span_id` | With `sampled`: the id of the span the event came from. |
| `enqueue_time` | With `sampled`: when the event was queued for the node it's delivered to. |

A partitioned scene's events are split between the server instances running it by their slot. The key's canonical bytes: a string's UTF-8 bytes, a byte string's bytes, an integer as its decimal text, anything else as its JSON text; a key of several fields joins its parts, each preceded by its length (u32, little-endian), and a missing field is an empty part. The hash is the key itself for a key of one integer field (as an unsigned 64-bit number; a negative one in two's complement), else XXH3-64 of the canonical bytes. A node's key may also be a **template** (Jinja syntax, rendered by MiniJinja's rules): the variables are the event's top-level fields and `payload` (all of them), each as its JSON form above (times as RFC 3339 text, bytes as base64), a missing variable renders as nothing, nothing is escaped, and only the template language's built-in filters and tests are available. The key is the rendered text (its UTF-8 bytes) and the hash XXH3-64 of it. A key may also come from a script the hub runs (Lua); plugins never compute those. Plugins may read both fields (for example to keep state per key), and never set them.

Producers never set `metadata`, and the hub ignores it on events it receives. A source's events start new traces. A transform's outputs continue the trace of their input (section 7.3).

### 7.3 Transforms: correlating outputs with inputs

A transform's outputs may or may not follow its inputs one to one:

- **Pipes** turn each input into outputs right away: none (a filter), one, or several (a split).
- **Stateful transforms** (accumulators, windows, joins) take inputs into their state, and emit when their own criteria are met. That can be on an input ("every 100th event"), or on anything else: a timer, an external signal.

Every output may name the input it belongs to in `header.input_seq`. The hub then gives the output that input's trace, origin, creation time and hop count, so the trace continues across the transform without the plugin copying anything. A pipe names the input it's answering. An accumulator names whichever input it considers the cause, for example the one that completed a window. `input_seq = 0` means the output isn't tied to an input (a timer, say), and it starts a new trace.

The hub remembers the metadata of every input it delivered that hasn't been acked, and of the most recent 1024 inputs it delivered, acked or not. An output may refer to any of those. If it refers to an input the hub no longer remembers, or to a `seq` from an earlier connection, it starts a new trace. That's not an error.

With `ACKS`, the transform's `ACK` of an input means "done with this input": its outputs are sent, or it's been taken into the transform's state. Two rules follow:

- **Outputs before the ACK.** Whatever outputs a transform sends for an input before acking it are routed before the hub treats the input as done, so a crash in between can't lose them.
- **Ack when you absorb.** A stateful transform MUST ack an input once it has taken it into its state, not hold the ack until it emits. Otherwise the consumer window (section 8.4) fills with inputs waiting for an output that's waiting for more inputs, and both sides wait forever. Keeping that state across a crash is up to the plugin (for example, a checkpoint file). After an ack the hub won't deliver the input again.

The ack also gives the hub the transform's processing time per event.

### 7.4 Distributed tracing

A hub may record what happens to events as OpenTelemetry spans. It makes its own, about routing, queueing and delivery: a plugin needs to do nothing, and nothing changes for it. An event's `trace_id`, read as the 128-bit number a ULID is, is the trace's W3C trace id. `metadata.sampled` says whether the trace is recorded.

There are three things a plugin can add, from the least work to the most:

1. **Take a caller's trace over.** A plugin whose input came with a [W3C Trace Context](https://www.w3.org/TR/trace-context/) (an HTTP request's `traceparent` header, a message's property or header of that name) SHOULD put that `traceparent` as it is into the header of the event it makes of it (`FrameHeader.traceparent`). The event then goes on with the caller's trace. This needs no capability: a hub that doesn't trace, or doesn't know the field, ignores it, and so it does with a value it can't read. It only counts for events that start a trace (`input_seq = 0`), and it never makes a hub refuse an event.
2. **Send the trace on.** A plugin that sends an event out of flwrs (a request, a message) SHOULD add a `traceparent` where the target has a place for one, so the trace goes on there. When the event's trace is recorded, the hub sets `FrameHeader.span` on it (`trace_id`: 16 bytes, `span_id`: a 64-bit number), and the value is

   ```
   00-<trace_id, 32 lowercase hex digits>-<span_id, 16 lowercase hex digits>-01
   ```

   Without `span` the trace isn't recorded: send no `traceparent` of your own. This needs no capability either. An event may carry a `traceparent` among its own headers (a source that copies headers puts it there): replace it when it names the same trace, and leave one of another trace, which somebody set on purpose.
3. **Send spans of its own**, about the steps it takes with an event: capability `TRACING`, [section 26](#26-distributed-tracing-capability-tracing). A `traceparent` it sends on then names the plugin's span of that request, instead of the delivery's.

## 8. Flow control

The hub bounds the events in flight at every step. A producer that's faster than its consumers is slowed down, not buffered without limit. There are two levels, and plugins choose with capabilities.

### 8.1 Baseline: TCP backpressure

Without `CREDITS`, flow control rides on TCP. When a producer's events can't move on (a target queue is full, with the `block` policy), the hub stops reading that plugin's socket. The plugin's TCP send buffer fills and its next write blocks. **Sends may block. That's flow control, not an error.** This needs no code in the plugin, but while the hub isn't reading, the plugin's logs, errors and `EXIT` wait behind its data.

On the receiving side, a consumer without `ACKS` gets events as fast as TCP lets the hub write them. A consumer that's slow simply reads slowly.

### 8.2 Credits (capability `CREDITS`)

With `CREDITS`, a producer may send an `EVENT` only while it holds credit:

- The balance starts at 0 on every connection. Right after `INITIALIZE_RESPONSE`, the hub grants an initial window (64 events by default).
- Each `EVENT` uses one credit. `Credit { events }` adds to the balance. Grants are additive and are never acknowledged.
- The hub returns credit as it finishes routing events: once an event is in every target's queue, or a target with a drop policy has dropped it. So credit comes back at the pace of the slowest `block` target, which is the same pace TCP backpressure would set. The difference is that the hub keeps reading the connection, so system messages always flow.
- An `EVENT` sent without credit is a protocol violation.

A producer out of credit waits, or applies its own policy: buffer, coalesce, sample or drop. Sources that read from the outside world (sensors, sockets) can then choose what to lose, instead of losing whatever the hub would drop.

### 8.3 Byte credit (capability `CREDIT_BYTES`)

Event credit says little about memory when event sizes vary (a camera source: small status events, then large frames). With `CREDIT_BYTES`, which needs `CREDITS`, a producer also keeps a **byte balance**:

- It starts at 0 on every connection. `Credit.bytes` adds to it; the initial grant, right after `INITIALIZE_RESPONSE`, is at least the hub's event size limit, so any legal event can go.
- What counts is an event's body: the length of the encoded `Event` message the frame carries, not the payload's logical size.
- A producer may send an `EVENT` only while it holds event credit **and** its byte balance is positive. The event's body length comes off the balance, which may go negative: one event may overdraw it (otherwise an event larger than any grant could never be sent). With a balance of 0 or less, the producer waits for more.
- The hub returns bytes as it returns event credit ([section 8.2](#82-credits-capability-credits)), event by event, in batches. While it's short of room overall, it may hold back grants from the producers holding the most of it; a producer always gets its grants once its own events come back.
- An `EVENT` sent with a byte balance of 0 or less is a protocol violation.

Both are counted only when the hub lists `CREDIT_BYTES` in `InitializeResponse.capabilities`; otherwise `Credit.bytes` is 0 and only events count. A plugin that doesn't offer it never sees byte credit.

### 8.4 Consumer window (capability `ACKS`)

A consumer with `ACKS` declares `max_unacked` in `Initialize`: the most events it's willing to have received but not yet acked or nacked. The hub caps it (1024 by default; 0 means the hub's default of 64) and reports the value in effect in `InitializeResponse`. It never has more than that many events outstanding to the plugin. A consumer that processes one event at a time can declare 1. One that pipelines (an HTTP sink with concurrent requests, a batching ML transform) declares more.

It may also declare `max_unacked_bytes`: the most event body bytes (the encoded `Event`, as in [section 8.3](#83-byte-credit-capability-credit_bytes)) it's willing to have outstanding. 0 means no byte limit. The hub may lower it (its own bound, the node's settings) or set one where the plugin declared none, and reports the value in effect in `InitializeResponse.max_unacked_bytes` (0: none). The hub sends a further event only while the bytes outstanding are below it, so the event that goes past it is the last until acks come back; with nothing outstanding, one event always goes, whatever its size. No capability is needed: a plugin that reads 0 there (or talks to an older hub) has only the event window.

## 9. Acknowledgements and delivery

### 9.1 Capability `ACKS`

`ACKS` is in use only if the hub lists it in `InitializeResponse.capabilities`: a plugin that offered it but doesn't see it there MUST NOT send `ACK` or `NACK`, and the hub won't either. The same goes for `CREDITS`, and for the consumer window: the one in `InitializeResponse.max_unacked` applies, which may be smaller than the plugin asked for.

With `ACKS`, both directions acknowledge data events by `seq`:

- **Consumer → hub.** A sink acks an event when it's done with it, in whatever sense its destination needs: sent, written, committed. A transform acks an input once all its outputs are sent (section 7.3). Every event received MUST eventually be acked or nacked.
- **Hub → producer.** The hub acks an event once it's routed: placed in every target's queue (committed to disk where the target's queue is durable, see 9.4), or legitimately not forwarded (a mapping filtered it out, or the node has no out-edges). It nacks an event:
  - with `retry = true` when a target's queue dropped it (full, a block timeout, the memory budget) or a durable queue couldn't store it. Sending it again may succeed, but targets that did take it would then get it twice;
  - with `retry = false` when it's too large, over the hop limit, or no out-edge's mapping could map it.

  A producer that needs to know its event is safe before letting go of it (for example, a source acknowledging a message broker) waits for this answer.

`Ack { up_to, seqs }` acknowledges every `seq` up to and including `up_to` (0 = none) that wasn't NACKed already, plus each one listed in `seqs`. A consumer that handles events in order can send just `up_to`. Acks may come out of order. Acking a `seq` twice, or one already covered, is harmless. Acking a `seq` that was never sent is ignored. The hub acks producers' events by `seqs`, one at a time, because its answers can finish out of order: an event for a durable queue is answered only once it's committed.

`Nack { seq, reason, retry }` rejects one event. From a consumer, `retry = true` asks the hub to deliver it again later, and `retry = false` gives up on it. From the hub, `retry` says whether sending the same event again might succeed.

### 9.2 Without `ACKS`

A plugin that doesn't offer `ACKS` sends no acks and gets none, and delivery on its hops is **at-most-once**. An event the hub has written to the plugin's connection counts as delivered, and is lost if the plugin crashes before handling it. That's fine for many plugins, and it keeps the minimal plugin minimal.

### 9.3 Redelivery

For a consumer with `ACKS`, the hub keeps each delivered event until the consumer acks it. It delivers the event again, with the same `event_id` and `header.attempt` increased by one:

- after the connection drops, or the plugin crashes or restarts, with every unacked event, in their original order;
- after a `Nack` with `retry = true`, following a delay (1 s by default).

After a configurable number of attempts (5 by default), the event is dead-lettered: dropped, logged and counted. A `Nack` with `retry = false` dead-letters it at once. This bounds the damage of a "poison" event that crashes its consumer every time.

Delivery with `ACKS` is therefore **at-least-once**, and a consumer MAY see an event more than once. `attempt > 1` means the event may have been delivered before, and `event_id` lets a consumer recognise it. Exactly-once isn't a protocol guarantee: consumers that need it deduplicate on `event_id`, or write idempotently.

### 9.4 What the hub guarantees in between

The hub queues events for each target node. By default these queues are in memory, so at-least-once holds while the hub runs: a plugin crash, a reconnect or a NACK doesn't lose events, but a hub restart does. A scene (or a node) can make its queues **durable**: events are then committed to a local file before the producer gets its ack, kept until the consumer acks them, and delivered again after a hub restart. Queue policies (`block`, `drop_newest`, `drop_oldest`) still apply when a queue is full. A drop policy trades the guarantee for not slowing producers down, and its drops are counted. See the README for the queue settings.

## 10. Heartbeats

Either side MAY send `PING { nonce }`. The receiver MUST answer promptly with `PONG` carrying the same nonce. Answering is mandatory for every plugin, while sending pings is optional.

The hub sends a `PING` at least every `heartbeat_interval_ms` (10 s by default; announced in `InitializeResponse`, 0 = none). **Any** frame received counts as a sign of life, not just `PONG`. If a side has received nothing for three intervals while it was waiting to read, it MAY consider the connection dead and close it. The plugin then reconnects (section 6.5), and the hub treats it as a lost connection. Time a side spends *not* reading, because it's applying backpressure itself, doesn't count. Otherwise TCP backpressure would look like a dead peer.

Heartbeats matter most for remote plugins, where a network partition can leave a connection half-open for a long time.

## 11. Payloads and schemas

### 11.1 Payloads

An event's payload is a list of named, typed fields:

```proto
message PluginPayload { repeated Field fields = 1; }
message Field { string key = 1; FieldValue value = 2; }
```

`FieldValue` is a `oneof` with one variant per type. A `FieldValue` with no variant set means **null**, which is different from an empty string or zero.

| Type | Value | Notes |
|---|---|---|
| `STRING` | `string` | UTF-8. |
| `I32`, `I64`, `U32`, `U64` | `i32`, `i64`, `u32`, `u64` | |
| `F32`, `F64` | `f32`, `f64` | |
| `BOOL` | `bool` | |
| `DATETIME` | `date_time` | `google.protobuf.Timestamp`. |
| `BYTES` | `bytes` | The schema may name a `content_type` (section 11.3). |
| `ARRAY` | `array` | Elements share one type (`nested_type_definition`). |
| `MAP` | `map` | String keys; values share one type (`nested_type_definition`). |
| `OBJECT` | `object` | Named fields with their own types (`object_fields`). |
| `PACKED_F32`, `PACKED_F64`, `PACKED_I32`, `PACKED_I64`, `PACKED_U32`, `PACKED_U64` | `packed_f32`, … | Packed numeric arrays (section 11.2). |
| `BLOB_REF` | `blob_ref` | A reference to bytes in the hub's blob store (`BlobRef`, [section 25](#25-blobs-capability-blob_ref)); only for plugins with `BLOB_REF`. |

### 11.2 Packed numeric arrays

An `ARRAY` of `F32` encodes every element as its own `FieldValue` message: several bytes of overhead and an allocation per element. For numeric vectors such as embeddings, the packed types send one protobuf packed repeated field instead: 4 bytes per `f32`, decoded in one go. A packed field has no nested type definition. Mappings can convert between a packed array and an `ARRAY` of the same element type.

### 11.3 Content types

A `BYTES` field definition MAY name a `content_type`: a media type such as `image/jpeg` or `application/json`. It tells consumers how to read the bytes, and it's part of the field's contract: two schemas that differ only in a field's content type don't match.

### 11.4 Schema rules

A plugin declares the shape of what it accepts and emits as a `SchemaDefinition`: a list of `FieldDefinition`s (`key`, `type`, `nested_type_definition` for `ARRAY` and `MAP`, `object_fields` for `OBJECT`, `content_type`, `description`). The same schemas are in the plugin's package (as proto3 JSON files), and the hub compares what the plugin declares in `Initialize` against them.

**Well formed:**
- keys are non-empty and unique within their level;
- no field has type `UNDEFINED`;
- `ARRAY` and `MAP` have a `nested_type_definition`, and other types don't;
- `OBJECT` has `object_fields` (checked recursively), and other types don't;
- `content_type` is set only on `BYTES`;
- nesting is at most 32 levels deep.

**Matching** (declared against the node's schemas, see section 6.1): structural equality. Both have the same set of keys at every level, with the same type, nested definition, object fields and content type for each key. Field order and descriptions are ignored.

**Values** in a payload SHOULD follow the declared schema. The hub checks payloads only where an edge maps them: it converts losslessly to the target's schema where it can, and counts and logs a mapping error where it can't. Undeclared fields are dropped on mapped edges, and passed through unchanged on unmapped ones.

## 12. Limits

Every implementation enforces the same limits, so a frame accepted by one side is never too large for the other:

| Limit | Value |
|---|---|
| Frame (`packet_len`) | at most 256 MiB |
| Header (`header_len`) | at most 4 KiB |
| First frame (`Initialize`) | at most 1 MiB, within 10 s of connecting |
| Connections still in their handshake | 256 at once, 8 per address (loopback not counted) by default; configurable. More are closed at once (section 6.1). |
| Event body, as accepted by the hub | 16 MiB by default (configurable, and lower per node; told in `InitializeResponse.max_event_bytes`). Larger events are skipped without being buffered, and NACKed (`retry = false`) to producers with `ACKS`; with `BLOB_REF` and `blob_fallback`, send them as blobs instead (section 25). |
| `BLOB_WRITE` data, `BLOB_DATA` data | at most 1 MiB a frame; on a connection with `BLOB_REF` the hub reads frames up to its event limit or 1 MiB + 4 KiB, whichever is larger |
| Nesting depth of payload values and schemas | at most 32 levels |
| `LiveFeed` body, as kept by the hub | 4 MiB by default (`[hub] max_live_feed_bytes`; a node's lower event limit also applies). Larger frames are dropped; the connection stays. |
| Live feed channels | 16 per connection, names of 1 to 64 characters |
| Event log queries | 16 open per connection; pages of 1 to 1000 entries; a result at most 4 MiB |
| State requests | 16 outstanding per connection; keys of 1 to 1024 bytes; values at most 4 MiB; scans of 1 to 10 000 entries; outbox windows up to 1 000 000 records |

Protobuf itself allows messages up to 2 GiB, and most libraries limit decoding to 100 levels of nesting, so these limits are below every library default. Keep events small: results, labels, detections, small crops. For anything over about 1 MiB, pass a reference instead of the data: a `BLOB_REF` field ([section 25](#25-blobs-capability-blob_ref)), or a key in an object store or a file name in a shared folder.

## 13. Errors and protocol violations

- **Frame errors**: an unknown framing version, `packet_len` out of range, `header_len` over 4 KiB or past the end of the packet, a header that doesn't decode. The receiver closes the connection, since the stream position can't be trusted.
- **Protocol violations**: a second `INITIALIZE` or `INITIALIZE_RESPONSE` on a connection, an unknown or `UNDEFINED` code, a code the sender may not send or the receiver may not receive ([section 4.2](#42-message-codes); for example `ACK` to a sink, or `EVENT` from one), a body that doesn't decode as its code's type, data before acceptance, a `seq` out of order, an `EVENT` without credit (or, with `CREDIT_BYTES`, with a byte balance of 0 or less), unknown `flags` bits. The receiver logs it and closes the connection. A plugin then reconnects (section 6.5). An exception: the hub doesn't decode event bodies it only forwards, so it notices a broken event body only where an edge maps it, and counts it as a mapping error.
- **Failures inside the plugin** aren't protocol errors. Report them with `ERROR` (logged), or with a `NACK` for the event concerned.

## 14. Security

**Local plugins** connect to the hub's plain listener, which binds to loopback by default. They authenticate with their per-launch token. A new token is generated for every launch, so a process left over from an earlier launch can't take a node's place.

**Remote plugins** authenticate in one of two ways, configured per scene with per-node overrides:

- **Pre-shared token** (`token`): the node's secret, given to the plugin in `FLWRS_TOKEN` (or `--token`) and sent in `Initialize`. Over the plain listener the token travels unencrypted, so a node can require TLS, which is the default once the hub has a TLS listener.
- **Client certificate** (`mtls`): the plugin connects to the hub's **TLS listener** with a client certificate, and leaves `token` empty. The certificate belongs to the node if it chains to the hub's configured client CA and its subject alternative name (DNS or URI) or common name equals the node's `remote_id`, or if its SHA-256 fingerprint equals the one pinned in the node's configuration (for self-signed certificates).

The TLS listener is a separate port. Plugins connect to it with TLS 1.2 or 1.3, then speak exactly the same framing inside. The plugin verifies the hub's certificate against a CA it's given.

SDKs SHOULD take their TLS settings from these environment variables, so an operator can enable TLS for any plugin the same way (the Rust SDK does):

| Variable | Meaning |
|---|---|
| `FLWRS_TLS_CA` | PEM file with the CA certificate(s) the hub's certificate must chain to. Setting it turns TLS on. |
| `FLWRS_TLS_SERVER_NAME` | The name to check the hub's certificate against (default: the `--host`). |
| `FLWRS_TLS_CERT`, `FLWRS_TLS_KEY` | PEM files of the plugin's client certificate (chain) and private key, for `mtls` nodes. |

Either way, the hub checks `instance_id` together with the credentials: several nodes may share a `remote_id` (for example, two copies of an imported scene), and the credentials decide which node a connection belongs to.

## 15. Versioning and compatibility

- **Framing version** (the byte in every frame): changes only if the frame layout itself changes.
- **Protocol version** (negotiated in `Initialize`): the set of messages and rules. This document is version 2. Version 1 was an unreleased draft with text headers, and isn't supported. A hub keeps accepting older protocol versions after it adds newer ones, and a plugin offers the range it speaks.
- **Capabilities**: optional features within a version. A new capability needs no new version, since peers that don't know it simply don't enable it.
- **The `.proto` files evolve additively**: fields, messages, enum values and message codes are only ever added. Field numbers are never reused or changed, and removed fields are marked `reserved`. A new message code always comes with a new capability or protocol version, so a peer never receives a code it doesn't know.
- **Unknown fields** in a known message are ignored, as protobuf does by default.

## 16. Writing a minimal plugin

What every plugin MUST do:

1. Read `--id`, `--host`, `--port`, `--log-level` (and its own settings, [plugin specification](plugin-spec.md)) and the token from `FLWRS_TOKEN` (or `--token`).
2. Connect, and send `INITIALIZE` with `min_protocol_version = max_protocol_version = 2` and no capabilities.
3. Read frames. On `INITIALIZE_RESPONSE`, start working. On `SHUTDOWN`, send `EXIT` and stop (and don't reconnect if it came before `INITIALIZE_RESPONSE`). On `PING`, answer `PONG`.
4. Producers: send `EVENT` frames with `seq` 1, 2, 3, …. Transforms also set `input_seq`.
5. Consumers: handle each `EVENT`.
6. If the connection drops, reconnect with backoff (at most 30 s) and start again at step 2.

That's a few dozen lines in most languages: see the demo plugins in [`examples/plugins/`](../examples/plugins) (Python, Go, TypeScript, Java). Add `ACKS` for at-least-once delivery, and `CREDITS` to control your own backpressure.

## 17. Possible extensions

Not part of the protocol, but considered for later. Opinions are welcome:

1. **Acks from the hub to producers** mean "routed". Is that the right point, or should there be an option for "delivered to (and acked by) every consumer", end to end?
2. **Batching and compression** are reserved in `flags` but not specified. Is per-frame compression worth it for the expected event sizes, or is batching (several events per frame) the better first step?
3. **Heartbeat defaults**: a 10 s interval with three missed intervals, about 30 s to notice a dead link. Too slow for some deployments, too chatty for others?
4. **How far back a transform's output can refer**: the hub remembers every unacked input and the last 1024 delivered. Should that window be negotiable, for accumulators with long windows? Or should an output be able to name several inputs (span links in tracing terms)?

## 18. Live feed (capability `LIVE_FEED`)

An optional side channel for observing a running node: stats, a preview image. It's separate from the data flow. Its frames never enter a scene, and they have no `seq` in the header, no credit and no acks. Any of them may be dropped, by either side, at any time.

**Negotiation.** A plugin offers `LIVE_FEED` in `Initialize`, and the hub enables it in `InitializeResponse`. Without it, neither `LIVE_FEED` nor `LIVE_FEED_CONTROL` may be sent: doing so is a protocol violation ([section 13](#13-errors-and-protocol-violations)).

**Channels.** A plugin has up to 16 named channels. A name is 1 to 64 characters of `A-Z a-z 0-9 . _ -`. Each frame carries the channel's `media_type`: an IANA media type without parameters, such as `application/json` or `image/jpeg`. It tells the hub how to show the data, so it MUST describe `data` truthfully. A malformed name or media type is a protocol violation. A channel beyond the limit is ignored.

**Announcing.** A `LiveFeed` with empty `data` announces a channel without sending anything, so the hub can list it before anyone watches. A plugin SHOULD announce its channels right after `InitializeResponse`, on every connection: the hub forgets them when a connection ends. Any frame with data announces its channel too.

**Watching.** `LiveFeedControl.channels` is the full list of channels being watched now; an empty list means nobody is. The hub sends it after `InitializeResponse` if anything is being watched, and again on each change. Several changes may arrive as one message. A plugin SHOULD do the work for a channel (rendering, encoding, sending) only while it's listed. On a new connection nothing is watched until the hub says so. A frame for a channel that isn't watched is harmless, and dropped.

**Frames.** `seq` counts up per channel, so a viewer can see what it missed; it isn't checked. `capture_time` is when the content was captured, if known.

**Rules for senders.** Observation must never get in the way of the data:

- A plugin MUST NOT queue live frames without bound. It keeps at most the newest one per channel, and replaces it when a newer one is ready.
- All frames share the one connection, so a large frame delays what's behind it. A plugin SHOULD keep frames small and write them one at a time, so an event or `PONG` waits for at most one. For a preview, a low frame rate and a modest resolution are the right defaults.
- The hub reads live frames without waiting, keeps only the newest per watched channel, in memory, and never writes them to disk, telemetry or a scene export. A viewer that's too slow skips frames.

## 19. Event log (capability `EVENT_LOG`)

An optional way for the hub to read what a plugin keeps: a plugin that logs the events it receives (a debug sink, an audit sink) offers its log, and the server shows it to people (pages, search, a live view) without keeping a copy. Like the live feed, it's separate from the data flow: its messages have no `seq` in the header, no credit and no acks.

**Negotiation.** A plugin offers `EVENT_LOG` in `Initialize` and fills `Initialize.event_log` with what its log can do: `text_search` if queries may search the entries' contents. The hub enables it in `InitializeResponse`. Without it, none of `EVENT_LOG_QUERY`, `EVENT_LOG_RESULT` and `EVENT_LOG_CANCEL` may be sent: doing so is a protocol violation ([section 13](#13-errors-and-protocol-violations)). Any plugin type may offer it.

**Entries.** Each entry is one received event: `log_seq` (strictly increasing within the log, in the order the plugin logged them), `receive_time`, the hub's `metadata` from the event's header, the delivery `attempt`, the body's encoded `size` and the `payload` (or `payload_omitted`, when it's left out). How long entries are kept is the plugin's business. `log_id` names the log: when the log starts over and its numbers restart (its files were removed, say), `log_id` changes, so a reader knows its positions are void. A log that survives the plugin's restart keeps its `log_id` and carries on numbering.

**Filters.** Queries filter on the common fields only: `log_seq` bounds (`after_seq`, `before_seq`, exclusive; 0 = none), receive time (`from_time` inclusive, `to_time` exclusive), and lists of event ids, trace ids and origin node ids (each: any of; empty = any). Every condition set must hold. `text` is allowed only with `text_search`; how text matches is up to the plugin, but it SHOULD at least find a case-insensitive substring of the payload's JSON form.

**Queries.** The hub sends `EventLogQuery` with a `query_id` that's not 0 and not open on the connection, a `filter`, the page's order (`newest_first`), its `limit` (1 to 1000), `follow`, and `max_payload_bytes` (payloads larger than this, encoded, are left out; 0 = no limit). The plugin answers with `EventLogResult`s carrying the same `query_id`:

- Without `follow`: exactly one result, the page, in the query's order, with `done` set. `more` says more entries match beyond it. The plugin MAY return fewer entries than `limit`, to stay within 4 MiB, and sets `more` then.
- With `follow`: first the page (`done` not set), then, as new matching entries are logged, results with them, oldest first. A follow ends with a result with `done` set: after `EventLogCancel`, or when it fails.
- A query the plugin can't run (a bad `limit`, `query_id` 0 or already open, `text` without `text_search`, too many open queries) gets one result with `error` set and `done`. An error isn't a protocol violation; the connection stays.

**Cancelling.** `EventLogCancel` ends a query that's still open. The plugin answers with a last result with `done` set, unless it already sent one. Results for a query the hub no longer has open are ignored. All of a connection's queries end with it; the hub asks again on the next one.

**Rules for senders.** Reading the log must never get in the way of the data:

- A plugin answers queries off the path that handles events (another thread or task), and writes results one at a time.
- A plugin MUST NOT queue follow updates without bound. When the hub reads slower than entries arrive, it leaves entries out and says how many in the next result's `missed`; a reader reads the gap with a page. The hub does the same towards its own readers.
- The hub drops a result larger than its event limit ([section 12](#12-limits)), and logs it; the query then times out on the hub's side.

## 20. Reservations (capability `RESERVATIONS`)

Some resources can only be used by one node at a time: a camera, a serial port, a folder a source reads and moves files out of, a file a sink appends to, a bucket prefix a source lists and deletes from. The server keeps a **reservation** per node for each such resource, and refuses to start a node whose resources overlap another node's. Resources are of three types (`ResourceType`):

- `DEVICE`: a device of a `class` (`camera`, `serial`), by the name the plugin opens it by (`key`). Two devices are the same when class and name are equal.
- `PATH`: a file or folder on the plugin's machine (`key`). A relative path is relative to the plugin's working directory (its node folder). Two paths overlap when one is the other or contains it.
- `LOCATION`: a remote place, as a URL with a host (`s3://bucket/prefix`, `sftp://host:22/dir`); the server compares scheme, host, port and the path's segments. Two locations overlap when one is the other or contains it.

Services built for many clients (a database, a key-value server, a message broker) aren't reserved.

**Declared reservations.** Most resources are known from a node's settings, before the plugin starts: the launch-args schema marks those settings ([plugin specification](plugin-spec.md)), and the server reserves them itself, all of a scene's at once, before it starts the nodes. A plugin needs nothing from this section for them.

**Negotiation.** A plugin that finds resources out while it runs (a folder a name template resolves to, a device it picks) offers `RESERVATIONS` in `Initialize`; the hub enables it in `InitializeResponse`. Without it, neither `RESERVE` nor `RELEASE` may be sent: doing so is a protocol violation ([section 13](#13-errors-and-protocol-violations)). A plugin whose hub didn't enable it MAY go on without reserving (an older hub) or stop, as it sees fit. Any plugin type may offer it.

**Reserving.** The plugin sends `Reserve` with a `request_id` (not 0, not waiting for an answer on the connection) and its `resources`. The hub answers with one `ReserveResult` carrying the same `request_id`:

- `granted`: the node holds every resource now.
- not granted, with `conflicts`: other nodes hold overlapping resources. Each `ReservationConflict` names the resource asked for (`resource`), the overlapping one held (`held`) and its holder (`scene_id`, `node_id`). Nothing was reserved.
- not granted, with `error`: the hub couldn't take a resource (no type, an empty key, a location that isn't a URL with a host), or couldn't check it (in a cluster, where locations are reserved across instances, the cluster's database didn't answer). Nothing was reserved.

A refusal isn't a protocol violation: the connection stays, and the plugin decides what to do (report an `ErrorEvent`, try again later, wait). A node never conflicts with itself, so asking again for what it holds is granted. A plugin SHOULD reserve a resource before using it, and use it only once granted.

**Releasing.** `Release` gives back resources the plugin reserved (`resources`; empty = all of them). It isn't answered. What the node's settings declare stays reserved.

**Lifetime.** Reservations belong to the node, not to the connection: they survive a reconnect and end when the node stops (or, for a node that's changed, when it restarts). A request whose answer was cut off by a lost connection may or may not have been granted; the plugin sends it again on the next connection.

**Remote plugins.** Devices and paths are on the plugin's own machine, which the hub can't see: the hub grants them to a remote node without recording them, and compares only locations.

## 21. Redirects (capability `REDIRECT`)

A cluster is several servers, each with its own hub, sharing their scenes: each scene runs on one of them. A remote plugin is given one hub address (often a name several of them answer to), which may not be the hub running its node. That hub then either sends the plugin on (a **redirect**) or passes its connection through to the right hub itself (a proxy, invisible to the plugin). `REDIRECT` is optional: a plugin opts into redirects by offering it in `Initialize`; one that doesn't is proxied, and needs nothing from this section. Some clusters proxy every plugin (several hubs behind one address, where a redirect can't name one of them).

**The redirect.** The hub answers `Initialize` with `Shutdown`, before `INITIALIZE_RESPONSE`, whose `redirect` lists the hubs to connect to (`hubs`, in order of preference; each `HubAddress` a `host`, a name or an address, IPv6 without brackets, and a `port`). The hub sends it only to a plugin that offered `REDIRECT`, and only once the plugin's credentials passed the same checks the other hubs will make ([section 6.1](#61-handshake), step 1), so a stranger learns nothing about where nodes run. The hub never enables `REDIRECT` in `InitializeResponse`: it's an offer, with nothing to negotiate after acceptance. A `redirect` in a `Shutdown` after `INITIALIZE_RESPONSE` means nothing and is ignored.

**Not now.** A hub that knows the node and the credentials but has nowhere to send the plugin at the moment (its scene is starting there, or runs nowhere yet) closes the connection without a reply. So does one that would have to proxy a plugin but can't. The plugin treats it as a lost connection and reconnects with backoff ([section 6.5](#65-reconnecting)): it is not a rejection.

**Following it.** A plugin that gets a redirect:

- closes the connection, and connects at once (no backoff) to the first listed hub that answers, skipping those that don't; with the same transport (plain TCP or TLS; over TLS, it checks the hub's certificate against the name it was configured with, or the hub's `host` if none was) and the **same** `Initialize`;
- keeps the list while it lasts: after a lost connection it tries the list's other hubs first and the one it lost last, dropping each that doesn't answer. Once none is left it goes back to the hub(s) it was given (`--host`), with backoff as in [section 6.5](#65-reconnecting), and is sent on from there to wherever the node runs by then (after a move, or a failover);
- treats a `Shutdown` without a redirect, before `INITIALIZE_RESPONSE`, from a hub it was redirected to as the end of the redirect, not a rejection: the node may have moved. It forgets the list and reconnects to the hub it was given, with backoff. Only a rejection by that hub stops the plugin ([section 6.2](#62-before-and-after-acceptance));
- SHOULD cap redirects followed in a row without being accepted (the SDK: 8), then wait a reconnect backoff delay and start again at the hub it was given, so hubs with different views of the cluster can't bounce it back and forth for ever;
- treats a redirect with no hubs, or a hub without a host or with port 0 or above 65 535, as a protocol violation: it closes the connection and reconnects with backoff.

A redirected connection is a fresh connection in every other way: the handshake, sequence numbers and credit start over.

## 22. State (capability `STATE`)

A node that keeps state (counters, windows, a read position, which records it has seen) loses it when the state lives on the machine it runs on and its scene moves to another server of a cluster. With `STATE`, the **hub keeps the node's state** instead, in a store the server provides (a database every server of a cluster shares), so the state follows the node. It's a small keyed store per node: no other node, not even another node of the same plugin, sees it.

Each request is a round trip to the hub and from there to its store. That is cheap enough for a commit per event at moderate rates, but under load it costs more than a store the plugin talks to itself (Redis, a database): plugins that offer both let the node's settings choose.

**When it's used.** The plugin's manifest says whether its nodes keep state, and which setting chooses where ([plugin specification](plugin-spec.md#23-state)): on the server (this section), in a store of the plugin's own, or in the node's folder (lost when the node moves). A plugin able to keep its state on the server offers `STATE` in `Initialize`, with `state` (`StateOptions`: `outbox_window`, the most recent outbox records to keep, 0 = the hub's default of 10 000, at most 1 000 000; `outbox_ttl_ms`, an age past which records go too, 0 = none). The hub enables `STATE` only for a node set to keep its state on the server. Without it, no state request may be sent: doing so is a protocol violation ([section 13](#13-errors-and-protocol-violations)). A plugin whose node needs `STATE` and didn't get it (an older hub) SHOULD report an `ErrorEvent` and stop. Any plugin type may offer it.

**Requests.** Each request carries a `request_id` the plugin chooses (unique among its outstanding requests); the hub answers each with one `StateResult` carrying the same id, in any order. At most 16 may be outstanding; more is a protocol violation. Credit doesn't apply.

- `StateGet { keys }`: the committed, unexpired values of these keys, as `entries` (`StateEntry { key, value }`); absent keys are left out.
- `StateScan { from, to, limit }`: the committed, unexpired entries with `from <= key < to` (an empty `to` = no upper bound), in key order, at most `limit` (1 to 10 000); `more` says whether more follow the last one. Keys sort by their UTF-8 bytes.
- `StateOutbox { id }`: the data recorded with an outbox id (below), if it's still kept: `found` and `outbox_data`.
- `StateCommit { changes, outbox_id, outbox_data }`: every change applied and the outbox record written at once, or nothing. A `StateChange` sets `key` to `value`, or removes it (`delete`, `value` ignored); a `ttl_ms` above 0 makes the value expire that long after the commit, by the hub's clock (so expiry survives moves). A key changed twice in one commit takes its last change. On success the result carries the node's totals (`usage_keys`, and `usage_bytes`: the bytes of its keys and values), so a plugin can enforce limits of its own.

Keys are UTF-8 text of 1 to 1024 bytes; values are bytes, at most 4 MiB each. Reads see committed state only.

**The outbox: exactly once.** A consumer that changes state per event commits its changes with the event's `event_id` as `outbox_id`, and its outputs (encoded as it likes) as `outbox_data`. When that event is delivered again (after a lost connection, a crash, a move), the commit is refused as `ALREADY_APPLIED`, with the recorded data in `outbox_data`, and nothing is applied: the plugin sends the recorded outputs again instead of computing new ones. A plugin may also ask first (`StateOutbox`). Records are kept for the window the plugin asked for.

**Status.** `StateResult.status` (`StateStatus`):

- `OK`.
- `ALREADY_APPLIED`: a commit's outbox id was recorded before (above).
- `REFUSED`: the request is wrong (a key that's empty or too long, a value too large, a scan limit out of range), or the server's limits for a node (keys, bytes) would be exceeded; `message` says which. Nothing changed; the connection stays.
- `FENCED`: the node's scene runs on another server now (in a cluster, after a failover); nothing changed. The hub then sends `Shutdown`: the plugin MUST stop using the state.
- `UNAVAILABLE`: the store didn't answer; nothing is known to have changed. Try again later (a consumer NACKs the event with `retry`).
- `NOT_HELD`: with `SLOTS`, the request names a slot this hub doesn't hold for the plugin (released, or never claimed); nothing was done ([section 24](#24-slots-capability-slots)).

**Lost connections.** A request whose answer was cut off by a lost connection may or may not have been handled. Reads and commits with an outbox id can simply be sent again on the next connection (a commit applied already is answered `ALREADY_APPLIED`); a commit without an outbox id may have been applied, and only the plugin knows whether sending it again is safe.

**Lifetime.** The state belongs to the node: it outlives connections, restarts and moves, and goes when the node is deleted. Changing where a node keeps its state (from the server to its folder, or back) starts it over.

## 23. Fencing a plugin's own store

The hub fences the state it keeps ([section 22](#22-state-capability-state)) itself. A plugin that keeps a node's state in a durable store of its own (a database, Redis) must fence it too: in a cluster, a node's scene can move to another server while the previous one hasn't noticed yet (it was cut off, or paused), and for a moment both run the node. `InitializeResponse.fence` carries the node's **ownership epoch** on that connection: it rises with each move, and stays the same for the connection's life (a move ends the previous owner's connections). 0 means the hub doesn't fence (a single server). It's information only: no capability, and a plugin that keeps no state of its own ignores it.

A plugin fencing its store keeps, beside the node's state, the highest epoch seen for the node (by its instance id):

- once a connection is accepted, before it writes, it raises it to its epoch (`GREATEST`), and stops if it's higher than its own: a newer owner runs the node;
- every write checks it in the write's own transaction (read with a shared lock, `FOR SHARE`), and is refused, changing nothing, when it's higher than the plugin's epoch. A refused write is the plugin's cue to stop using the store: its node runs elsewhere now.

With epoch 0 it fences nothing (and raises nothing). A plugin that reconnects with a higher epoch than before carries on with the new one.

## 24. Slots (capability `SLOTS`)

In a cluster, a **partitioned scene** can run on several servers at once, each handling a share of its events: every event belongs to a slot (its trace's `partition_hash` modulo the scene's slot count, [section 7.2](#72-metadata)), and each slot is handled by one server at a time. A plugin that keeps state per key, on the server ([section 22](#22-state-capability-state)), offers `SLOTS`, so the hub can tell it which slots are its own here and fence its state by slot: when a slot moves to another server, its keys' state moves with it, and the previous server can't write it any more. A plugin offers `SLOTS` for nodes keeping their state on the server, when its manifest says it splits state by slots (`slots`, [plugin specification](plugin-spec.md#23-state)), and a source that reads a shared input (a table, a folder) offers it to emit only its share when several servers run it ("Filtering" below); the hub enables it for any scene (one that isn't partitioned has one slot, 0, held at its owner's epoch). Without it, the plugin sees nothing of this: slots are the hub's business, events simply arrive, and its state is fenced by node. Offering `SLOTS` is optional, but the hub refuses a plugin without it for a node that has to know its slots: one that keeps state on the server in such a scene, or a source that is to read only its share. Remote plugins may be in such a scene too: each server expects one of its own, with the same `--id`.

**Claims.** Right after `InitializeResponse`, and before any event, the hub sends a `SlotClaim` (`slots`: the scene's slot count; `ranges`: `SlotRange { from, to }`, `to` excluded; `epoch`; `key`, below): the plugin handles these slots here from now on. Claims add up: a slot stays the plugin's until a `SlotRelease` names it. A new connection starts from nothing, and the hub claims what it holds again. A slot's epoch rises each time it moves between servers.

**Events.** With `SLOTS`, every `EVENT` the hub sends has `slot` and `slot_epoch` in its header: the event's slot and the epoch it's held at here. A plugin sending an output that starts a new trace (`input_seq = 0`, for example a timer's) may put the slot it belongs to in `slot`: it must be one claimed to it, else the event is NACKed (not to retry); the output then stays in that slot. Without `slot`, a new trace's slot comes from the scene's partition key as usual. An output linked to an input stays on its input's slot.

**Releases.** Before a slot moves to another server, the hub stops sending its events and sends `SlotRelease { request_id, ranges }`: the plugin stops using those slots (it finishes what's in flight, saves what it keeps in memory for them) and answers `SlotReleased { request_id }`. No event of a released slot follows. A plugin that doesn't answer delays the move until the hub's drain timeout; a lost connection counts as an answer.

**Filtering.** When a source runs on several servers at once and is to read only its share of an input they all see, its claims carry `key`: the node's partition key, as dot paths into the events it emits (`a.b`, `a[0]`, `a["k"]`). The source then emits only the events whose key falls in a slot claimed to it, so each event is emitted by one server: the slot is the key's hash modulo `slots`, the hash as the hub computes it for `partition_hash` ([section 7.2](#72-metadata)): with one path naming an integer, the integer itself (two's complement as u64); otherwise XXH3-64 (seed 0) of the key's bytes: a string's UTF-8, bytes as they are, an integer in decimal, anything else (a missing field: nothing) its JSON form (keys sorted, times RFC 3339 in UTC with 0, 3, 6 or 9 fraction digits, bytes base64); several paths: each part as a u32 LE length and its bytes. Its progress (a cursor, what it has read) is best kept per slot, in its state on the server under each slot, so a slot's progress moves with it. A source whose manifest says it can filter by templates (`filter_keys`, [plugin specification](plugin-spec.md)) may get `key_template` instead of `key`: the node's key as a template, rendered from each event as [section 7.2](#72-metadata) says; the slot is the rendered text's XXH3-64 modulo `slots`. A source that can't render it (it didn't declare it) emits everything. Without `key` (empty) and `key_template`, it emits everything, as without `SLOTS`. A source that waits for the first claim before reading never reads a slot it doesn't hold.

**State by slot.** Keys stay the node's (one key space, whatever the slot: a slot count change doesn't strand them), but each request says which slot it's made for: `StateGet`, `StateScan` and `StateCommit` carry `slot` (unset: slot 0). The hub answers `NOT_HELD` for a slot it doesn't hold here, and fences the request by the slot's epoch: a server that lost the slot gets `FENCED`. A plugin keeps the keys of one partition key within the slot of that key's events (the events of one key all come in one slot); one whose own timers scan its state per slot (windows, scheduled outputs) puts the slot in those keys, so each server scans only its own. `StateOutbox` isn't fenced (it only reads).

## 25. Blobs (capability `BLOB_REF`)

The hub keeps a **blob store**: bytes too large to travel inside an event, kept once and named by a `BlobRef`. Blobs carry two things:

- **Whole events** too large for where they go. An `EVENT` frame whose header has `blob` set carries a `BlobRef` as its body instead of an `Event`; the blob holds the encoded `Event`, exactly the bytes the body would have been. The hub sends events this way when a scene allows it and an event is over its target's limit, and a producer sends its own this way when its event is over `max_event_bytes` and `blob_fallback` is set.
- **Payload fields** of type `BLOB_REF` ([section 11.1](#111-payloads)): a file, an image, a document handed along by reference.

A plugin offers `BLOB_REF` in `Initialize`; the hub enables it when it has a store (on a single server a folder, in a cluster the instances' shared files). The reference SDK offers it always and handles blob events for the plugin: they arrive in its handlers as ordinary events, and its outputs over the limit go as blobs. A plugin without the capability never gets a blob event: one meant for it is dead-lettered (and reported to the scene's error catch) instead.

```proto
message BlobRef {
  string id = 1;                              // the blob's name in the hub's store
  uint64 size = 2;                            // its length in bytes
  bytes sha256 = 3;                           // its SHA-256 (32 bytes), or empty: not known
  string content_type = 4;                    // the bytes' media type, if known
  google.protobuf.Timestamp expire_time = 5;  // after this the hub may have deleted it
  oneof access {                              // set by the hub, for this connection only
    string path = 6;                          // a file the plugin may read itself
    string url = 7;                           // a short-lived URL to GET
  }
}
```

**Receiving a blob event.** The frame's `seq`, `metadata` and `attempt` are the event's, as always. The plugin reads the blob's bytes from `path` or `url` when the reference has one, else through the hub (`BLOB_READ`), decodes them as an `Event` and handles it like any other, answering by the frame's `seq` (`ACK`, `NACK`, a transform's outputs with `input_seq`). It must have read the bytes before it answers: once the event is acknowledged (or dead-lettered), the hub deletes its blob. A blob it can't read (gone, its size not what the reference says) is a failure not worth retrying: `NACK` with `retry = false`.

**Sending a blob event.** The producer creates a blob, writes the encoded `Event` into it, then sends an `EVENT` frame with `blob` set and the `BlobRef` the hub gave it as the body. The hub checks that this connection created the blob and hasn't named it in an event before, and that the blob holds `size` bytes; otherwise it answers `NACK` (`retry = false`). Credit, byte credit and seqs count the frame as sent (its body is the reference). A blob is never sent twice: an event sent again after a lost connection goes in a new blob.

**Creating a blob.** `BlobCreate { request_id, size, sha256, content_type, direct }`, answered by `BlobCreated { request_id, blob | error, target }`. `size` is exact; `sha256` is optional (when given, the hub checks it against bytes sent with `BLOB_WRITE`; a plugin writing a target itself is trusted). With `direct`, the plugin would rather write the bytes itself, and the hub may give it a `target`: a `path` (a local plugin on a server with a folder store: write the whole file there and close it before naming the blob) or a `url` (one `PUT` of exactly `size` bytes). Without a target, the plugin sends the bytes with `BlobWrite { blob_id, offset, data, last }`: parts in order from offset 0, each at most 1 MiB, `last` on the final one; the hub answers `BlobWritten { blob_id, error }` after the last part or at the first failure (a part out of order, more bytes than declared, fewer at the end, a SHA-256 that doesn't match), and the blob is then complete. A plugin may write several blobs at once, but each blob's parts in order. A blob left unfinished for 10 minutes is dropped. A connection may name in events only blobs it created; it remembers its newest 4096 created and not yet sent.

**Reading a blob.** `BlobRead { request_id, blob_id, offset, max_bytes }` (`max_bytes` 0: the hub's chunk, at most 1 MiB), answered by `BlobData { request_id, offset, data, eof, error }`. Several reads may be outstanding; each answer names its request. A plugin reads the blobs it's handed (an event's, a field's).

**Fields.** A plugin sees `BLOB_REF` values only where its schemas declare `BLOB_REF` fields. Where an edge's mapping turns a field from one type into the other, the hub converts it, by the target's schema: a reference into `BYTES` (or `STRING`) by reading the blob, and `BYTES` into a reference by writing one; it reads at most `[blobs] max_fetch_bytes` (64 MiB by default) for this, and fails the mapping for a larger blob. An edge without a mapping passes references as they are where its target declares them too; where the target declares bytes or text there instead, the hub converts them the same way. The other way round isn't converted: a plugin declaring a `BLOB_REF` field may get `BYTES` (or `STRING`) there from a producer that sends bytes, so it takes either. The hub sets no `access` on references in fields: read them through the hub. A field's blob is kept until its `expire_time` (by default a day after it was written).

**Lifetime.** The hub deletes an event's blob once the event is delivered, dead-lettered or dropped; every blob goes when its `expire_time` passes, at the latest. Blob ids are long and random, so a blob can't be found by guessing one, and an `access` path or URL is good for this connection only (a URL expires within minutes).

## 26. Distributed tracing (capability `TRACING`)

With `TRACING`, a plugin reports the key steps of its work on an event as **spans**, and the hub exports them with its own, in the event's trace. The plugin needs no tracing backend, no settings and no OpenTelemetry library: spans go over the hub connection, and the hub adds what it knows (scene, node, plugin) and puts the node's name in front of theirs.

A plugin offers `TRACING` in `Initialize`; the hub enables it when it exports traces. Without it a plugin MUST NOT send `SPANS` or set `span`. The reference SDK offers it always, and makes the span of each event a plugin handles.

**Which events.** The hub sets `FrameHeader.span` on an `EVENT` whose trace is recorded: it names the trace and the hub's span of this delivery. An event without it isn't recorded, and the plugin makes no spans for it, so tracing costs nothing there. A span's parent is the delivery's span, or another of the plugin's own spans in the same trace. The outputs a transform sends with an `input_seq` need nothing: the hub ties them to their input.

**Starting a trace.** An event that isn't about an input (a source's, a transform's with `input_seq = 0`) starts a trace. The work that led to it comes before the hub sees the event, so a producer that wants spans about that work decides itself whether the trace is recorded. The hub tells it how with `TraceControl { sample_rate, continue_traces }`, sent after `InitializeResponse` to a `SOURCE` or `TRANSFORM`, and again on a change:

- The input came with a caller's `traceparent` and `continue_traces` is true: with its sampled flag set and `sample_rate` above 0, the trace is recorded: use the caller's trace id, and the caller's span as the first span's parent. Otherwise put the `traceparent` into the header and make no spans; the hub decides.
- Otherwise record a new trace with probability `sample_rate`: pick a random, non-zero trace id of 16 bytes; the first span has no parent (`parent_span_id = 0`).

A recorded trace's event carries `span` with the trace id and the plugin's span it comes from. The hub takes both over: the trace id becomes the event's, and the hub's spans go under the plugin's. When the plugin decided not to record, it sets `span` with `span_id = 0`, so the hub doesn't decide again. With neither field set, the hub decides as it does for a plugin without the capability; `span` wins over `traceparent`. Until its first `TraceControl` on a connection a plugin leaves the decision to the hub.

**Sending spans.** `Spans { spans, dropped }`, at any time after acceptance, in batches of at most 512 spans; nothing answers it. A `Span` is sent once, when it's finished:

| Field | |
|---|---|
| `trace_id`, `span_id` | The trace's 16 bytes; a random 64-bit number, never 0. |
| `parent_span_id` | The span it's part of. |
| `name` | What was done, in few words and without values: `write batch`, `POST`, `decode`. Names are grouped by, so no ids or paths in them. |
| `kind` | `INTERNAL`, `SERVER` (a request handled), `CLIENT` (a request or query made), `PRODUCER` / `CONSUMER` (a message handed to, taken from a broker). |
| `start_time`, `finish_time` | Wall-clock times. |
| `attributes` | Payload fields (strings, integers, floats, booleans), named as in [OpenTelemetry's semantic conventions](https://opentelemetry.io/docs/specs/semconv/) where one fits. At most 32. |
| `error` | Why the step failed; unset when it didn't. |

- **No payloads, no secrets.** Spans leave for another system with other readers. A URL's path or query, a statement's values, credentials: leave them out.
- **Never in the way.** Spans are best effort. A plugin MUST NOT hold up an event for them: keep a bounded queue, drop spans when it's full and report how many in `dropped`. A lost connection may lose some. They use no credit and no event seq.
- **Key steps only**: a query, a request, a script's run, a commit; not a span per function. A trace of an event through ten nodes is read by a person.
- The hub skips a span it can't read (wrong id lengths, no name) and the ones over 512 in a message, and counts them; neither closes the connection.

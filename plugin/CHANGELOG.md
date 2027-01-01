# Changelog

What changed in each version of `flwrs-plugin`. From 0.1.0 on, minor and patch versions keep existing plugins working.

## 0.1.0

- **Several events at once:** `Transform::handler` gives the runner a function for events that don't depend on each other, and `TransformRunnerConfig::with_max_concurrent` says how many it handles at once, each on a thread of its own (worth it from about 0.1 ms of computing per event). Outputs still go out in the order of their inputs. Without them a transform handles one event at a time, as before. The config gained a field: build it with `new` and the `with_*` methods.
- **Less work per event:** a connection is read through a buffer, and frames sent shortly after each other go out in one write. An event on its own is still written at once.
- **Manifest:** `state` values may be `shared` (`StateKind::Shared`): a store any number of a node's instances may use at once. Also `state.when` (only nodes with these settings keep state) and `shares_input` (a source that runs on one server by default, but can share its input). `StateDecl::kind_for` returns an `Option`: `None` for a node that keeps none.
- A configurator's pre-flight check gets the machine's cloud identity from the server's environment (`AWS_*`, `AZURE_*`, `GOOGLE_*` and the like), as the plugin does.

## 0.0.17

Adds `source::LocalSink::with_traceparent` (an event goes on with its caller's W3C trace, where the server traces events), and the optional `TRACING` capability, offered by every runner (`plugin::trace`: spans of a plugin's own steps, exported by the server; `LocalSink::begin` / `under`, `Confirmation::within`). Protocol additions `TRACE_CONTROL` / `SPANS`, `FrameHeader.traceparent` / `span` and `EventMetadata.sampled` / `parent_span_id` / `enqueue_time`, still protocol version 2.

## 0.0.16

Adds the optional `BLOB_REF` capability, offered by every runner (`plugin::blob`: events too large for their scene travel as blobs, read for the plugin by the runners before it sees them, and an output over the hub's `max_event_bytes` is sent as one when the hub allows it (`InitializeResponse.blob_fallback`); `Blobs` (`InitializeRequest::blobs`) reads and makes blobs for the new `BLOB_REF` field type), and `InitializeResponse.max_event_bytes`. Protocol additions `BLOB_CREATE` / `BLOB_CREATED` / `BLOB_WRITE` / `BLOB_WRITTEN` / `BLOB_READ` / `BLOB_DATA`, `FrameHeader.blob`, `FieldType.BLOB_REF`, still protocol version 2.

## 0.0.15

Adds the optional `SLOTS` capability (`plugin::slots`: a partitioned scene's plugin is told which slots it holds here (`SlotClaim` / `SlotRelease`, answered by `SLOT_RELEASED`; the plugin traits' `claim_slots` / `release_slots` hooks), delivered events carry their `slot` and `slot_epoch` (`InboundEvent.slot`), `LocalSink::emit_in_slot` / `emit_confirmed_in_slot`, and `State::in_slot` with `StateError::NotHeld`), `plugin::partition` (partition keys and their hash as the hub computes them, for sources filtering their input by slot; feature `key-template` for keys written as templates), and in `package` the manifest's `slots`, `partitioning` and `filter_keys`. Protocol additions `SLOT_CLAIM` / `SLOT_RELEASE` / `SLOT_RELEASED`, `FrameHeader.slot` / `slot_epoch`, `EventMetadata.partition_key` / `partition_hash`, still protocol version 2. `InboundEvent` gained fields.

## 0.0.14

Adds the optional capabilities `RESERVATIONS` (`plugin::reservations`: a running plugin reserves devices, paths and locations it uses exclusively), `REDIRECT` (offered by the runners: a cluster's hub may send a plugin to the hub running its node), `STATE` (`plugin::state`: a node's keyed state kept by the hub, with an outbox for exactly-once commits) and `CREDIT_BYTES` (offered by the runners: a producer's credit counted in event bytes too; a consumer may declare `max_unacked_bytes`, `with_max_unacked_bytes` on the sink and transform runner configs), `plugin::fence` (the node's ownership epoch, for plugins fencing a store of their own); several hubs on the command line (`--host a,b`, `--port` one or one per host: `cli::Bootstrap::port` is now a `HubPorts`); and in `package` manifest version 3 (targets with their own requirements, executable and configurator, probes; `capabilities`, `targets`, `merge`), `x-flwrs-requires`, `x-flwrs-resource`, manifest `state`, and the configurator's `machines`. Protocol additions `RESERVE` / `RESERVE_RESULT` / `RELEASE`, `STATE_*`, `Credit.bytes`, still protocol version 2. The runner configs gained fields: build them with `new` and the `with_*` methods.

## 0.0.13

Adds the optional `EVENT_LOG` capability (`plugin::event_log`: a plugin offers the events it kept, paged, searched and followed over the hub; protocol additions `EVENT_LOG_QUERY` / `EVENT_LOG_RESULT` / `EVENT_LOG_CANCEL`, still protocol version 2), and in `package` launch args delivered `"via": "none"` (settings only a configurator reads, such as a preset's form).

## 0.0.12

Changes no API: its locks are `parking_lot`'s (a panic inside one no longer makes every later lock fail).

## 0.0.11

Adds the optional `LIVE_FEED` capability (`plugin::live`; protocol additions `LIVE_FEED` / `LIVE_FEED_CONTROL`, still protocol version 2), and in `package` upload lists, `x-flwrs-platforms`, `x-flwrs-device`, `x-flwrs-graph` (a graph setting with its catalog file), code fields inside schema `$defs` (for editors), the configurator's pre-flight and describe modes, and `runtime_defaults.is_critical_path`.

## 0.0.10

Adds `x-flwrs-template` (a package file an editor fills an empty field with; `LaunchSpec::template_fields`, and the file is one of `file_references`). The protocol is unchanged from 0.0.3.

## 0.0.9

Adds core counts (the manifest's `threads`: how a plugin takes one, `{"via": "arg" | "env", "name", "value"}`; `cli::Bootstrap::threads` for `--threads`; `rt::runtime(threads)` builds the tokio runtime: 1 = single-threaded, N = the main thread + N - 1 workers), an async `drain` on every plugin trait (awaited before `shutdown`: stop servers there; it works on a single-threaded runtime), `x-flwrs-listen` for listen-address settings, and fixes a configurator that wouldn't start when the package folder path is relative.

## 0.0.8

Adds `source::LocalSink::emit_tracked` (several events in flight, each with a `Confirmation`; `Unconfirmed` tells a NACK from a lost connection) and `is_connected` / `is_ready`, `Sink::shutdown_started` (a hint when `Shutdown` arrives, so long waits can end), credit handed to waiting senders in order (longest-waiting first) instead of waking them all, and the configurator contract in `package` (`package::configure`: local configurators and the remote form).

## 0.0.7

Adds `transform::LocalSink::emit_confirmed` and conversions from the protobuf schema types to the schema builder (for schemas a node's settings carry).

## 0.0.6

Adds manifest version 2 to `package` (per-node payload schemas, `ui`, the launch-args annotations and `launch::LaunchSpec` with its launch plan and limits; the `json` launch-args style is gone) and `cli::read_json` / `read_text`.

## 0.0.5

Added the `cli` feature and `LocalSink::ready`.

## 0.0.4

Added the `package` feature.

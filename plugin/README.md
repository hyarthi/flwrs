# flwrs-plugin

The plugin protocol and reference Rust SDK for [flwrs](https://github.com/hyarthi/flwrs), a lightweight server for pluggable workflows (data flows), inspired by Node-RED.

A flwrs plugin is a standalone executable that the server launches (or that runs on another machine) and that connects back to the server's hub over TCP. This crate gives you:

- the protocol messages, generated from [`schema/*.proto`](schema) (`flwrs.protocol`, and the typed payload model `flwrs.payload`);
- the wire framing (`plugin::frame`): length-prefixed frames with a protobuf `FrameHeader`;
- the `Source`, `Transform` and `Sink` traits, and runners (`SourceRunner`, `TransformRunner`, `SinkRunner`) that handle the connection, `Initialize`, heartbeats, credit-based flow control, acknowledgements, reconnecting with backoff, logging to the hub and shutdown;
- live feeds (`plugin::live`, the optional `LIVE_FEED` capability): a `LiveFeedPublisher` whose channels (stats as JSON, a preview as JPEG, …) the hub shows in the web UI, sent only while someone watches them;
- with the `tls` feature (on by default), connecting to the hub's TLS listener, with an optional client certificate (`ConnectionConfig::with_tls`, or the `FLWRS_TLS_*` environment variables);
- with the `cli` feature (off by default), the bootstrap arguments the server passes (`--id --host --port --log-level --token`) as a clap struct, `cli::Bootstrap`, to flatten into your own arguments;
- with the `package` feature (off by default), the plugin package format (`package`): the `manifest.json` model and its validation, the launch-args rules (how a node's `launch_args` become command-line arguments), and the checks the server runs on an uploaded package ZIP. The server and `flwrs-trellis` share this code, so tools built on it accept exactly what the server accepts.

> **Status:** 0.1.0 released, with the first official flwrs release. This version speaks plugin protocol version 2 (framing version 2), which isn't compatible with 0.0.2 and earlier. 0.0.4 added the `package` feature; 0.0.5 added the `cli` feature and `LocalSink::ready`; 0.0.6 adds manifest version 2 to `package` (per-node payload schemas, `ui`, the launch-args annotations and `launch::LaunchSpec` with its launch plan and limits; the `json` launch-args style is gone) and `cli::read_json` / `read_text`; 0.0.7 adds `transform::LocalSink::emit_confirmed` and conversions from the protobuf schema types to the schema builder (for schemas a node's settings carry); 0.0.8 adds `source::LocalSink::emit_tracked` (several events in flight, each with a `Confirmation`; `Unconfirmed` tells a NACK from a lost connection) and `is_connected` / `is_ready`, `Sink::shutdown_started` (a hint when `Shutdown` arrives, so long waits can end), credit handed to waiting senders in order (longest-waiting first) instead of waking them all, and the configurator contract in `package` (`package::configure`: local configurators and the remote form); 0.0.9 adds core counts (the manifest's `threads`: how a plugin takes one, `{"via": "arg" | "env", "name", "value"}`; `cli::Bootstrap::threads` for `--threads`; `rt::runtime(threads)` builds the tokio runtime: 1 = single-threaded, N = the main thread + N - 1 workers), an async `drain` on every plugin trait (awaited before `shutdown`: stop servers there; it works on a single-threaded runtime), `x-flwrs-listen` for listen-address settings, and fixes a configurator that wouldn't start when the package folder path is relative; 0.0.10 adds `x-flwrs-template` (a package file an editor fills an empty field with; `LaunchSpec::template_fields`, and the file is one of `file_references`). The protocol is unchanged from 0.0.3. 0.0.11 adds the optional `LIVE_FEED` capability (`plugin::live`; protocol additions `LIVE_FEED` / `LIVE_FEED_CONTROL`, still protocol version 2), and in `package` upload lists, `x-flwrs-platforms`, `x-flwrs-device`, `x-flwrs-graph` (a graph setting with its catalog file), code fields inside schema `$defs` (for editors), the configurator's pre-flight and describe modes, and `runtime_defaults.is_critical_path`. 0.0.12 changes no API: its locks are `parking_lot`'s (a panic inside one no longer makes every later lock fail). 0.0.13 adds the optional `EVENT_LOG` capability (`plugin::event_log`: a plugin offers the events it kept, paged, searched and followed over the hub; protocol additions `EVENT_LOG_QUERY` / `EVENT_LOG_RESULT` / `EVENT_LOG_CANCEL`, still protocol version 2), and in `package` launch args delivered `"via": "none"` (settings only a configurator reads, such as a preset's form). 0.0.14 adds the optional capabilities `RESERVATIONS` (`plugin::reservations`: a running plugin reserves devices, paths and locations it uses exclusively), `REDIRECT` (offered by the runners: a cluster's hub may send a plugin to the hub running its node), `STATE` (`plugin::state`: a node's keyed state kept by the hub, with an outbox for exactly-once commits) and `CREDIT_BYTES` (offered by the runners: a producer's credit counted in event bytes too; a consumer may declare `max_unacked_bytes`, `with_max_unacked_bytes` on the sink and transform runner configs), `plugin::fence` (the node's ownership epoch, for plugins fencing a store of their own); several hubs on the command line (`--host a,b`, `--port` one or one per host: `cli::Bootstrap::port` is now a `HubPorts`); and in `package` manifest version 3 (targets with their own requirements, executable and configurator, probes; `capabilities`, `targets`, `merge`), `x-flwrs-requires`, `x-flwrs-resource`, manifest `state`, and the configurator's `machines`. Protocol additions `RESERVE` / `RESERVE_RESULT` / `RELEASE`, `STATE_*`, `Credit.bytes`, still protocol version 2. The runner configs gained fields: build them with `new` and the `with_*` methods. 0.0.15 adds the optional `SLOTS` capability (`plugin::slots`: a partitioned scene's plugin is told which slots it holds here (`SlotClaim` / `SlotRelease`, answered by `SLOT_RELEASED`; the plugin traits' `claim_slots` / `release_slots` hooks), delivered events carry their `slot` and `slot_epoch` (`InboundEvent.slot`), `LocalSink::emit_in_slot` / `emit_confirmed_in_slot`, and `State::in_slot` with `StateError::NotHeld`), `plugin::partition` (partition keys and their hash as the hub computes them, for sources filtering their input by slot; feature `key-template` for keys written as templates), and in `package` the manifest's `slots`, `partitioning` and `filter_keys`. Protocol additions `SLOT_CLAIM` / `SLOT_RELEASE` / `SLOT_RELEASED`, `FrameHeader.slot` / `slot_epoch`, `EventMetadata.partition_key` / `partition_hash`, still protocol version 2. `InboundEvent` gained fields. 0.0.16 adds the optional `BLOB_REF` capability, offered by every runner (`plugin::blob`: events too large for their scene travel as blobs, read for the plugin by the runners before it sees them, and an output over the hub's `max_event_bytes` is sent as one when the hub allows it (`InitializeResponse.blob_fallback`); `Blobs` (`InitializeRequest::blobs`) reads and makes blobs for the new `BLOB_REF` field type), and `InitializeResponse.max_event_bytes`. Protocol additions `BLOB_CREATE` / `BLOB_CREATED` / `BLOB_WRITE` / `BLOB_WRITTEN` / `BLOB_READ` / `BLOB_DATA`, `FrameHeader.blob`, `FieldType.BLOB_REF`, still protocol version 2. 0.0.17 adds `source::LocalSink::with_traceparent` (an event goes on with its caller's W3C trace, where the server traces events), and the optional `TRACING` capability, offered by every runner (`plugin::trace`: spans of a plugin's own steps, exported by the server; `LocalSink::begin` / `under`, `Confirmation::within`). Protocol additions `TRACE_CONTROL` / `SPANS`, `FrameHeader.traceparent` / `span` and `EventMetadata.sampled` / `parent_span_id` / `enqueue_time`, still protocol version 2. 0.1.0 changes no API: a configurator's pre-flight check gets the machine's cloud identity from the server's environment (`AWS_*`, `AZURE_*`, `GOOGLE_*` and the like), as the plugin does.

## Writing a sink

```rust,ignore
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SinkError};
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::sink::plugin::Sink;
use flwrs_plugin::sink::runner::{SinkRunner, SinkRunnerConfig};

struct Printer;

impl Sink for Printer {
    fn initialize(&mut self, id: String, _: LogLevel) -> Result<InitializeRequest, InitializeError> {
        // Declare the payload this sink accepts; it must match the package's manifest.
        Ok(InitializeRequest::new()
            .with_id(id)
            .with_version(self.version())
            .with_in_schema(/* a SchemaDefinition */))
    }
    // Ok (when the future finishes) acknowledges the event; an error rejects
    // it (SinkError::retryable: the hub delivers it again later). Several
    // events may run at once with SinkRunnerConfig::with_max_concurrent.
    async fn consume_event(&self, event: InboundEvent) -> Result<(), SinkError> {
        println!("{:?} (attempt {})", event.payload, event.attempt);
        Ok(())
    }
    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }
    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").into()
    }
}

/// The server passes --id, --host, --port and --log-level (the token is in
/// FLWRS_TOKEN), then the node's launch args as the plugin's own flags.
#[derive(clap::Parser)]
struct Args {
    #[command(flatten)]
    bootstrap: flwrs_plugin::cli::Bootstrap, // feature `cli`
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = <Args as clap::Parser>::parse();
    let config = SinkRunnerConfig::new(
        args.bootstrap.id.clone(),
        args.bootstrap.log_level(),
        args.bootstrap.connection(),
    );
    SinkRunner::initialize(Printer, config).await?.run().await?;
    Ok(())
}
```

A source emits through the `LocalSink` it gets in `initialize`: `emit` waits for credit, `emit_confirmed` also for the hub's answer, and `ready` waits for credit without sending (cancel-safe), so a source can drop data that would go out stale instead of queueing it.

The flwrs repository's [`plugins/http_sink`](https://github.com/hyarthi/flwrs/tree/main/plugins/http_sink) (a sink) and [`plugins/ticker`](https://github.com/hyarthi/flwrs/tree/main/plugins/ticker) (a source) are complete examples, including their package files.

## Tracing

When the server records an event's trace, the SDK makes a span of the plugin's work on it (`handle`), and `plugin::trace` adds the steps inside. Nothing needs setting up. For an event that isn't recorded the same calls do nothing.

```rust,ignore
use flwrs_plugin::plugin::trace;

async fn consume_event(&self, event: InboundEvent) -> Result<(), SinkError> {
    // A step: its time, and its error if it fails.
    let row = trace::span("render").run_sync(|| self.render(&event.payload))?;

    // A request to another system, with the trace sent on.
    let mut span = trace::client("POST").with("server.address", &*self.host);
    let mut request = self.request(row);
    if let Some(traceparent) = span.traceparent() {
        request = request.header("traceparent", traceparent);
    }
    span.run(self.send(request)).await
}
```

- `trace::span`, `client` and `producer` start a span under the current one. That's known within the task handling the event; elsewhere (`tokio::spawn`, `spawn_blocking`, a batch written later) take `event.trace().cloned()` along and use `trace::start_in`, or `TraceContext::scope` / `sync_scope`.
- `Span::run` and `run_sync` make the span the current one for what they run, and mark it failed on an `Err`. A span ends when it's dropped.
- A source starts traces: `let span = sink.begin(SpanKind::Server, "POST /in", caller_traceparent)`, then emit through `sink.under(&span)`. With `emit_tracked`, `confirmation.within(span)` keeps the span open until the hub has answered.
- Name a span by what's done, without values, and keep payloads and secrets out of its attributes (`Span::set`, `with`).

## Packaging and testing

[`flwrs-trellis`](https://crates.io/crates/flwrs-trellis) is the developer toolkit for plugins: it packages a plugin as a ZIP the server accepts, checks it against the protocol, runs behaviour tests and benchmarks. In a Rust plugin crate, add it as a dev-dependency and run it from your integration tests:

```toml
[dev-dependencies]
flwrs-trellis = "0.1.0"
```

```rust,ignore
#[tokio::test]
async fn follows_the_protocol() {
    let target = flwrs_trellis::Target::from_package(std::path::Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_my-plugin"));
    let results = flwrs_trellis::Audit::new(target).run().await;
    assert!(results.iter().all(|r| r.outcome == flwrs_trellis::Outcome::Pass));
}
```

## Other languages

The contract is the protocol, not this crate: any executable that speaks the framing and the messages in `schema/` is a plugin. The protocol is specified in [`docs/protocol.md`](https://github.com/hyarthi/flwrs/blob/main/docs/protocol.md), the repository has minimal examples in Python, Go, TypeScript and Java, and `flwrs-trellis` packages, audits, tests and benchmarks a plugin in any language.

## License

Apache-2.0

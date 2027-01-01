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

> **Status:** 0.1.0 is the first official release. It speaks [plugin protocol](https://github.com/hyarthi/flwrs/blob/main/docs/protocol.md) version 2. What changed when: the [changelog](https://github.com/hyarthi/flwrs/blob/main/plugin/CHANGELOG.md).

## Writing a sink

New to flwrs plugins? [Writing a plugin](https://github.com/hyarthi/flwrs/blob/main/docs/writing-a-plugin.md) goes from an empty folder to a plugin running in a workflow.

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

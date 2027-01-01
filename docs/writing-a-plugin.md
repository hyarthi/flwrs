# Writing a plugin

From an empty folder to a plugin running in a scene. At the end you'll have a small transform that adds a thermometer reading's value in Fahrenheit, tested and packaged, and know where to go for more.

You need Rust, and a flwrs server to install the plugin on ([installing](running.md)). Another language? Read the first two sections, then [In other languages](#in-other-languages).

1. [How a plugin works](#how-a-plugin-works)
2. [The package's files](#1-the-packages-files)
3. [The code](#2-the-code)
4. [Testing](#3-testing)
5. [Packaging and installing](#4-packaging-and-installing)
6. [Using it in a scene](#5-using-it-in-a-scene)
7. [In other languages](#in-other-languages)
8. [Where to go next](#where-to-go-next)

## How a plugin works

A plugin is an executable. The server starts one process per node, passes it an id and an address on the command line, and the plugin connects back over TCP. It introduces itself with its version and the payloads it takes and gives, and from then on events flow. The SDK does all of that. You write what happens to an event.

There are three types: a **source** emits events, a **transform** turns events into others, a **sink** consumes them.

## 1. The package's files

Install the plugin toolkit, [trellis](../trellis/README.md), and make a crate:

```sh
cargo install flwrs-trellis --locked
cargo new to-fahrenheit && cd to-fahrenheit
mkdir schema
```

`manifest.json` says what the plugin is:

```json
{
  "manifest_version": 3,
  "id": "to-fahrenheit",
  "name": "To Fahrenheit",
  "version": "0.1.0",
  "type": "TRANSFORM",
  "description": "Adds a reading's temperature in Fahrenheit.",
  "executable": "bin/to-fahrenheit",
  "launch_args_schema": "schema/launch_args.json",
  "payload_schemas": { "in": "schema/in.json", "out": "schema/out.json" },
  "ui": { "categories": ["Examples"] }
}
```

`schema/in.json` lists the fields it takes, and `schema/out.json` the ones it gives. The server checks mappings against them, and the editor offers them by name.

```json
{ "fields": [
  { "key": "device", "type": "STRING", "description": "Which thermometer" },
  { "key": "celsius", "type": "F64", "description": "Its reading" }
] }
```

```json
{ "fields": [
  { "key": "device", "type": "STRING", "description": "Which thermometer" },
  { "key": "celsius", "type": "F64", "description": "Its reading" },
  { "key": "fahrenheit", "type": "F64", "description": "The reading in Fahrenheit" }
] }
```

`schema/launch_args.json` describes a node's settings as a JSON Schema. The web UI makes its form from it, and the server passes each one as a command-line flag, here `--decimals 1`:

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "type": "object",
  "additionalProperties": false,
  "properties": {
    "decimals": {
      "type": "integer", "minimum": 0, "maximum": 6, "default": 1,
      "description": "Decimal places of the result."
    }
  }
}
```

## 2. The code

`Cargo.toml`:

```toml
[package]
name = "to-fahrenheit"
version = "0.1.0"      # the same as in manifest.json
edition = "2024"

[dependencies]
clap = { version = "4", features = ["derive"] }
flwrs-plugin = { version = "0.1.0", features = ["cli"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

`src/main.rs`:

```rust,ignore
use clap::Parser;
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest, SchemaDefinition};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, TransformError};
use flwrs_plugin::schema::payload::{Field, FieldValue, PluginPayload, field_value::Value};
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::schema::rules;
use flwrs_plugin::transform::local_sink::LocalSink;
use flwrs_plugin::transform::plugin::Transform;
use flwrs_plugin::transform::runner::{TransformRunner, TransformRunnerConfig};

/// What the server passes (--id, --host, --port, …), then the node's settings.
#[derive(Parser)]
struct Args {
    #[command(flatten)]
    bootstrap: flwrs_plugin::cli::Bootstrap,
    #[arg(long, default_value_t = 1)]
    decimals: i32,
}

struct ToFahrenheit {
    decimals: i32,
}

/// The same files the manifest names, so the two can't differ.
fn schema(json: &str) -> SchemaDefinition {
    rules::parse_json(json).expect("a valid schema file").into()
}

impl Transform for ToFahrenheit {
    /// Who this plugin is, and the payloads it takes and gives.
    fn initialize(
        &mut self,
        id: String,
        _: LogLevel,
        _: LocalSink,
    ) -> Result<InitializeRequest, InitializeError> {
        Ok(InitializeRequest::new()
            .with_id(id)
            .with_version(self.version())
            .with_in_schema(schema(include_str!("../schema/in.json")))
            .with_out_schema(schema(include_str!("../schema/out.json"))))
    }

    /// One event in, its outputs back: none, one or several.
    fn process_event(&mut self, event: InboundEvent) -> Result<Vec<PluginPayload>, TransformError> {
        let mut payload = event.payload;
        let celsius = payload.fields.iter().find(|f| f.key == "celsius");
        let Some(Value::F64(celsius)) = celsius
            .and_then(|f| f.value.as_ref())
            .and_then(|v| v.value.clone())
        else {
            // Refused for good: trying again wouldn't help.
            return Err(TransformError::new("the event has no celsius"));
        };
        let scale = 10f64.powi(self.decimals);
        let fahrenheit = ((celsius * 9.0 / 5.0 + 32.0) * scale).round() / scale;
        payload.fields.push(Field {
            key: "fahrenheit".into(),
            value: Some(FieldValue {
                value: Some(Value::F64(fahrenheit)),
            }),
        });
        Ok(vec![payload])
    }

    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }

    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").into()
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let config = TransformRunnerConfig::new(
        args.bootstrap.id.clone(),
        args.bootstrap.log_level(),
        args.bootstrap.connection(),
    );
    let plugin = ToFahrenheit { decimals: args.decimals };
    TransformRunner::initialize(plugin, config).await?.run().await?;
    Ok(())
}
```

`process_event` is where the work happens. When it returns `Ok`, the SDK sends the outputs and acknowledges the input. When it returns an error, the event is refused: for good with `TransformError::new`, or to be delivered again later with `TransformError::retryable`, for problems that may pass.

Sources and sinks look much the same:

- A **sink**'s `consume_event` gets an event. `Ok` acknowledges it, an error refuses it.
- A **source** gets a `LocalSink` in `initialize` and emits through it. `emit` waits until the server can take the event. `emit_confirmed` also waits until the server has it safely.

## 3. Testing

Trellis plays the server's part, so you don't need one to test. First, does the plugin follow the protocol?

```sh
flwrs-trellis audit .
```

Then, does it do its job? A test sends payloads and checks what comes back. `tests/convert.test.toml`:

```toml
name = "adds the reading in Fahrenheit"

[[steps]]
send = "warm.json"
expect_ack = "ack"
expect_outputs = [{ path = "fahrenheit", eq = 70.7 }]

[[steps]]
send = "empty.json"
expect_ack = { nack = { retryable = false } }
```

With `tests/warm.json` and `tests/empty.json`:

```json
{ "device": "t1", "celsius": 21.5 }
```

```json
{ "device": "t1" }
```

```sh
flwrs-trellis test .
# PASS  adds the reading in Fahrenheit (13 ms)
```

`flwrs-trellis bench .` measures throughput, latency and memory. [Trellis' documentation](../trellis/README.md) has all of it, including running these checks from `cargo test`.

## 4. Packaging and installing

```sh
flwrs-trellis package .       # → target/plugins/to-fahrenheit-0.1.0-<platform>.zip
curl -F file=@target/plugins/to-fahrenheit-0.1.0-<platform>.zip http://127.0.0.1:8080/api/plugins
```

Or drop the ZIP on the web UI's Plugins page. The package is for the platform it was built on; `--target` builds for another, such as `aarch64-unknown-linux-gnu` for a Raspberry Pi. If the server asks for a key or refuses uploads, see [Installing plugins](running.md#installing-plugins).

## 5. Using it in a scene

In the scene editor, *To Fahrenheit* is now in the palette, with a *decimals* setting. Put it between a source and a [debug sink](../plugins/debug_sink/README.md), submit the draft and switch the scene on. To try it without a real thermometer, open the node's *Inject* tab and send an event as if the node had emitted it, or put a [ticker](../plugins/ticker/README.md) in front of it, with a mapping that sets `celsius` to a constant.

To change the plugin, raise the version in `Cargo.toml` and `manifest.json`, package it again and upload it as an upgrade on the plugin's page. Running nodes restart with it.

## In other languages

The contract is the [protocol](protocol.md): a length-prefixed frame around protobuf messages, over TCP. Rust is the only SDK so far, but a minimal plugin elsewhere is one file. [Section 16](protocol.md#16-writing-a-minimal-plugin) lists what it must do.

The repository has the same small HTTP sink in four languages to start from:

| Language | Example | Needs on the server's machine |
|---|---|---|
| Python | [`http_sink_python_example`](../examples/plugins/http_sink_python_example) | `python3` with `protobuf` |
| Go | [`http_sink_go_example`](../examples/plugins/http_sink_go_example) | nothing: a native binary |
| TypeScript | [`http_sink_node_example`](../examples/plugins/http_sink_node_example) | Node.js 23.6+ |
| Java | [`http_sink_java_example`](../examples/plugins/http_sink_java_example) | Java 21+ |

With Python, for instance:

```sh
git clone https://github.com/hyarthi/flwrs.git && cd flwrs/examples/plugins/http_sink_python_example
pip install grpcio-tools && ./build.sh        # generates the message classes, writes dist/http-sink-python-example-0.1.0.zip
flwrs-trellis audit dist/http-sink-python-example-0.1.0.zip
```

To make it yours, change what `handle` in `plugin.py` does with an event, the fields in `schema/in.json`, and the id and name in `manifest.json`. The rest of the file is the connection: reading and writing frames, answering pings, reconnecting. Trellis tests, benchmarks and packages plugins in any language.

## Where to go next

- **Settings beyond simple flags:** secrets, uploaded files, code fields, templates, environment variables: [plugin specification, section 3](plugin-spec.md#3-node-settings-the-launch-args-schema).
- **State that survives a restart** and moves with the node in a cluster: [the `STATE` capability](protocol.md#22-state-capability-state).
- **Payloads that depend on a node's settings,** and programs that work them out: [plugin specification](plugin-spec.md#2-the-manifest).
- **Devices, probes and accelerators:** [reservations](protocol.md#20-reservations-capability-reservations) and [probes](probes.md).
- **Complete plugins to read:** the [ticker](../plugins/ticker) (source), the [HTTP sink](../plugins/http_sink) (sink) and the [validate](../plugins/validate) transform.
- **The SDK:** [`flwrs-plugin`](../plugin/README.md), with its API on [docs.rs](https://docs.rs/flwrs-plugin).

# Building

Building the server and its plugins from source. To set up for changing flwrs itself, see [Contributing](../CONTRIBUTING.md).

- [What you need](#what-you-need)
- [Build and run](#build-and-run)
- [Server flavours](#server-flavours)
- [Plugins](#plugins)
- [Other platforms and release builds](#other-platforms-and-release-builds)

## What you need

- **Rust 1.95 or newer.**
- **A C compiler** for the target, for the bundled SQLite, TLS and Lua sources.
- **Node.js 20.19 or newer, with npm**, for the web UI. The build runs `npm ci` and `npm run build` itself, and embeds the result. (`FLWRS_NPM` names another npm.) Barebones builds don't need it.

`protoc` is bundled. The vision source downloads ONNX Runtime once while building.

## Build and run

```sh
git clone https://github.com/hyarthi/flwrs.git && cd flwrs
cargo dev                             # the development server, on http://127.0.0.1:8080
cargo build --release -p flwrs-app    # a release build → target/release/flwrs-app
```

`cargo dev` uses the checked-in `config.dev.toml`: uploads of plugins are allowed from this machine, and Swagger UI is on at `/swagger-ui`. `cargo dev` builds into its own folder, `target/dev`: a plain build of the server enables other dependency features than `cargo test --workspace`, so sharing `target/debug` they'd rebuild a good part of the workspace after each other. It keeps everything the server writes at run time (database, installed plugins, node folders, uploaded files, spool files, telemetry files) under `./.data/`, which is gitignored, so runtime data never mixes with the source tree. To start over, stop the server and run `chmod -R u+w .data && rm -rf .data` (node folders' `config/` are read-only, so a plain `rm -rf` stops there).

A release build starts with a config of your own: see [Installing and running](running.md#configuration).

## Server flavours

Features of the `flwrs-app` crate decide what's in a server:

| Flavour | Build with | What's in it |
|---|---|---|
| `full` | the default | Everything. For now the same as `cluster`. |
| `cluster` | `--no-default-features --features cluster` | `single` + [cluster mode](cluster.md) |
| `single` | `--no-default-features --features single` | `edge` + Swagger UI, the Postgres and MySQL stores, NATS and Kafka stores |
| `edge` | `--no-default-features --features edge` | The web UI, Lua, templates and data formats in mappings, remote plugins and TLS, OpenTelemetry and telemetry files |
| barebones | `--no-default-features` | None of these: a server that runs local plugins, for low-end devices |

Features can be added one by one too, as in `--no-default-features --features telemetry-file`. A server built without a feature can still import scenes that use it, but lists them as problems and won't run them.

## Plugins

```sh
cargo trellis package plugins/ticker               # → target/plugins/ticker-0.1.0-<platform>.zip
cargo trellis package plugins/http_source --flavor edge
```

[Install](running.md#installing-plugins) the package from the web UI or with `curl`. Some plugins have an `edge` flavour, which leaves out what small devices don't need.

## Other platforms and release builds

`--target <triple>` cross-builds the server and packages alike, e.g. `aarch64-unknown-linux-gnu` for a Raspberry Pi.

The release's artefacts for every platform come from `release/release.sh`, in containers: see [Release builds](../release/README.md).

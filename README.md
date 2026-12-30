# flwrs

[![CI](https://github.com/hyarthi/flwrs/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/hyarthi/flwrs/actions/workflows/ci.yml?query=branch%3Amain)
[![Release](https://img.shields.io/github/v/release/hyarthi/flwrs?filter=v*&label=release)](https://github.com/hyarthi/flwrs/releases)
[![Docker](https://img.shields.io/docker/v/hyarthi/flwrs?sort=semver&label=docker)](https://hub.docker.com/r/hyarthi/flwrs)
[![flwrs-plugin](https://img.shields.io/crates/v/flwrs-plugin?label=flwrs-plugin)](https://crates.io/crates/flwrs-plugin)
[![flwrs-trellis](https://img.shields.io/crates/v/flwrs-trellis?label=flwrs-trellis)](https://crates.io/crates/flwrs-trellis)

<img src="flwrs-logo.svg" alt="flwrs logo" width="100" height="100">

A lightweight framework and server for running pluggable dynamic workflows, inspired by [Node-RED](https://nodered.org/).

With flwrs you build workflows (data flows) of any complexity from **pre-compiled plugins** and **configuration**, with little to no code. The same runtime is meant to run both in the data centre and at the edge, for anything from simple automation to complex pipelines, such as running ML/AI models as workflow steps.

> **Status:** 0.1.0 [released](https://github.com/hyarthi/flwrs/releases), the first official release. What's in it:
>
> - the server core, the [plugin protocol](docs/protocol.md) (version 2) with its Rust SDK ([`flwrs-plugin`](https://crates.io/crates/flwrs-plugin)) and a plugin developer toolkit ([`flwrs-trellis`](https://crates.io/crates/flwrs-trellis): package, audit, test, bench, and a benchmark suite for a server and its plugins on a machine; [results](#benchmarks) on a Raspberry Pi 3), and the plugin registry (package upload);
> - a **web UI** served by the server: a visual scene editor (drafts with undo, review and submit; node settings generated from each plugin's schema; an edge mapping editor with a live test; groups with shared core budgets; a canvas for plugins whose settings are a graph, with live per-node stats and video), the live scenes list, plugin pages, an overview with live charts, and the server's own configuration; everything it does is also in the REST API;
> - running scenes: the director launches and supervises plugins (local, or remote over TLS with tokens or client certificates), checks each node before it starts (pre-flight), routes events through bounded queues (credit-based flow control, at-least-once delivery with acks, optionally durable on disk), applies edge mappings (dot notation and Lua), and applies edits to a running scene as a diff, restarting only what changed;
> - **clusters** for data centres ([docs/cluster.md](docs/cluster.md)): several servers on a shared Postgres or MySQL / MariaDB database, scenes placed on the instances that have what they need (plugin builds, devices, labels, accelerators) and moved when one dies, stops or is drained, durable queues taken over safely, remote plugins reaching any instance, any instance answering the API for the whole cluster, rolling upgrades, container images, [Helm charts](deploy/helm/flwrs/README.md) and a [Kubernetes operator](operator/README.md), with plain Kubernetes and systemd examples ([`deploy/`](deploy/));
> - scene export / import between servers, status endpoints, and telemetry export (OpenTelemetry, or local files);
> - thirty-seven base plugins in Rust (HTTP, WebSocket and MQTT in and out, Kafka in and out, NATS in, out and as requests (core, JetStream, KV, object store), push to browsers, files in and out, locally or in object stores (S3, GCS, Azure: watched folders, files followed as they grow, records streamed, batches, resumable transfers, file operations per event), serial devices in, out and both ways by a packet schema, a ticker, Lua scripting, a key-value store (SQLite or Redis: lookups, counters, seen-before checks), SQL databases in, out and per event (PostgreSQL: queries on a schedule or on NOTIFY, new or changed rows, a change stream (logical replication), lookups, batched writes), data formats (CSV, XML, YAML, MessagePack, spreadsheets, Parquet, Avro, Protobuf, schema registries), JSON Schema validation, hashes, webhook signatures, encryption and compression, windowed aggregation, flow control presets, a debug sink with an event log) and a **vision source** (ML models on a camera, an IP camera over RTSP, a GStreamer pipeline or a video: detection, pose, hands and gestures, tracking, rules), plus minimal demo plugins in Python, Go, TypeScript and Java.
>
> Ready-made demos live in [flwrs-demos](https://github.com/hyarthi/flwrs-demos) (below).
>
> See the [roadmap](#roadmap) for what's missing.
> 
> I'm using this project as a learning/test bed to experiment with Rust, edge and heavy-load event systems and various ML/AI models.

## Quickstart (5 minutes)

This builds from source; ready-made builds for Linux, macOS and Windows, with or without the plugins, are on the [releases page](https://github.com/hyarthi/flwrs/releases). You need Rust 1.95+, a C compiler, and Node.js 20.19+ with npm (for the web UI); see *Building* for details. The first builds take a few minutes (on an Apple M2, about 2 for the server and 3 for the two plugins, plus downloading the crates); everything after them takes seconds.

A tiny scene: a ticker sends an event every second, and an HTTP push sink serves them to anyone subscribed over Server-Sent Events.

```mermaid
flowchart LR
  tick["ticker<br/>(source, every 1 s)"] -- "mapping: event → JSON in data,<br/>channel 'ticks'" --> push["http-push-sink<br/>(127.0.0.1:8090)"]
  push -- "SSE: GET /subscribe/ticks" --> you(("curl"))
```

**1. Start the server** with the development config (everything it writes goes under `./.data/`):

```sh
git clone https://github.com/hyarthi/flwrs.git && cd flwrs
cargo dev                       # builds and serves the web UI and API on http://127.0.0.1:8080
```

**2. Package and install two plugins**, in a second terminal (uploads are allowed from loopback in the dev config):

```sh
cargo trellis package plugins/ticker
cargo trellis package plugins/http_push_sink
for p in target/plugins/ticker-*.zip target/plugins/http-push-sink-*.zip; do
  curl -F file=@$p http://127.0.0.1:8080/api/plugins
done
```

**3. Build the scene.** In the web UI (<http://127.0.0.1:8080/>, *Scenes* → *New scene*): drag a *Ticker* and an *HTTP push sink* from the palette, set the push sink's *Listen on* to `127.0.0.1:8090` (the server itself uses 8080), connect the ticker to it, and in the edge's mapping set `channel` to the value `ticks` and `data` from the whole event (`.`) encoded as JSON. Submit the draft and switch the scene on. Or do the same in one request:

```sh
SID=$(curl -s -H 'content-type: application/json' -d '{"name":"hello ticks"}' \
  http://127.0.0.1:8080/api/scenes | sed 's/.*"id":"\([^"]*\)".*/\1/')
curl -s -H 'content-type: application/json' http://127.0.0.1:8080/api/scenes/by-id/$SID/graph/batch -d '{"ops": [
  {"op": "create_node", "key": "tick", "name": "tick", "plugin_id": "ticker", "config": {"launch_args": {"interval": "1s"}}},
  {"op": "create_node", "key": "push", "name": "push", "plugin_id": "http-push-sink",
   "config": {"launch_args": {"listen": "127.0.0.1:8090", "ack_mode": "buffered"}}},
  {"op": "create_edge", "source_node_id": "$tick", "target_node_id": "$push", "mapping": {"mode": "replace", "rules": [
    {"target": "channel", "value": "ticks"},
    {"target": "data", "source": ".", "encode": "json"},
    {"target": "content_type", "value": "application/json"}]}}]}'
curl -s -X POST http://127.0.0.1:8080/api/scenes/by-id/$SID/enable
```

**4. Watch the events:**

```sh
curl -N http://127.0.0.1:8090/subscribe/ticks
# id: mwv7wz3k-6
# data: {"emit_time":"2026-11-24T21:39:58.099669Z","label":"","missed":0,"seq":6,"tick_time":"2026-11-24T21:39:58.096812Z"}
```

The scene's page in the web UI shows the flow live, and its *Stats* tab the counters. Stop the server with Ctrl+C; `chmod -R u+w .data && rm -rf .data` starts over.

## Demos

[**flwrs-demos**](https://github.com/hyarthi/flwrs-demos) holds self-contained demos: each one's installer checks out flwrs, builds the server and the plugins it needs, downloads its models and sets up its scene, and a runner starts it. The first is **cv-dog**: a cartoon dog on a web page that obeys hand gestures and poses seen by a webcam (the vision source with MediaPipe hands and a pose model, a Lua rule, and the HTTP push sink to the page).

## Benchmarks

[`bench/`](bench) is flwrs' benchmark suite, run by trellis (`cargo trellis-release suite run --target <machine>`). It has 42 scenarios: the hub on its own, the queues, and each plugin in a simple, medium and large set-up. The load is generated and timed on a second machine, so the target runs only the server and its plugins. Every event goes out from the load machine through a source, the hub and a sink, and comes back to it, so latency is end to end on one clock, network included. Scenarios have versions, so runs on other machines compare like for like.

**Raspberry Pi 3 Model B+** (4 × Cortex-A53 at 1.4 GHz, 1 GB, Debian 13, SD card), wired to the load machine, flwrs `c67f4f1`. The figures are from the run with the CPU governor set to `performance`:

| What | Events/s at most | Latency p50 / p99 |
|---|---:|---|
| The hub alone: WebSocket source → sink, 100 B (`hub.s`) | 1,837 | 1.7 / 7.4 ms at 1,000/s; 1.9 / 2.5 ms at 100/s |
| 4 scenes, 20 plugin processes, 4 KB fan-out (`hub.l`) | 585 | 3.3 / 4.3 ms at 100/s |
| Sinks: MQTT, WebSocket push, HTTP push (SSE), 100 B | 3,195 / 3,282 / 3,251 | 1.8 / 4.9 ms at 1,000/s (MQTT) |
| WebSocket sink, 1 KB, 16 at once (`ws_sink.m`) | 3,977 | 1.9 / 5.3 ms at 1,000/s |
| HTTP sink, 1 KB, 64 requests at once (`http_sink.m`) | 2,170 | 2.4 / 3.1 ms at 100/s |
| Sources: WebSocket, MQTT, HTTP (1 connection), 100 B | 1,815 / 1,739 / 532 | 1.9–2.3 / 2.6–3.2 ms at 100/s |
| Lua script transform, state committed per event (`script_transform.s`) | 410 | 4.0 / 198 ms at 100/s |
| Durable queue (`queue.s`) | 531 | 20 / 76 ms at 100/s |
| Vision: pose model on a looped clip (`cv_source.s`) | 2.8 frames/s | all 4 cores busy |

- **Footprint:** idle, the server takes 33–37 MB of memory and each plugin process 4–18 MB (`hub.l`'s 20 processes take 102 MB together), at about 0% CPU. The server binary (edge build) is 40 MB, and the server answers within 0.5 s of starting. No events were lost below saturation.
- **Storage:** the script transform's and the durable queue's p99 latencies come from SQLite's fsync on the SD card, the cost of exactly-once state and durability there.
- **Temperature:** sustained full-load phases reached 70–74 °C and set the Pi's soft temperature-limit flag, but the clock stayed at 1.4 GHz throughout.
- **CPU governor:** an earlier run with the default `ondemand` governor reached the same throughput (within a few percent, run to run). Pinning `performance` lowered p99 latency at 100 events/s by about 10–20%. Results record the governor, so compare runs with the same one.

Runs (each with per-scenario JSON, `summary.csv` and a Markdown report):

- [pi3, governor `performance`](bench/results/pi3/20261205-112828-c67f4f1/report.md)
- [pi3, governor `ondemand`](bench/results/pi3/20261204-192842-c67f4f1/report.md)

[bench/README.md](bench/README.md) has how to run it, the phases, the scenario format and what results hold.

## Concepts

- **Plugins** are standalone executables, **written in any language**. The server launches each one as a child process, and it connects back over TCP, usually on loopback, but plugins can also run on other machines. They exchange length-prefixed protobuf messages. That way flwrs can support a varied ecosystem of plugins: anything that speaks the [plugin protocol](#plugin-protocol) works, whether it's Rust, Python, Go, C++ or something else. There are three types:
  - **Source:** emits events, such as a trigger or an input.
  - **Transform:** receives events and emits changed events.
  - **Sink:** consumes events, such as sending an HTTP request.
  The plugins that come with flwrs are listed in [docs/plugins.md](docs/plugins.md).
- Each plugin declares a **schema** for the payloads it accepts and/or produces: typed fields such as string, number, bool, datetime, bytes, array, map and object.
- **Scenes** are stored workflow definitions: graphs of plugin instances (nodes) and the handovers between them (edges), built in the web UI's editor or through the REST API.

## Repository layout

| Folder | Crate | Purpose |
|---|---|---|
| `core/` | `flwrs-core` | Shared library: config, logging, SQLite + migrations, HTTP server, service registry. |
| `app/` | `flwrs-app` | The flwrs server, and its web UI (`app/web/`: Svelte + Vite, built and embedded by the server's build). |
| `plugin/` | `flwrs-plugin` | Plugin protocol definition (`schema/*.proto`) and the reference Rust SDK: wire framing, `Source`/`Transform`/`Sink` traits and runners. |
| `types/` | `flwrs-types` | Types shared by the server and plugins: the typed value tree, dot paths and the Lua sandbox (unpublished). |
| `plugins/` | — | Base plugin library (listed in [docs/plugins.md](docs/plugins.md)), and `kit` (code they share: the HTTP server core, the push sinks' broadcast core, the serial plugins' core, schedules, file locations). Plugins in other languages can live here too. |
| `e2e/` | `flwrs-e2e` | End-to-end tests: the real server and plugin packages built from the workspace, installed and wired through the REST API, with real clients (HTTP → MQTT → SSE). |
| `examples/plugins/` | — | Minimal, unsupported demo plugins (HTTP sinks in Python, Go, TypeScript and Java). |
| `trellis/` | `flwrs-trellis` | Developer toolkit for plugins (any language): `package`, `audit` (protocol conformance), `test`, `bench`, and `suite` (the benchmark suite). `cargo trellis <command>` in this repo (`cargo trellis-release …`: an optimised build). |
| `bench/` | — | The benchmark suite's scenarios, machines and results ([below](#benchmarks)). |
| `docs/` | — | Specifications for plugin authors: the [plugin protocol](docs/protocol.md) and the [plugin specification](docs/plugin-spec.md) (packages, manifests, launching); the server's [configuration reference](docs/configuration.md) and [sample configs](docs/config-examples/); scenes kept as data in a repository: [managed scenes](docs/managed-scenes.md). |
| `release/` | — | Release builds: every flavour and platform, the container images. |
| `deploy/` | — | Deployment examples: [Kubernetes](deploy/kubernetes/) (a three-instance cluster) and [systemd](deploy/systemd/). |
| `ideas/` | — | Design notes for possible future work. |

See [AGENTS.md](AGENTS.md) for a file-by-file map.

## Building

Requirements: Rust 1.94+ (edition 2024), and a C compiler for the target (for the bundled SQLite, TLS and Lua sources). `protoc` is bundled through a build dependency, so you don't need to install it. The server's web UI (the `web-ui` feature, in `full` and `edge`) also needs **Node.js 20.19+ and npm** at build time: the build runs `npm ci` (when `app/web/node_modules` is missing or older than the lockfile) and `npm run build`, and embeds the result (set `FLWRS_NPM` to use another npm). Barebones builds (`--no-default-features`) don't need Node.

The repo is a Cargo workspace. Run commands from the root:

```sh
cargo build --workspace            # everything
cargo build -p flwrs-app           # server only
cargo build -p flwrs-http-sink     # HTTP sink plugin only
cargo nextest run --workspace      # all tests, in parallel (cargo-nextest; settings in .config/nextest.toml)
cargo test --workspace             # all tests without nextest (one test binary after another)
```

Binaries end up in `target/debug/` (or `target/release/`). The tests run fastest with [cargo-nextest](https://nexte.st) (`cargo install cargo-nextest --locked`): each test is its own process, and all test binaries run at once.

**Build flavours** of the server, as cargo features: `full` (the default: everything; for now the same as `cluster`), `cluster` (for data centres: `single` + cluster mode, see [Clusters](docs/cluster.md)), `single` (one server, no cluster mode: `edge` + Swagger UI and the Postgres and MySQL stores), `edge` (for mid-range edge devices: `mapping-lua` for Lua edge mappings, `mapping-template` for template rules, `mapping-formats` for YAML, MessagePack, CSV and XML in mappings, `otel` for OpenTelemetry export, `telemetry-file` for telemetry files, `remote` for remote plugins with tokens, `remote_id`, the TLS listener and client certificates, and `web-ui` for the web UI; no Swagger UI), and barebones, `--no-default-features` (low-end devices: none of them, a server that only runs local plugins), e.g. `cargo build -p flwrs-app --no-default-features --features edge`. Features can be added one by one too (`--no-default-features --features telemetry-file`). A server built without a feature can still import scenes that use it (Lua mappings, templates, remote nodes), but lists them as problems and won't run them.

### Building for a deployment

A release build of the server, and a package of each plugin to install into it:

```sh
cargo build --release -p flwrs-app                    # full flavour → target/release/flwrs-app (web UI embedded)
cargo trellis package plugins/http_sink --out dist/   # release build of a plugin → dist/http-sink-0.1.0-<platform>.zip
```

`--target <triple>` cross-builds either (e.g. `aarch64-unknown-linux-gnu` for a Raspberry Pi), and `--flavor edge` packages a plugin's edge flavour where it has one. Then put the server binary next to a `config.toml` (below) and start it; install the packages from the web UI's Plugins page (with `[plugins] allow_upload = true`) or with `curl` (*Plugin packages*, below).

**Release builds** for every supported system (Linux glibc and musl, Windows, macOS; x86_64 and arm64) come from `release/release.sh`, in containers: the server alone (in the `edge`, `single` and `cluster` flavours), the plugins alone, or both (packages put in the folder `[plugins] install_dir` names are installed at start-up), and the CV source in its own flavours, with a `SHA256SUMS`. Container images of the server (amd64 and arm64) are on Docker Hub: [`hyarthi/flwrs`](release/image/README.md); a [Helm chart](deploy/helm/flwrs/README.md), and Kubernetes and systemd examples, are in [`deploy/`](deploy/). Other systems build from source: the BSDs, and illumos on a best-effort basis (it should work, but isn't tested or guaranteed). See [`release/README.md`](release/README.md), also for verifying a download. Hardware: [`docs/system-requirements.md`](docs/system-requirements.md) (from the Raspberry Pi 3 B+ benchmarks; a Pi Zero 2 W or Pi 3 class board runs the server, the vision source needs at least a Pi 3 B+).

## Running the server

The server reads one TOML file, `config.toml` in the working directory (pass another path with `--config`). Every section is optional: without one the server listens on port 80, logs to the console at INFO, keeps its data in SQLite files in the working directory, and lets only this machine use the API and the web UI.

- **[Configuration reference](docs/configuration.md):** every section and key, with its default and what it does.
- **[Sample configs](docs/configuration.md#sample-files)** ([`docs/config-examples/`](docs/config-examples/)): a minimal one, a server behind a reverse proxy, an edge device, Postgres and MySQL stores, remote plugins over TLS, telemetry, an instance of a cluster.

A small config to start from:

```toml
[http]
port = 8080

[http.auth]
secret_key_file = "/etc/flwrs/secret-key"   # at least 16 bytes: openssl rand -hex 32

[hub]
port = 7400            # a fixed port for plugins (0 = a free one, fine for local plugins)

[plugins]
allow_upload = true    # install plugins from the web UI (uploads are code this server runs)
```

```sh
cargo run -p flwrs-app -- --config config.toml
```

**For development**, use the checked-in `config.dev.toml` from the repo root:

```sh
cargo dev   # = cargo run --bin flwrs-app --target-dir target/dev -- --config config.dev.toml; serves on 127.0.0.1:8080
```

`cargo dev` builds into its own folder, `target/dev`: a plain build of the server enables other dependency features than `cargo test --workspace`, so sharing `target/debug` they'd rebuild a good part of the workspace after each other. It keeps everything the server writes at run time (database, installed plugins, node folders, uploaded files, spool files, telemetry files) under `./.data/`, which is gitignored, so runtime data never mixes with the source tree. To start over, stop the server and run `chmod -R u+w .data && rm -rf .data` (node folders' `config/` are read-only, so a plain `rm -rf` stops there).

- Web UI: `http://localhost:8080/` (builds with the `web-ui` feature): it opens on the overview; the scene editor has a help dialog (the ⓘ under the zoom buttons, or `?`)
- REST API: `http://localhost:8080/api/scenes`
- Swagger UI: `http://localhost:8080/swagger-ui` (opt-in: `config.dev.toml` sets `[http] swagger_ui = true`); the OpenAPI document: `http://localhost:8080/api-docs/openapi.json`

### Access to the API and the web UI

The management API and the web UI are behind `[http.auth]`:

- **With a secret key** (`secret_key`, `secret_key_file` or the `FLWRS_SECRET_KEY` environment variable; checked at start, at least 16 bytes): the web UI asks for it once and keeps a session cookie (`flwrs_session`: HttpOnly, `SameSite=Strict`, `session_ttl` long). The cookie holds signed and encrypted claims, never the key, and the server keeps no sessions, so changing the key logs everyone out. Scripts send the key on each request instead: `Authorization: Bearer <key>`. `POST /api/auth/login` (`{"key": "…"}`), `POST /api/auth/logout`, `GET /api/auth/session` (who's calling), `GET /api/auth/providers`. Failed logins are limited per client address (429). The key travels with every login or bearer request, so put TLS in front of the server (a reverse proxy) when it's reached over a network.
- **Without a key:** only loopback clients get in, and only when they name the server by a loopback address (`localhost`, `127.0.0.1`, `[::1]`), so a web page can't reach it through DNS rebinding. Note that behind a reverse proxy on the same machine every client looks like loopback: set a key there.
- Browsers' state-changing requests from another origin are refused (`Origin` must be the server itself or in `allowed_origins`), unless they carry the key as a bearer token.
- Unknown `/api/…` paths are JSON 404s (after auth). The OpenAPI document and Swagger UI are public, but their calls need auth too.

## Plugin protocol

The protocol is the contract between the server and a plugin, so plugins can be written in any language. **The specification is [`docs/protocol.md`](docs/protocol.md)**; the messages are in [`plugin/schema/`](plugin/schema). The Rust SDK in `plugin/` is one implementation of it. In short:

- The server starts a local plugin with `--id <instance id> --host <hub host> --port <hub port> --log-level <level>` (plus the node's launch arguments) and a per-launch token in `FLWRS_TOKEN`. A remote plugin is started by an operator, and authenticates with the node's pre-shared token or a client certificate. Every plugin opens one TCP connection to the hub, or a TLS connection to its TLS listener. Until its handshake is done, a connection counts against `[hub] max_pending_connections` (256) and `max_pending_per_ip` (8; loopback isn't counted); over either, the hub closes new connections at once, so a flood of connections that never authenticate can't use up the server's file descriptors or memory. A flood from many addresses still needs a firewall or proxy in front of the hub.
- Every message is a frame: `u32 LE length | u8 framing version (2) | u32 LE header length | FrameHeader | body`. The protobuf `FrameHeader` names the body's message (`MsgCode`), and carries the routing metadata of data events, so the hub forwards bodies without decoding them.
- The first frame is the plugin's `Initialize` (instance id, token, type, version, payload schemas, protocol versions, capabilities). The hub answers `InitializeResponse` or, to reject it, `Shutdown`. Then data events flow, `PING` is answered with `PONG`, and `Shutdown` is answered with `Exit`. A plugin that loses its connection reconnects with backoff (at most 30 s).
- Optional capabilities: **`ACKS`** (acknowledgements and redelivery: at-least-once delivery), **`CREDITS`** (credit-based flow control for what a plugin produces) and **`LIVE_FEED`** (named channels, such as stats or a preview image, that the web UI shows while someone watches a node; the hub tells the plugin which are watched, so an unwatched channel costs nothing). A plugin without them still works, with TCP backpressure and at-most-once delivery on its hops.

**Check a plugin** in any language with trellis, which runs it against a fake hub ([trellis/README.md](trellis/README.md)):

```sh
cargo trellis audit path/to/package.zip      # protocol conformance (--list shows the cases)
cargo trellis test path/to/plugin-folder     # behaviour tests (*.test.toml), or a smoke test
cargo trellis bench path/to/plugin-folder    # throughput, latency, CPU and memory
```

## Scenes

A **scene** is a workflow: a directed graph whose **nodes** are plugin instances and whose **edges** are data handovers between them. Cycles are allowed. New scenes are **disabled** (dormant); enabling one hands it to the director, which launches its plugins and routes events between them. Changes to an enabled scene apply while it runs: only nodes whose plugin or config changed restart, added nodes start, removed nodes stop, and edges, mappings and the hop limit change without restarting anything. A changed remote node's plugin isn't sent `Shutdown`; the hub drops its connection and it reconnects to the updated node. Enabled scenes start again when the server starts.

| Request | Purpose |
|---|---|
| `GET/POST /api/scenes`, `GET/PUT/DELETE /api/scenes/by-id/{id}` | List, create, get, update (`name`, `max_hops`, `defaults`, `groups`), delete scenes (deleting removes nodes, edges and queued events). |
| `POST /api/scenes/by-id/{id}/enable`, `…/disable` | Run or stop the workflow. Enabling requires every node's plugin to be installed, and a clean pre-flight (below). |
| `POST /api/scenes/by-id/{id}/preflight`, `…/nodes/by-id/{node_id}/preflight` | Run the nodes' **pre-flight checks** without starting anything (`?draft=true` for the draft): plugins with a configurator can check this machine (files, devices, models) before a node starts. Per node: checked or skipped, `problems` (each `retryable` or not) and `warnings`. |
| `GET/POST /api/scenes/by-id/{id}/nodes`, `GET/PUT/DELETE …/nodes/by-id/{node_id}` | Manage nodes. A node runs a registered plugin; its `type` is the plugin's type. |
| `GET/POST /api/scenes/by-id/{id}/edges`, `GET/PUT/DELETE …/edges/by-id/{edge_id}` | Manage edges. A SINK can't send and a SOURCE can't receive; at most one edge per direction between two nodes. |
| `GET /api/scenes/by-id/{id}/export`, `POST /api/scenes/import` | Move a scene to another server as a `.flwr` file or a `.far` archive with its nodes' files (see below). |
| `PUT/GET/DELETE …/nodes/by-id/{node_id}/uploads/{name}`, `GET …/uploads`, `GET …/uploads/{name}/content` | Files uploaded to a node, for settings that name one (a model, a certificate, a spec). Raw body, up to `[scenes] max_upload_bytes`. A running node restarts with the new file; a file a setting names can't be deleted, and one a secret setting names can't be downloaded. |
| `DELETE …/nodes/by-id/{node_id}/workdir` | Empty a node's folder (the plugin's state and caches), while the scene is disabled. |
| `GET /api/scenes/by-id/{id}/check` | Whether the scene can run here: `launchable`, `problems` (block enabling), `warnings`; and by node id, the core count each local node effectively gets (`threads`) and the devices it claims (`devices`). |
| `GET /api/scenes/by-id/{id}/status` | What the scene is doing right now (see *Status*, below). |
| `GET /api/scenes/stream` | The scenes list, live (Server-Sent Events; the web UI's list): `scenes` (every scene with its node and edge counts and its check, sent first and after each change to scenes or plugins), `status` (each running scene's state and event counters, every `[scenes] stream_interval_ms`, 1 s by default). |
| `…/scenes/by-id/{id}/draft…` | The scene's **draft**: edit the graph apart from the live one, then submit it at once (see *Drafts*, below). |
| `POST /api/scenes/by-id/{id}/graph/batch` | Several changes to the live graph in one step, all or nothing (see *Drafts*, below). |
| `GET /api/scenes/by-id/{id}/stream`, `…/nodes/by-id/{node_id}/logs/stream`, `PATCH …/layout`, `POST …/mapping/test` | What the web UI's scene view uses: the scene, its draft, its check and its status, live (Server-Sent Events); a node's recent logs, live; node and edge positions on the canvas (layout only, never a change to the scene); an edge mapping tried on a sample event. |
| `GET …/nodes/by-id/{node_id}/live`, `…/live/{channel}/stream` | A running node's **live channels** (plugins with `LIVE_FEED`): the list, and one channel as a stream, JSON as Server-Sent Events, images as `multipart/x-mixed-replace` for an `<img>`. Watching a channel is what makes the plugin produce it. Kept in memory only. |
| `POST …/nodes/by-id/{node_id}/configure`, `…/describe` | Run a node's configurator again on its saved settings; ask it about uploaded files without storing anything (what an editor prefills for a picked file). |
| `DELETE /api/scenes/by-id/{id}/spool`, `…/nodes/by-id/{node_id}/spool` | Start the queues of the scene's nodes over, or one node's: the lever for corrupted, overflowing or lagging spool files. Every queued event goes, including those handed to a plugin and not acknowledged yet (they aren't delivered again), and spool files are deleted (running queues start fresh ones). For a disabled scene, that's what its durable queues kept. Also brings back a durable queue whose file couldn't be opened. Returns `purged_events`. |
| `GET /api/tunnels` | **Scene tunnels**: every broadcast id with its tunnel sink and sources, and their scenes (see below). |

Invalid requests return **422** with every problem listed in `details`.

Every scene has a **`revision`**: it counts committed changes to its live graph (settings, nodes, edges, uploads).

### Tunnels between scenes

Two node types are built into the server (listed with the plugins, under *Flow*): a **tunnel sink** publishes the events it receives under a **broadcast id**, and every **tunnel source** with that id, in any scene (its own included), emits them through its own edges. So one scene's events can feed others without a network hop in between.

- A broadcast id has **one sink** on the server: saving a second is refused (an import that brings one is a `check` problem). Sources may be many.
- The sink declares the events' **payload schema**; its sources carry a copy the server keeps up to date (a change to the sink's schema reloads the running scenes with its sources).
- The sink's **transport**: `push` (the default) or `log`. With push, a source receives events **while its scene runs**, into its own queue (memory, spill or durable, as configured), which never holds the sink back: when it's full, events are dropped by its `when_full` policy (`drop_newest` by default; `block` isn't used). A sink with no running source drops its events (counted as `unsubscribed`). With a log, the sink appends its events to a log in a store (kept for `retention`, up to `max_bytes`), and each source reads it from its own place, kept in the store: what came while it was stopped included (`start_from`: `latest` or `earliest`, for its first run).
- In a cluster, a tunnel's ends may run on different instances: see [docs/cluster.md](docs/cluster.md#tunnels-across-instances).
- Events keep their trace across the tunnel, and the hop count goes on (the receiving scene's hop limit applies).

### Catching errors

The **error catch** (built in, under *Flow*) turns failures in its scene into events, to route like any others: to a debug sink, an alert, a retry branch.

- **Kinds** (`kinds`): `dead_letter` (an event given up on), `mapping_error` (an edge's mapping failed), `plugin_error` (a plugin reported an error) by default; `dropped` (a full queue, the hop limit) `duplicate` (not queued: its key was seen, `runtime.dedup`) and `node_failed` (a node failed or restarted) when asked for.
- **Whose** (`nodes`, `groups`): every node of the scene by default, or the named nodes and the members of the named groups. Several catch nodes per scene are fine; failures at catch nodes themselves aren't caught.
- **The event**: what happened, where (node, plugin, edge, target) and when, the failed event's ids, hop count and attempts, and its payload as JSON text (`include_payload`, cut at `max_payload_bytes`). It continues the failed event's trace.
- It never slows the failing nodes down: its queue drops when full (`drop_newest` by default), and it catches only while its scene runs.

### Drafts and batches

Each change through the endpoints above is committed (and a running scene reloaded) at once. To restructure a scene without its intermediate states running, edit a **draft** and submit it, or send a **batch**.

**Drafts** (`/api/scenes/by-id/{id}/draft…`; one per scene, shared by every client):

- `POST …/draft` starts one from the live graph (any draft edit does too); `GET` shows it, `DELETE` discards it. Every node and edge in it carries its state against live: `unchanged`, `added`, `changed` (with the `parts` that differ: `name`, `plugin`, `config.<key>`, `uploads`), or `removed` (kept as a shadow, until `…/restore`). Node and edge ids are the live ones.
- Its graph is edited with the same requests as live, under `…/draft`: `PUT …/draft/settings`, `…/draft/nodes…`, `…/draft/edges…`, `…/draft/nodes/by-id/{node_id}/uploads/{name}`. A draft takes an **incomplete node** (one that doesn't validate against its plugin yet; its configurator runs once it does); structural errors (an unknown plugin, an unreadable config, a broken graph rule) are refused as live.
- `GET …/draft/diff` lists what would change; `GET …/draft/check` is the scene check on the draft.
- `POST …/draft/submit` (`{"base_revision": n, "disable": false}`, both optional) commits it in one transaction: one revision, one reload (only changed nodes restart), and the draft goes. An enabled scene takes a draft only without problems, unless `disable` disables it in the same step.
- If live changed since the draft started (direct edits, a batch), submit asks for a **rebase** first: `POST …/draft/rebase` merges per node, edge and the settings what changed on one side only, and marks what both sides changed as a **conflict**; `POST …/draft/resolve` (`{"target": "node", "id": "…", "keep": "draft" | "live"}`) settles each before submitting.

**Batches** (`POST /api/scenes/by-id/{id}/graph/batch`): a list of operations (`op`: `update_scene`, `create_node`, `update_node`, `delete_node`, `create_edge`, `update_edge`, `delete_edge`), each checked as its own endpoint checks it, in order. Created nodes and edges can take a `key`, and later operations name them `"$<key>"`. Everything is then written in one transaction, with one revision and one reload; nothing is written if an operation fails (its index is in the error: `ops[2] (create_edge): …`). `base_revision` makes it refuse (409) if the scene changed meanwhile.

```json
{ "base_revision": 7, "ops": [
  { "op": "create_node", "key": "parse", "plugin_id": "script-transform", "config": { "launch_args": { "script": "return payload" } } },
  { "op": "delete_edge", "id": "01J…" },
  { "op": "create_edge", "source_node_id": "01J…", "target_node_id": "$parse" }
] }
```

**Hop limit:** every handover of an event between nodes counts as a hop, and an event is dropped (and counted) once it exceeds the limit. That stops events from circling forever in a cycle. The limit is `[director] max_hops` (32) unless the scene sets its own `max_hops` (1 to 10 000), for complex scenes with long chains or deliberate loops:

```json
{ "name": "enrichment pipeline", "max_hops": 200, "defaults": { "durable": true } }
```

**Groups** (`groups`) name sets of a scene's nodes with a shared policy. A node lists the ones it's in, in its config (`"groups": ["vision"]`); that alone never restarts it. A scene accepts **`resources`** groups, a shared core budget:

```json
{ "name": "cameras", "groups": [
  { "id": "edge", "family": "resources", "policy": { "limits": { "cpu": 8 } } },
  { "id": "vision", "family": "resources", "policy": { "limits": { "cpu": 4 } } }
] }
```

- Budgets of one scene nest or share no members. Saving a scene's settings without `groups` keeps them.
- A member's own `runtime.threads` counts against every budget it's in (more than a budget holds is a `check` problem). Members without one split what's left of their innermost budget equally, at least 1 each, within the budgets around it; what can't be divided evenly stays unused. A node whose share changes restarts with it.
- A node's core count is its own value, else its group share, else the plugin manifest's default, else `[director] plugin_threads`. `GET …/check` shows the result and its source per node.
- The budget is advisory: it sets how many threads each plugin is told to use, and pins nothing to a CPU. It applies to local nodes whose plugin takes a core count; other members get a warning and don't count.
- **`placement` and `execution` groups are refused** in a scene: one server runs all its nodes, and each node is its own process, so they couldn't be honoured. A `.flwr` file that has them still imports, with a problem that keeps the scene from being enabled.

**Reservations:** a plugin can mark a setting as naming something its node uses exclusively: a device, a file or folder, or a remote location such as a bucket prefix (`x-flwrs-resource`, see `docs/plugin-spec.md`; the vision source's camera and the serial ports do). The server keeps a reservation per node: overlapping ones (the same device, a folder and a file in it, a bucket and a prefix of it), in a scene or across enabled scenes, are a `check` problem, and the server takes a scene's reservations before starting its nodes, so a clashing scene doesn't start and a clashing update doesn't apply. Plugins can also reserve while they run (the `RESERVATIONS` capability, `docs/protocol.md`). Devices are compared by the string each node names, so two names for one camera aren't recognised as the same; remote nodes reserve only remote locations.

**Scene defaults** (`defaults`, all optional) apply to every node that doesn't set its own: `durable` (durable queues, below), `queue_store`, `remote_auth` (`token` or `mtls`) and `require_tls` (remote nodes, below), `preflight_retry`, `blob_fallback` (events too large for a node's queue travel as blobs; default `[blobs] fallback`; [docs/configuration.md](docs/configuration.md#blobs)), and in cluster mode `allow_lossy_moves`, `drain_timeout` (how long a drain-move waits for the scene's queues to empty) `tags` (names other scenes' placement rules refer to; [docs/cluster.md](docs/cluster.md#placement-rules)), `mode` (`hot` or `cool`), `partitioning` (`slots`, `hosts`: [docs/cluster.md](docs/cluster.md#where-scenes-run)) and a cool scene's `replicas` ([docs/cluster.md](docs/cluster.md#cool-scenes)).

**Node config** (all optional):

```json
{
  "launch": "local",
  "launch_args": { "http_timeout_seconds": 10 },
  "runtime": { "init_timeout_ms": 10000, "restart_delay_ms": 5000, "queue": { "when_full": "drop_oldest" } }
}
```

- **`launch`:** `local` (the hub starts the plugin) or `remote` (the plugin runs elsewhere and connects to the hub).
- **`remote_id`** (remote nodes): the id the remote plugin is started with (`--id`). Defaults to the node id, but unlike the node id it stays the same when the scene is exported and imported elsewhere. Several nodes may share one; their credentials tell them apart.
- **`auth`** (remote nodes): `token` (a pre-shared secret of at least 16 characters, in `token`) or `mtls` (a client certificate on the TLS listener: one that chains to `[hub.tls] client_ca` and names the `remote_id` in its SAN or CN, or the one pinned in `tls.client_cert_sha256`). Default: the scene's `remote_auth`, else `token`. **`require_tls`** (token nodes): only accept the plugin over the TLS listener; default: the scene's, else true when the hub has a TLS listener. A remote plugin built on the Rust SDK takes its TLS settings from `FLWRS_TLS_CA`, `FLWRS_TLS_SERVER_NAME`, `FLWRS_TLS_CERT` and `FLWRS_TLS_KEY`.
- **`token`:** never returned by the API (`has_token` instead). Omitting it on update keeps the stored one.
- **`launch_args`:** the node's settings, checked against the plugin's launch-args schema and delivery rules ([plugin spec](docs/plugin-spec.md#3-node-settings-the-launch-args-schema)); for code settings, the code's syntax too. **Secrets** (the schema's `writeOnly` properties) are never returned: responses list them in `launch_args_secrets` (`{"/api_key": true}`: set or not), an update that leaves one out keeps it, and `null` clears it. Settings that name an uploaded file need it uploaded (`…/uploads/{name}`) before the scene can be enabled. Local nodes; a remote node only carries them for its payload schemas, when its plugin takes those from its settings.
- **`partition`** (partitioned scenes, cluster mode): `key` (dot paths into the node's output: the slot its new traces go to) and `run` (`every_host`, the default, or `one_host`: only on the host of slot 0); [docs/cluster.md](docs/cluster.md#where-scenes-run).
- **`replicas`, `delivery`** (cool scenes, cluster mode): how many replicas of the node run (`{"min": 3}`; with a `max` above it, scaled by the backlog in its queue against `target_backlog` per replica: [autoscaling](docs/cluster.md#autoscaling); default: the scene's `defaults.replicas`, else one) and how they share its queue: `{"type": "shared"}` (the default: each takes the next event), `{"type": "keyed", "partitions": 64, "key": ["device"]}` (a key's events to one replica, in order) or `{"type": "broadcast"}` (every replica gets every event); [docs/cluster.md](docs/cluster.md#cool-scenes).
- **`runtime`:** `is_critical_path` (a critical node that fails stops the scene; any other goes offline while the scene runs on; default: the plugin's `runtime_defaults`, else off), `allow_lossy_moves` (cluster mode: automatic rebalancing may move the scene though a move loses what this node keeps in its folder; default: the scene's `defaults.allow_lossy_moves`, else off; [docs/cluster.md](docs/cluster.md)), timeouts, restarts (`max_restarts`: failed launches to retry before the node fails, 0 = fail on the first, -1 = try forever; unset = 5 until a critical or just-updated node first runs, otherwise no limit), the event queue, redelivery (`delivery`: `max_attempts`, 5, and `retry_delay_ms`, 1 000), and `threads`: the cores a local plugin may use (1 = single-threaded; 0 = the plugin decides; default: the plugin's `runtime_defaults.threads`, else `[director] plugin_threads`), passed as its manifest's `threads` says ([plugin spec](docs/plugin-spec.md#55-the-thread-count)), and `requests` (cluster mode: `cpu` cores and `memory_bytes` set aside for it on an instance; default: the plugin's `runtime_defaults`; [placement rules](docs/cluster.md#placement-rules)). Flow limits: `credit_window` and `credit_bytes` (a producer's credit, in events and, for plugins counting bytes, in event bytes; default: the plugin's `runtime_defaults`, else `[hub] credit_window` / `credit_bytes`) and `max_unacked_bytes` (event bytes a consumer may have unacknowledged; lowers what the plugin asks for); changing them reconnects the plugin, without a restart ([protocol, section 8](docs/protocol.md#8-flow-control)). Unknown keys are rejected. A node on a cycle can't use `"when_full": "block"`, because blocking can deadlock there.

**Duplicates** (`runtime.dedup`, off by default): a node can drop events whose **idempotency key** it was given before. The key is read from the event as the node receives it (after the edge's mapping): `key` (dot paths, e.g. `["order.id"]`), a `template` or a `lua` script. `window` (`1h`; 1 s to 30 days) says how long a key is remembered from when it was first seen, `max_keys` (100 000) how many. A repeat isn't queued: its producer is answered as if it was, the node counts it as `deduplicated`, and an error catch can turn it into an event (kind `duplicate`). Changing the setting doesn't restart the node; purging the node's queue forgets its keys.

- **What it catches:** a client sending a request again after a lost answer, a source reading a record twice, an upstream node that ran again and sent the same content.
- **What it doesn't:** repeats after the window, or once more than `max_keys` newer keys came; events without the key (every field missing or null, an empty text, `nil`), which always go through. **Two different events with the same key count as one: the second is lost**, so pick a key that names the event, not the thing it's about.
- **A key counts once its event is queued** (for a durable queue: stored), so a push that failed doesn't swallow the retry. It says nothing about delivery: an event the plugin gets again because its ack was lost has been queued once.
- **Where keys are kept:** in memory, forgotten when the scene stops, the server restarts or the scene moves. With `store: true` also in the node's queue store (for a memory queue, or one on a message broker, in the store its spill queue would use: a database or file store). Keys are written in batches just after their events, so a crash in between can let a repeat through; so can a store that doesn't answer (logged, and events keep flowing). Where several instances feed the node, see [docs/cluster.md](docs/cluster.md#duplicates-across-instances).

**Event queues.** Every node that receives events has an inbound queue. By default it holds up to 1 024 events or 64 MiB in memory; when it's full, `when_full` decides: `block` (the default: the producer waits, up to `block_timeout_ms`), `drop_newest` (the incoming event is dropped) or `drop_oldest` (as many of the oldest queued events as needed are evicted to fit it). `max_evictions` caps how many one incoming event may evict: if fitting it would take more, nothing is evicted and the incoming event is dropped instead, so one unexpectedly large event can't empty the queue (no limit by default). All queues share a hub-wide budget (`[hub] max_inflight_bytes`, 512 MiB); when it's used up, a `drop_oldest` queue evicts its own oldest events to make room (within `max_evictions`), never another queue's.

With **spill to disk** (`"queue": {"spill": {"enabled": true}}`, or `[director] spill_default = true`), a queue keeps up to `memory_max_events` / `memory_max_bytes` (256 / 8 MiB) in memory, and puts the rest in its queue store (by default a SQLite file per queue under `[director] spool_dir`; see *Stores*), up to `disk_max_events` / `disk_max_bytes` (1 000 000 / 1 GiB). The order is kept exactly. A spilling queue's file is deleted when its node or scene stops. A free-space guard (`spill_min_free_bytes`, 1 GiB) keeps a burst from filling the disk. Of the events on disk, memory holds only an index of the oldest `index_max_events` (65 536, 16 bytes each), topped up from the file as it runs low, so a long backlog doesn't grow the server's memory. Spill is for bursts: on SD cards and cheap flash, a permanently slow consumer wears the storage out.

**Delivery.** For a plugin that offers `ACKS` (the Rust SDK does), the hub keeps every event it delivered until the plugin acks it, at most the plugin's window at a time. It delivers an event again, with the same `event_id` and a higher attempt number, after a disconnect, a crash, or a NACK with retry (after `retry_delay_ms`). After `max_attempts` deliveries it's dead-lettered (dropped, logged and counted). So delivery is at-least-once while the server runs: consumers may see an event twice. A changed node keeps its queue across a reload, unless its queue kind changes (spill or durable switched on or off).

**Durable queues** (`"queue": {"durable": true}`, or the scene's `defaults.durable`): every event is committed to the node's queue store before its producer is told it's taken, and stays there until the consumer acks it, so it survives a server restart or a power loss. Limits are the spill ones (`spill.*`): memory is a cache of the oldest events, and the disk limits make the queue full. When a durable node's scene is disabled, its file stays and is delivered when the scene runs again (or dropped with `DELETE …/spool`). Files of deleted scenes and removed nodes are deleted, also at start-up.

**Stores.** Where the server keeps its data is configured per feature, through named stores. `[stores.<name>]` defines one (its `backend`, and that backend's settings); a store named `sqlite` (files on this machine) always exists, so a config without `[stores]` works as is. The main database names its store in `[db.main] store`, node queues in `[director] queue_store`, overridden per scene (`defaults.queue_store`) and per node (`runtime.queue.store`). There are three backends: `sqlite` (files on this machine), `postgres` (a Postgres server, 12 or newer) and `mysql` (MySQL 8.0+ or MariaDB 10.6+); the last two in `single` builds and up. A SQLite store's `dir` is the base folder of its features' relative file settings (`[db.main] filename`, `[director] spool_dir`), so two SQLite stores can keep queues on different disks. A node moved to another queue store gets a fresh queue: what its durable queue held in the old store is dropped, as when its queue kind changes. A node or scene naming a store the server doesn't have is a problem in the scene's check (it won't start).

A Postgres store keeps each feature's tables in a schema of its own, created if it's missing: the main database in `[db.main] schema` (default `flwrs_main`), node queues in `[director] queue_schema` (default `flwrs_queues`). So one database can serve several features, or several servers (each with its own schemas). Its connection is TLS with the server's certificate and name checked (`tls = "verify_full"`, against `ca` or the public roots; `client_cert` / `client_key` for servers that ask for one), or plain TCP with `tls = "disable"`. Durable queues' events are committed to Postgres before their producer is told they're taken; spill queues' overflow goes to unlogged tables (lost on a database crash, like a spill file on a server restart).

By default each queue gets a table of its own (`[director] queue_tables = "per_queue"`), named `queue_<n>` after its row in the schema's `queues` registry (which says what scene and node it belongs to; so does the table's comment). Postgres keeps a file per table, so a busy queue's churn stays out of the others' way, and a queue's space comes back when it's emptied or dropped. That needs the right to create tables in the schema. For a role without it, `queue_tables = "shared"` keeps every queue's events in two shared tables, which an administrator can create beforehand:

```sql
CREATE SCHEMA flwrs_queues;  -- [director] queue_schema
SET search_path = flwrs_queues;
CREATE SEQUENCE queue_seq;
CREATE TABLE queues (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, store TEXT NOT NULL,
    scene_id TEXT NOT NULL, node_id TEXT NOT NULL, durable BOOLEAN NOT NULL,
    layout TEXT NOT NULL DEFAULT 'shared' CHECK (layout IN ('shared', 'per_queue')),
    owner TEXT);
CREATE INDEX queues__node_idx ON queues (store, scene_id, node_id);
CREATE TABLE slot_fences (
    store TEXT NOT NULL, scene_id TEXT NOT NULL, slot INTEGER NOT NULL, epoch BIGINT NOT NULL,
    PRIMARY KEY (store, scene_id, slot));
CREATE TABLE durable_events (
    queue_id BIGINT NOT NULL REFERENCES queues (id) ON DELETE CASCADE,
    seq BIGINT NOT NULL DEFAULT nextval('queue_seq'), enqueue_time BIGINT NOT NULL,
    size BIGINT NOT NULL, header BYTEA NOT NULL, event BYTEA NOT NULL,
    slot INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (queue_id, seq));
CREATE UNLOGGED TABLE spill_events (
    queue_id BIGINT NOT NULL,
    seq BIGINT NOT NULL DEFAULT nextval('queue_seq'), enqueue_time BIGINT NOT NULL,
    size BIGINT NOT NULL, header BYTEA NOT NULL, event BYTEA NOT NULL,
    slot INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (queue_id, seq));
-- Cool scenes' shared queues (cluster mode).
CREATE TABLE pull_queues (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, store TEXT NOT NULL,
    scene_id TEXT NOT NULL, node_id TEXT NOT NULL,
    layout TEXT NOT NULL CHECK (layout IN ('shared', 'per_queue')),
    UNIQUE (store, scene_id, node_id));
CREATE TABLE pull_events (
    queue_id BIGINT NOT NULL REFERENCES pull_queues (id) ON DELETE CASCADE,
    seq BIGINT NOT NULL DEFAULT nextval('queue_seq'), enqueue_time BIGINT NOT NULL,
    size BIGINT NOT NULL, header BYTEA NOT NULL, event BYTEA NOT NULL,
    attempt INTEGER NOT NULL, visible_time TIMESTAMPTZ NOT NULL DEFAULT now(),
    lease_token TEXT, part INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (queue_id, seq));
CREATE TABLE pull_fences (
    queue_id BIGINT NOT NULL REFERENCES pull_queues (id) ON DELETE CASCADE,
    part INTEGER NOT NULL, epoch BIGINT NOT NULL, PRIMARY KEY (queue_id, part));
CREATE TABLE pull_readers (
    queue_id BIGINT NOT NULL REFERENCES pull_queues (id) ON DELETE CASCADE,
    reader TEXT NOT NULL, seq BIGINT NOT NULL,
    update_time TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (queue_id, reader));
CREATE TABLE pull_depths (
    queue_id BIGINT NOT NULL PRIMARY KEY REFERENCES pull_queues (id) ON DELETE CASCADE,
    events BIGINT NOT NULL DEFAULT 0, bytes BIGINT NOT NULL DEFAULT 0,
    count_time TIMESTAMPTZ NOT NULL DEFAULT '1970-01-01T00:00:00Z');
CREATE TABLE dedup_keys (
    store TEXT NOT NULL, scene_id TEXT NOT NULL, node_id TEXT NOT NULL,
    dedup_key BYTEA NOT NULL, seen_time BIGINT NOT NULL,
    PRIMARY KEY (store, scene_id, node_id, dedup_key));
CREATE INDEX dedup_keys__seen_time_idx ON dedup_keys (store, scene_id, node_id, seen_time);
GRANT USAGE ON SCHEMA flwrs_queues TO flwrs;
GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA flwrs_queues TO flwrs;
GRANT USAGE ON SEQUENCE queue_seq TO flwrs;
```

A **MySQL or MariaDB** store (`backend = "mysql"`: MySQL 8.0+, MariaDB 10.6+; in `single` builds and up) works the same way, with a database in place of each schema (`[db.main] schema`, `[director] queue_schema`; created if missing, `utf8mb4` with binary collation). Its connection is TLS by default as above. MySQL has no unlogged tables, so spill queues are written like durable ones, and its DDL isn't transactional. For a user that may not create tables or databases, `queue_tables = "shared"` with these made beforehand:

```sql
CREATE DATABASE flwrs_queues CHARACTER SET utf8mb4 COLLATE utf8mb4_bin;  -- [director] queue_schema
USE flwrs_queues;
CREATE TABLE flwrs_write_lock (id TINYINT PRIMARY KEY) ENGINE = InnoDB;
INSERT INTO flwrs_write_lock (id) VALUES (1);
CREATE TABLE queues (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY, store VARCHAR(255) NOT NULL,
    scene_id VARCHAR(255) NOT NULL, node_id VARCHAR(255) NOT NULL, durable BOOLEAN NOT NULL,
    layout VARCHAR(16) NOT NULL CHECK (layout IN ('shared', 'per_queue')),
    owner VARCHAR(255) NULL,
    KEY queues__node_idx (store, scene_id, node_id)) ENGINE = InnoDB;
CREATE TABLE queue_seq (id TINYINT NOT NULL PRIMARY KEY, next BIGINT NOT NULL) ENGINE = InnoDB;
INSERT INTO queue_seq (id, next) VALUES (1, 0);
CREATE TABLE slot_fences (
    store VARCHAR(255) NOT NULL, scene_id VARCHAR(255) NOT NULL, slot INT NOT NULL,
    epoch BIGINT NOT NULL, PRIMARY KEY (store, scene_id, slot)) ENGINE = InnoDB;
CREATE TABLE durable_events (
    queue_id BIGINT NOT NULL, seq BIGINT NOT NULL, enqueue_time BIGINT NOT NULL,
    size BIGINT NOT NULL, header LONGBLOB NOT NULL, event LONGBLOB NOT NULL,
    slot INT NOT NULL DEFAULT 0, PRIMARY KEY (queue_id, seq),
    FOREIGN KEY (queue_id) REFERENCES queues (id) ON DELETE CASCADE) ENGINE = InnoDB;
CREATE TABLE spill_events (
    queue_id BIGINT NOT NULL, seq BIGINT NOT NULL, enqueue_time BIGINT NOT NULL,
    size BIGINT NOT NULL, header LONGBLOB NOT NULL, event LONGBLOB NOT NULL,
    slot INT NOT NULL DEFAULT 0, PRIMARY KEY (queue_id, seq)) ENGINE = InnoDB;
-- Cool scenes' shared queues (cluster mode).
CREATE TABLE pull_queues (
    id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY, store VARCHAR(255) NOT NULL,
    scene_id VARCHAR(255) NOT NULL, node_id VARCHAR(255) NOT NULL,
    layout VARCHAR(16) NOT NULL CHECK (layout IN ('shared', 'per_queue')),
    UNIQUE KEY pull_queues__node_idx (store, scene_id, node_id)) ENGINE = InnoDB;
CREATE TABLE pull_events (
    queue_id BIGINT NOT NULL, seq BIGINT NOT NULL, enqueue_time BIGINT NOT NULL,
    size BIGINT NOT NULL, header LONGBLOB NOT NULL, event LONGBLOB NOT NULL,
    attempt INT NOT NULL, visible_time DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    lease_token VARCHAR(64) NULL, part INT NOT NULL DEFAULT 0, PRIMARY KEY (queue_id, seq),
    CONSTRAINT pull_events__queue_fk FOREIGN KEY (queue_id) REFERENCES pull_queues (id)
        ON DELETE CASCADE) ENGINE = InnoDB;
CREATE TABLE pull_fences (
    queue_id BIGINT NOT NULL, part INT NOT NULL, epoch BIGINT NOT NULL,
    PRIMARY KEY (queue_id, part)) ENGINE = InnoDB;
CREATE TABLE pull_readers (
    queue_id BIGINT NOT NULL, reader VARCHAR(255) NOT NULL, seq BIGINT NOT NULL,
    update_time DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    PRIMARY KEY (queue_id, reader)) ENGINE = InnoDB;
CREATE TABLE pull_depths (
    queue_id BIGINT NOT NULL PRIMARY KEY, events BIGINT NOT NULL DEFAULT 0,
    bytes BIGINT NOT NULL DEFAULT 0,
    count_time DATETIME(6) NOT NULL DEFAULT '1970-01-01 00:00:01') ENGINE = InnoDB;
CREATE TABLE dedup_keys (
    store VARCHAR(255) NOT NULL, scene_id VARCHAR(128) NOT NULL,
    node_id VARCHAR(128) NOT NULL, dedup_key VARBINARY(16) NOT NULL,
    seen_time BIGINT NOT NULL,
    PRIMARY KEY (store, scene_id, node_id, dedup_key),
    KEY dedup_keys__seen_time_idx (store, scene_id, node_id, seen_time)) ENGINE = InnoDB;
GRANT SELECT, INSERT, UPDATE, DELETE ON flwrs_queues.* TO 'flwrs'@'%';
```

Switching between the two keeps durable queues' events: each is moved to the new layout when its scene next starts. There's no free-space guard there (`spill_min_free_bytes` is for file stores): the database's disk is its administrator's. Moving an existing server's data from SQLite to Postgres or MySQL isn't supported yet: a new store starts empty (export scenes as `.far` files and import them).

```toml
[stores.fast]
backend = "sqlite"
dir = "/mnt/ssd/flwrs"     # queue files under /mnt/ssd/flwrs/<spool_dir>

[stores.pg]
backend = "postgres"
url = "postgres://flwrs@db.example.com:5432/flwrs"
password_file = "/run/secrets/flwrs-pg"   # or password = "…" (a secret on the server page)
# tls = "verify_full"; ca = "/etc/flwrs/pg-ca.pem"; client_cert = "…"; client_key = "…"
# max_connections = 20; connect_timeout_ms = 10000; direct_url = "…" (the server itself, when url is a pooler's)

[stores.my]
backend = "mysql"          # MySQL 8.0+ or MariaDB 10.6+
url = "mysql://flwrs@db.example.com:3306"
# password_file = "…"; tls = "verify_full"; ca = "…" (as for Postgres)

[db.main]
store = "pg"               # scenes, nodes, drafts, plugins: in schema flwrs_main

[director]
queue_store = "fast"       # spill and durable queues go there unless a node or scene says otherwise
```

**Event size:** an event larger than a node's own limits is still accepted on its own (into an empty queue, or onto an empty disk), since it only uses the shared budget for a while. Only an event larger than the hub-wide limit (`max_inflight_bytes`) is dropped, with a WARN.

**Edge mapping** (optional; `null` passes events through unchanged):

```json
{ "mode": "merge", "rules": [ { "target": "url", "source": "endpoint" }, { "target": "method", "value": "POST" } ] }
```

Rules run in order. Each sets its `target` path from exactly one of:

- `source`: a path in the **input** event (rules never read each other's output). If the input doesn't have it, the rule does nothing;
- `value`: a constant, converted to the target field's type (for a `BYTES` field a string becomes its UTF-8 bytes; for `DATETIME` a string is read as RFC 3339);
- `delete: true`: remove the target;
- `lua`: Lua code that `return`s the value (see *Lua*, below). Returning `nil` removes the target, like `delete`;
- `template`: text from a template into a STRING or BYTES target (see *Templates*, below).

**Conditions** (`when`, optional): only events that meet it go along the edge; the rest are skipped there, like a filter (a switch: give each out-edge its own condition). No Lua needed, so it works on every build.

```json
{ "when": { "all": [
    { "field": "status", "op": "eq", "value": "error" },
    { "any": [ { "field": "temp", "op": "gt", "value": 80 }, { "field": "tags", "op": "contains", "value": "urgent" } ] }
] } }
```

- A condition is `all` (a list), `any` (a list), `not` (one condition), or a comparison: `field` (a path in the input), `op`, and `value` for the operators that take one. Operators: `eq`, `ne`, `gt`, `gte`, `lt`, `lte`, `in` / `not_in` (a list of values), `contains` (a substring, or an array element), `starts_with`, `ends_with`, `matches` (a regular expression), `exists` (set and not null), `missing`.
- Values are converted to the field's type when it's known (a DATETIME compares with an RFC 3339 string); numbers compare by value across types. A field that isn't there fails every comparison but `ne`, `not_in` and `missing`.
- It's checked before the Lua `filter`. In the editor: *Condition*, with groups (*all of*, *any of*, *none of*).

**Templates** (the `mapping-template` feature, in `edge`): a `template` rule renders Jinja text (MiniJinja) into its target:

```json
{ "rules": [ { "target": "body", "template": "Hello {{ name | upper }}: {% if status == 'error' %}failed{% else %}ok{% endif %} ({{ meta.hops }} hops)" } ] }
```

- Variables: the input's fields by name, `payload` (the whole input) and `meta` (`event_id`, `trace_id`, `hops`, `origin_node_id`, `create_time`). Values come as JSON (datetimes as RFC 3339, bytes as base64). A missing variable renders as nothing (`{{ x | default("none") }}` for a fallback).
- `{% if %}`, `{% for %}` (with `loop.index0`, `loop.last`), and filters such as `upper`, `lower`, `trim`, `replace`, `round(1)`, `join(", ")`, `length`, `default`, `tojson`. Nothing is escaped. flwrs adds `hash` (`{{ body | hash }}`: SHA-256 hex; `hash("crc32", encoding="number")`, `encoding="base64"`), `b64encode` / `b64decode` (`url=true` for URL-safe) and `hexencode` / `hexdecode`; a bytes field arrives as base64, so `{{ data | b64decode | hash }}` hashes its bytes.
- Syntax is checked when saved. Each render has a step budget, and its output at most 4 MiB; a template that breaks either, or fails, is a mapping error.

**Documents in bytes.** Bodies usually travel as BYTES (or STRING) holding JSON or another format. A copy rule can decode or encode them:

```json
{ "mode": "replace", "rules": [ { "target": ".", "source": "body", "decode": "json" } ] }
{ "mode": "replace", "rules": [ { "target": "body", "source": ".", "encode": "json" }, { "target": "topic", "value": "readings" } ] }
```

- `"decode": "json"`: the source (BYTES or STRING) is parsed as JSON and shaped by the target field, like a constant (a string becomes BYTES as base64, a DATETIME is RFC 3339), except that object keys the target doesn't declare are dropped. Target `"."` makes the decoded object the whole output (with `mode: replace`).
- `"encode": "json"`: the source value becomes JSON text in a BYTES or STRING target. Source `"."` is the whole input event. Integers stay exact numbers (a JavaScript reader loses precision above 2^53), datetimes are RFC 3339 in UTC, bytes are base64, packed arrays are arrays.
- Text that isn't JSON, or JSON that doesn't fit the target, is a mapping error. At most 32 levels of nesting.
- **Bytes as text** (no feature needed): `"encode": "base64"`, `"base64url"` (no padding) or `"hex"` writes a BYTES or STRING source as text; `"decode"` with the same names reads text back into BYTES (or a STRING, when it's UTF-8). Base64 is read with or without padding, hex in either case.
- **Hashes:** `"hash": "sha256"` on a copy rule writes a digest of the source: BYTES as they are, STRING as UTF-8, anything else as its JSON text (source `"."`: the whole input). What it writes follows the target: a STRING gets hex (or base64, base64url, hex with `"encode"`), BYTES the digest itself, an integer field a checksum's value. Hashes: `sha256`, `sha384`, `sha512`; checksums (fast, not secure, also as numbers): `crc32` (U32, U64 or I64), `xxh64` and `xxh3_64` (U64). E.g. `{"target": "id", "source": ".", "hash": "xxh3_64", "encode": "hex"}` gives every event a content id for the dedupe preset. For signatures (HMAC) use the crypto plugin.
- Other formats (the `mapping-formats` feature, in `edge`): `"yaml"`, `"xml"`, `"csv"` and `"msgpack"`, decoded and encoded as the [codec plugin](plugins/codec/README.md) does with its default options. Text is read as the target declares it (`temp: '21.5'` or `<temp>21.5</temp>` fills an F64); XML's root element is the document, attributes are `@name`, an element's text beside them `#text`, and encoding writes a `root` element. CSV is a list of rows: it decodes into an ARRAY field (of OBJECTs, the header naming the columns, `,` between them) and encodes an object or a list of them with a header row. MessagePack is binary: decoded from BYTES and encoded into BYTES. For other options (a `;` delimiter, records split into events, a schema registry), use the codec plugin. A server built without the feature refuses these rules (`check` lists them; such scenes import but don't run).

`mode` is `merge` (the default: start from the input event) or `replace` (start empty, so only the rules' targets are sent). **Paths** are dot notation: `a.b.c`, indexes `readings[0].value`, and quoted keys for unusual names `headers["content-type"]`. Missing levels are created when a target is set.

The output is then shaped to the target node's input schema. Conversions that lose nothing happen on their own (I32 → I64, a whole F64 → I32 that fits, OBJECT ↔ MAP). Fields the target doesn't declare are dropped. A value that can't be converted is a **mapping error**: the event isn't sent along that edge, and it's logged (rate-limited) and counted per node.

**Checked when saved:** condition fields must exist in the source's output schema with values of their type, paths must exist in the source node's output schema and the target node's input schema, constants must fit their target field, and a copy can't go between incompatible types (e.g. I32 into STRING). Problems come back as 422, all at once, and Lua code is compiled to check its syntax.

**Lua** (5.4). Beyond single `lua` rules, a mapping can have:

```json
{
  "filter": { "lua": "return payload.temperature > 30" },
  "script": { "lua": "return { url = 'https://api.example/' .. payload.device, alert = payload.temperature > 40 }" },
  "lua": { "max_instructions": 1000000, "timeout_ms": 50, "max_memory_bytes": 16777216 }
}
```

- `filter`: if it returns `false` or `nil`, the event isn't sent along this edge (Node-RED-style switch routing).
- `script` (instead of `rules`): returns the whole output; `return nil` drops the event on this edge.
- Code sees `payload` (the input event) and `meta` (`event_id`, `trace_id`, `hops`, `origin_node_id`, `create_time`), both read-only. Results are built as new tables. `json.encode(value)` and `json.decode(text)` convert to and from JSON text (the same rules as the codec above; decoded tables are ordinary, writable ones). `hash.sha256(data [, encoding])` (also `sha384`, `sha512`, `crc32`, `xxh64`, `xxh3_64`; encoding `hex` by default, `base64`, `base64url`, `bytes`, and `number` for the checksums), `base64.encode` / `decode` / `encode_url` / `decode_url` and `hex.encode` / `decode` work on strings, which hold BYTES fields as they are. The plugins' Lua (script transform, accumulator and presets, serial scripts, vision rules) has them too.
- **Sandbox:** only `string`, `table`, `math`, `utf8` and `json` are available. No files, processes, environment, network or loading other code (`io`, `os`, `require`, `load`, `dofile` and `debug` aren't there). Globals can't be assigned, so nothing carries over between events. Each edge has its own Lua state.
- **Limits per call** (`lua`, optional; defaults shown above): instructions, wall-clock time, memory. A script that breaks one, or fails, is a mapping error: the event is skipped on that edge, logged and counted.
- **Values:** strings and bytes are Lua strings; integers are exact (a U64 above `i64::MAX` is an error); floats are numbers; a DATETIME is epoch milliseconds (UTC); arrays are 1-based tables; maps and objects are tables; null is `nil`. Results are converted back by the target's schema, so `{}` becomes an empty array or map as the target field says, and a string becomes BYTES for a BYTES field.
- **A server built without Lua** refuses Lua mappings when they're saved. Scenes with Lua can still be **imported** there, but they can't be enabled: their Lua mappings are listed as problems.

### Status

- **`GET /api/scenes/by-id/{id}/status`**: the scene's `state` (`RUNNING`, `STOPPED`, `WAITING` while a pre-flight check runs or waits out retryable problems (`preflight`, `preflight_retry`), or `FAILED` with `errors`), `failed_update` when a running scene kept its previous graph because a change failed its checks, its hop limit, and per node:
  - the plugin's state (`LAUNCHING`, `WAITING`, `RUNNING`, `DISCONNECTED`, `UNHEALTHY`, `STOPPING`, `STOPPED`, `FAILED`), its pid, launches and last error;
  - `counters`: `emitted` (events the plugin produced), `received` (events delivered to it), `dropped`, `mapping_errors`, `restarts`;
  - the inbound `queue`: depth in events and bytes, drops by reason, time producers spent blocked (`blocked_ms`), delivery (`in_flight`, `redelivered`, `nacked`, `dead_lettered`), and disk details (`spill`, `durable`, on disk, written, refilled, whether the free-space guard is holding writes);
  - the plugin's `link`, for spotting slow links and setup problems: `heartbeats` (`last_rtt_ms`, the latest round trip of the hub's `PING`; `answered`; `missed`, not answered within three heartbeat intervals; `unexpected`, `PONG`s with a nonce the hub didn't send) and `connections` (`accepted`; `rejected`, declarations that don't match the node; `replaced` by a newer connection, e.g. two plugins started with the same id; and lost ones by cause: `closed_by_plugin` without `Exit`, `timed_out`, `io_errors` such as resets, `protocol_violations`). Closes the hub asks for (stop, reload, token renewal) aren't counted.
- **`GET /api/status`**: the server at a glance: every scene the director has handled since it started (state, node counts, its nodes' `emitted` / `received` / `dropped` counters added up), the hub's address and `hub_connections` (open now, still in their handshake, closed at once for the pending limits, handshakes that failed before reaching a node: bad or late `Initialize`, TLS, unknown id, wrong credentials), and memory and disk in use against their limits (the hub-wide queue budget, spill memory, spool files).

Counters start at zero when a node starts: when its scene starts, or when a reload restarts that node. Nodes a reload leaves running keep counting.

### Telemetry export

Traces of single events (which nodes they went through, how long they waited and took, what failed) go to an OpenTelemetry collector with `[telemetry.traces]`, and go on from a caller's W3C `traceparent`: see [configuration](docs/configuration.md#telemetrytraces). The rest of this section is about stats.

The same stats can be exported continuously. Sinks are configured in `[telemetry]`, and are all optional:

- **OpenTelemetry** (`[telemetry.otlp]`, the `otel` feature): exports to an OpenTelemetry collector or backend over **OTLP/HTTP (protobuf)**, every 60 s by default.

  ```toml
  [telemetry.otlp]
  endpoint = "http://collector:4318/v1/metrics"   # default: OTEL_EXPORTER_OTLP_(METRICS_)ENDPOINT, else localhost:4318
  headers = { authorization = "Bearer …" }       # values are never logged
  # interval_ms = 60000; timeout_ms = 10000; temporality = "cumulative"  # or "delta"
  # service_name = "flwrs"; service_instance_id = "plant-7"; resource = { "deployment.environment" = "edge" }
  ```

  Unset keys fall back to the standard `OTEL_*` environment variables (`OTEL_EXPORTER_OTLP_ENDPOINT`, `…_HEADERS`, `…_TIMEOUT`, `OTEL_METRIC_EXPORT_INTERVAL`, `OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE`, `OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES`). Metrics are named `flwrs.node.events.emitted`, `flwrs.node.queue.depth`, `flwrs.node.heartbeat.rtt`, `flwrs.node.connections.lost.timed_out`, `flwrs.hub.connections.open`, `flwrs.hub.queued_memory.usage` and so on (the full list is `ALL` in `app/src/modules/telemetry/samples.rs`), labelled `scene.id`, `node.id`, `plugin.id`, `plugin.version`; counters are monotonic sums, gauges are gauges. A collector that's unreachable only produces warnings; the server keeps running. gRPC isn't supported (use the collector's HTTP port, 4318).
- **Prometheus** (`[telemetry.prometheus]`, every build): `GET /metrics` on the server's HTTP port, the same metrics under their Prometheus names (`flwrs_node_events_emitted_total`), open to the API's clients and to a token of its own: see [configuration](docs/configuration.md#telemetryprometheus).
- **Local files** (`[[telemetry.file]]`, the `telemetry-file` feature): stats written to a folder, one file per time partition (a day by default), in a format that common tools read. Add one entry per format you want; several formats can share a folder.

  ```toml
  [[telemetry.file]]
  format = "sqlite"            # otlp-json | sqlite | influx | openmetrics
  dir = "/var/lib/flwrs/telemetry"
  # interval_ms = 10000        # how often stats are collected
  # flush_interval_ms = 60000  # how often they're written (a crash loses at most this much)
  # partition = "1d"           # length of one file: 30m, 1h, 6h, 1d, 1w, …; aligned to UTC
  # max_files = 30             # files kept, the current one included (default: a month of daily files)
  # max_bytes = 1073741824     # total size of this entry's files (default 1 GiB)
  # max_age = "90d"            # optional: also delete files older than this
  # compress = true            # gzip closed files of the text formats

  [[telemetry.file]]
  format = "otlp-json"
  dir = "/var/lib/flwrs/telemetry"
  ```

  | `format` | Files | Read by |
  |---|---|---|
  | `otlp-json` (needs `otel` too) | `.jsonl` → `.jsonl.gz`: one OTLP `MetricsData` per line, the OpenTelemetry file exporter's format | The OpenTelemetry Collector's `otlpjsonfile` receiver (replays into any backend), DuckDB's `otlp` extension, jq |
  | `sqlite` | `.db`, the schema below | Grafana (SQLite data source), Datasette, DuckDB, any SQL client |
  | `influx` | `.lp` → `.lp.gz`: InfluxDB line protocol, a line per node per collection (`flwrs_node,scene_id=…,node_id=…,plugin_id=…,plugin_version=… events_received=42i,queue_depth=0i,… <ns>`) | Telegraf (`inputs.file` / `inputs.tail`), `influx write`, InfluxDB, VictoriaMetrics, QuestDB |
  | `openmetrics` | `.om.d/` (open) → `.om.gz`: OpenMetrics text, assembled when the partition closes (`flwrs_node_events_received_total{…} 42 1793923200.000`) | `promtool tsdb create-blocks-from openmetrics` (backfill into Prometheus), VictoriaMetrics |

  Files are named `flwrs-metrics.<UTC start, e.g. 20261106T000000Z>.<extension>`. The current partition is appended to at every flush (and after a restart within it); when it ends, it's closed (gzipped, or assembled for OpenMetrics; a partition left open by a stopped server is closed at the next start), and the oldest files are deleted while there are more than `max_files` or they take more than `max_bytes` together (or are older than `max_age`), so the disk can't fill up. `0` turns `max_files` or `max_bytes` off, e.g. on a large network share. The current file is never deleted.

  **SQLite schema** (version 1, in `meta`):

  ```sql
  meta    (key TEXT PRIMARY KEY, value TEXT)  -- schema_version, partition_start, partition_end (RFC 3339), writer
  series  (id INTEGER PRIMARY KEY, metric TEXT, type TEXT,  -- 'counter' | 'gauge'
           unit TEXT, description TEXT,
           scene_id TEXT, node_id TEXT, plugin_id TEXT, plugin_version TEXT)  -- '' where a label doesn't apply
  samples (time INTEGER,                    -- Unix time, seconds
           series_id INTEGER REFERENCES series (id), value REAL,
           PRIMARY KEY (series_id, time))
  metrics -- view: time, metric, type, unit, scene_id, node_id, plugin_id, plugin_version, value
  ```

  For example `SELECT datetime(time, 'unixepoch'), value FROM metrics WHERE metric = 'flwrs.node.queue.depth' AND node_id = '…' ORDER BY time`. Counters restart at zero when their scene restarts.

### Moving scenes between servers

A scene can be exported from one flwrs server and imported into another, ready to run there with the same configuration:

```sh
curl -o line3.flwr http://source:8080/api/scenes/by-id/<id>/export          # tokens left out
curl -o line3.flwr "http://source:8080/api/scenes/by-id/<id>/export?include_secrets=true"
curl -o line3.far "http://source:8080/api/scenes/by-id/<id>/export?format=far"   # with the nodes' files
curl -F file=@line3.flwr http://destination:8080/api/scenes/import
```

- **The file** (`.flwr`, `application/vnd.flwrs.scene`) holds the scene's name, hop limit and defaults, every node (type, plugin id and version, config, the list of its uploaded files) and every edge (with its mapping). Format: the ASCII magic `FLWR`, a u32 little-endian length, the format version (`1.0.0`), then a protobuf `SceneFile` ([`app/schema/scene_file.proto`](app/schema/scene_file.proto)).
- **Secrets:** remote nodes' tokens and the plugins' secret settings are left out unless you export with `include_secrets=true`. Treat such a file like a password. Without them, the imported nodes need them set again (the import warns which) before the scene can be enabled.
- **Uploaded files:** `?format=far` exports a `.far` archive: a ZIP of the scene file and the nodes' uploaded files (a secret setting's file only with secrets). The import also takes a ZIP, tar or tar.gz with one `.flwr` at its root: files are matched by content (SHA-256) wherever they are in it. Uploads the import doesn't carry are reported, and the scene can't be enabled until they're uploaded. Limits: `[scenes] max_import_bytes` (the file, and what an archive unpacks to) and `max_import_entries`.
- **Ids:** an import always creates a new scene with new node and edge ids, so the same file can be imported twice. Remote nodes keep their `remote_id` (the export fills it in from the node id if it was never set), so remote plugins don't need to be restarted with new ids.
- **Mappings travel with the scene** (as JSON, Lua code included), and the destination checks them against **its** plugins and build: a mapping that names a field the destination's plugin version doesn't have, Lua code with a syntax error, or any Lua on a server built without Lua support is reported as a problem (blocking enabling), not an import error. Only an invalid mapping shape (e.g. a malformed path) makes the file itself invalid.
- **Imports always arrive disabled.** The file's own structure is checked strictly (422 with every problem). Plugins the destination doesn't have, or has with another type, don't block the import: they're reported as `problems` (in the import response and by `…/check`), and enabling is refused until they're fixed, e.g. by uploading the plugin. A different plugin version is only a warning.

## Plugin packages

Plugins are installed into the server as **packages**: a ZIP with `manifest.json` at its root, the executable, and the files the manifest references.

```json
{
  "manifest_version": 3,
  "id": "ticker",
  "name": "Ticker",
  "version": "0.1.0",
  "type": "SOURCE",
  "executable": "bin/flwrs-ticker",
  "launch_args_schema": "schema/launch_args.json",
  "payload_schemas": { "out": "schema/out.json" },
  "ui": { "icon": "ui/ticker.svg", "categories": ["Triggers"], "docs": "README.md" }
}
```

The manifest names the plugin's type and version, its payload schemas (fixed, or taken from each node's settings), and a JSON Schema of a node's settings (`launch_args`). That schema also says how each setting reaches the plugin (a command-line argument, an environment variable, or a file in the node's `config/` folder), which ones are secrets, which hold code, which have a **template** (a sample the editor fills an empty field with, e.g. an API document or a script), and how a UI should present them. A local plugin runs in a folder of its own per node, where it can keep state. **The format and the launch contract are specified in [`docs/plugin-spec.md`](docs/plugin-spec.md)**, for plugin authors in any language.

**Managing plugins** (REST, documented in Swagger UI):

| Request | Purpose |
|---|---|
| `POST /api/plugins` with multipart field `file` | Upload and register a package. Responds 201; 409 if the id exists; 422 with a list of every problem if the package is invalid. |
| `GET /api/plugins`, `GET /api/plugins/by-id/{id}` | List or get registered plugins (with `node_defaults`: what a node gets for each run-time setting it leaves out). |
| `GET /api/plugins/by-id/{id}/launch-args-schema` | The plugin's launch-args JSON Schema. |
| `GET …/by-id/{id}/ui/{icon\|docs}`, `…/definitions/{path}`, `…/templates/{path}`, `…/graph-catalogs/{path}` | Files the package names for editors: its icon and docs (its README), a code field's definitions (completion), a field's template, a graph setting's catalog (node types and ports). Only those files, sandboxed. |
| `POST /api/plugins/remote`, `GET/PUT …/by-id/{id}/definition`, `GET …/by-id/{id}/export` | **Remote plugin definitions**: a plugin that runs elsewhere, described here (type, payload schemas, settings) so its nodes can be placed, wired and checked; the web UI has a wizard for them. Need the admin token or loopback, not `allow_upload` (they run nothing here). |
| `PUT /api/plugins/by-id/{id}` with multipart `file` | Upgrade. The id and type must stay the same; refused (409) if any scene node's `launch_args` would become invalid. |
| `DELETE /api/plugins/by-id/{id}` | Deregister and remove the files. Refused (409) while scene nodes use the plugin. |

```sh
cargo trellis package plugins/http_sink                 # → target/plugins/http-sink-0.1.0-<platform>.zip
curl -F file=@target/plugins/http-sink-0.1.0-macos-aarch64.zip http://localhost:8080/api/plugins
```

> **Security:** an uploaded plugin is code the server will run. Upload, upgrade and delete are **off by default** (`[plugins] allow_upload = true` turns them on). When they're on, callers need, on top of the API's own auth, the admin token in `X-Flwrs-Admin-Token: <[plugins] admin_token>`, or, if no token is configured, must connect from loopback. `config.dev.toml` enables uploads from loopback for development.

## Writing a plugin

Plugins are packaged and run as described in the [plugin specification](docs/plugin-spec.md).

**In Rust:** create a binary crate under `plugins/`, add it to `members` in the root `Cargo.toml`, depend on `flwrs-plugin`, implement `Sink`, `Source` or `Transform`, declare the plugin's schema, parse the server's bootstrap arguments with `flwrs_plugin::cli::Bootstrap` (feature `cli`, flattened into your clap arguments), and run the matching runner (`SinkRunner`, `SourceRunner`, `TransformRunner`). The runner handles the connection (token from `FLWRS_TOKEN` or `ConnectionConfig::with_token`; TLS with the `tls` feature), the handshake, heartbeats, credit, acks, reconnecting, logging and shutdown.

- A sink's `consume_event` gets an `InboundEvent` (payload, metadata, attempt); `Ok` acks it, an error NACKs it (`SinkError::retryable` to have it delivered again).
- A transform's `process_event` returns any number of outputs, sent tied to their input (so the trace continues), then the input is acked. A stateful transform returns none until it's ready, and can emit later through its `LocalSink`: `emit` starts a new trace, `emit_linked` continues an earlier input's.
- A source emits through the `LocalSink` it gets in `initialize`: `emit` (waits for credit), or `emit_confirmed` (also waits until the hub has stored the event). `ready` waits for credit without sending, so a source can drop stale data instead of queueing it.

[`plugins/http_sink`](plugins/http_sink) (a sink) and [`plugins/ticker`](plugins/ticker) (a source) are complete examples, including its package files and its trellis tests (`tests/trellis.rs`, with trellis as a dev-dependency). Package it with `cargo trellis package plugins/http_sink` (`--target <triple>` to cross-build, e.g. for a Raspberry Pi).

**In any other language:** build an executable that follows the [plugin protocol](docs/protocol.md). Generate message types from `plugin/schema/*.proto`, implement the framing (a few dozen lines in most languages), and follow the lifecycle and reconnect rule; section 16 of the spec lists the minimum. [`examples/plugins/`](examples/plugins) has minimal demo HTTP sinks in Python, Go, TypeScript (Node.js) and Java, each with a `build.sh` that produces an uploadable package. Check yours with trellis (`cargo trellis audit <package>`; `test` and `bench` too), and package it with `cargo trellis package` and a `[build]` command in `trellis.toml`.

## Roadmap

What's next after 0.1.0, roughly in order:

1. **More base plugins.** Common sources, transforms and sinks, so typical workflows need no custom plugin: still missing is general ML inference as a transform, among others. What there is today is listed in [docs/plugins.md](docs/plugins.md).
2. **More storage back-ends.** The main database and node queues can live in SQLite, PostgreSQL or MySQL / MariaDB (see *Stores*); next are tools to move a server's data between stores.
3. **Clusters, beyond placement.** Cluster mode is in ([docs/cluster.md](docs/cluster.md)): scenes spread across instances by what they need and by load, busy scenes split over several instances, failover, drains and rolling upgrades. The operator installs plugins from packages in buckets; next are `https://` and OCI registries as sources, with checks of where a package comes from.
4. **Profiling and optimisation.** Throughput, latency and memory are measured per plugin with `trellis bench` (each plugin's README has a *Footprint* section), and for the server with its plugins by the [benchmark suite](#benchmarks): so far on a Raspberry Pi 3; more machines (an Intel NUC, a laptop, a server) are next. Done so far: credit handed to a source's waiting senders in order, longest-waiting first (up to 1.7× for sources whose clients outrun their credit); per-connection buffer settings for the WebSocket plugins (~130 → ~11 KiB per push-sink client); a small HTTP/2 send buffer for the server plugins (1 000 HTTP/2 SSE subscribers: ~3.7× the throughput at a fifth of the memory); trellis's own timer lateness kept out of its latency numbers. Open: batching writes to many WebSocket clients, durable queues' fixed 5 ms batching window, keyed parallelism in the script transforms, TLS handshake cost when connections churn, and the HTTP and WebSocket sources' binary sizes (18–22 MB). See `ideas/` for the designs.
5. **The web UI, beyond a single admin.** The UI itself is in: login with the secret key, the overview (live charts while it's open), the scenes list, the scene editor (canvas, drafts with undo and review, node settings with templates, the edge mapping editor with a live test, live flow and health on the canvas), node logs and stats, plugin pages and the remote plugin wizard, and the server's configuration with guarded restarts. Next: users in a database and single sign-on (OIDC), drafts per user (today one per scene), history beyond what an open page has seen (from the telemetry files), and settings that apply without a restart.

Beyond these, [`ideas/`](ideas) collects design notes for possible future work, one per idea with its status: for example event-time windows, keyed parallelism, byte-based credits, idempotency keys, TLS certificate hot reload, post-quantum key exchange on TLS links, HTTP/3 and WebTransport, a WebSocket client source, persistent replay for the push sinks, settings that apply without a restart, and UI history from the telemetry files. They aren't commitments: each is weighed before it's built.

Smaller known gaps are listed in [AGENTS.md](AGENTS.md), *Current state / known gaps*.

## Contributing with AI agents

LLM agent instructions live in [AGENTS.md](AGENTS.md), not in tool-specific files such as `CLAUDE.md`.

## License

[Apache 2.0](LICENSE)

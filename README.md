<img src="flwrs-logo.svg" alt="flwrs logo" width="100" height="100" align="right">

# flwrs

[![CI](https://github.com/hyarthi/flwrs/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/hyarthi/flwrs/actions/workflows/ci.yml?query=branch%3Amain)
[![Release](https://img.shields.io/github/v/release/hyarthi/flwrs?filter=v*&label=release)](https://github.com/hyarthi/flwrs/releases)
[![Docker](https://img.shields.io/docker/v/hyarthi/flwrs?sort=semver&label=docker)](https://hub.docker.com/r/hyarthi/flwrs)
[![flwrs-plugin](https://img.shields.io/crates/v/flwrs-plugin?label=flwrs-plugin)](https://crates.io/crates/flwrs-plugin)
[![flwrs-trellis](https://img.shields.io/crates/v/flwrs-trellis?label=flwrs-trellis)](https://crates.io/crates/flwrs-trellis)

**Event workflows from ready-made plugins, from a Raspberry Pi to a cluster.**

Draw a workflow in the browser, connect devices, brokers, databases, files, web services and cameras, and flwrs keeps it running. It's one lightweight server, written in Rust and inspired by [Node-RED](https://nodered.org/). Each step runs as a process of its own, in any language, so a crash or a slow step doesn't take the rest down.

- **Little to no code.** A visual editor with drafts, undo and a live view of the events flowing. Mappings, templates and Lua cover what's in between.
- **[37 plugins](docs/plugins.md) to start with.** HTTP, WebSocket, MQTT, Kafka, NATS, SQL databases and their change streams, files and object stores, serial devices, data formats, and ML/AI, starting with a [vision source](plugins/cv_source/README.md) that runs models on a camera.
- **Events don't get lost quietly.** Typed payloads, flow control, acknowledgements and redelivery, and durable queues that survive a power cut.
- **Fast, small, and spreads out.** [Tens of thousands of events per second](#how-does-flwrs-compare) on three cores of an Apple M2. The server idles at under 40 MB on a Raspberry Pi 3, and nodes of a workflow can run on [other devices](docs/scenes.md#remote-nodes). In a data centre, a [cluster](docs/cluster.md) spreads workflows over several servers and moves them when one goes away.
- **Plugins in any language.** An open [protocol](docs/protocol.md), a Rust SDK, and a toolkit that tests and packages plugins.
- **Free and open source,** under Apache 2.0, clusters included.

📖 **[Documentation](https://hyarthi.github.io/flwrs/docs/)** · 📦 **[Downloads](https://github.com/hyarthi/flwrs/releases)** · 🐳 **[Docker](https://hub.docker.com/r/hyarthi/flwrs)** · 💬 **[Discussions](https://github.com/hyarthi/flwrs/discussions)** · 👋 **[Discord](https://discord.gg/ZfpreDMgAn)**

## Quickstart

Five minutes to a running workflow: a ticker sends an event every second, and an HTTP push sink serves them to anyone listening.

```mermaid
flowchart LR
  tick["ticker<br/>(source, every 1 s)"] -- "mapping: event → JSON in data,<br/>channel 'ticks'" --> push["http-push-sink<br/>(127.0.0.1:8090)"]
  push -- "SSE: GET /subscribe/ticks" --> you(("curl"))
```

**1. Get flwrs and start it.** From the [releases page](https://github.com/hyarthi/flwrs/releases), take `flwrs-single-with-plugins-…` for your system. On Linux and macOS:

```sh
V=0.1.0 P=linux-x86_64      # or linux-aarch64, macos-aarch64
curl -LO https://github.com/hyarthi/flwrs/releases/download/v$V/flwrs-single-with-plugins-$V-$P.tar.gz
tar xzf flwrs-single-with-plugins-$V-$P.tar.gz && cd flwrs-single-with-plugins-$V-$P
./flwrs-app
```

On Windows, unpack the `.zip` and start `flwrs-app.exe`. To build from source instead, see [Building](docs/building.md).

**2. Build the workflow.** Open <http://127.0.0.1:8080/>, then *Scenes* → *New scene*:

- Drag a *Ticker* and an *HTTP push sink* from the palette.
- In the push sink's settings, set *Listen on* to `127.0.0.1:8090` (the server itself uses 8080).
- Connect the ticker to it, and open the edge's mapping by its cog. Add two rules: *Set* `channel` to `"ticks"`, and *Encode* `.` (the whole event) as JSON into `data`.
- Submit the draft and switch the scene on.

<details>
<summary>Or do the same from the command line</summary>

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

</details>

**3. Watch the events:**

```sh
curl -N http://127.0.0.1:8090/subscribe/ticks
# id: mwv7wz3k-6
# data: {"emit_time":"2026-11-24T21:39:58.099669Z","label":"","missed":0,"seq":6,"tick_time":"2026-11-24T21:39:58.096812Z"}
```

The scene's page shows the flow live, and its *Stats* tab the counters. Stop the server with Ctrl+C. Everything it wrote is in the `data` folder.

**Next:** the [concepts](docs/concepts.md), [scenes](docs/scenes.md), [mappings](docs/mappings.md), or a [plugin of your own](docs/writing-a-plugin.md).

## Key concepts

- A **scene** is a workflow: a graph of **nodes** (plugins with their settings) and **edges** (the way events take, with an optional **mapping** that changes or filters them).
- A **plugin** is a program that does one thing. A **source** emits events, a **transform** changes them, a **sink** takes them somewhere. The server starts one process per node, and the plugin connects back to it. It can also run on another machine.
- Every node that receives events has a **queue**: in memory, spilling to disk, or durable.
- One server runs all its scenes. In a **cluster**, several share them.

More in [Concepts](docs/concepts.md).

## Running it

| | |
|---|---|
| **A download** | Linux and Windows (x86-64, ARM64), macOS (Apple silicon): [Installing and running](docs/running.md) |
| **A container** | `hyarthi/flwrs` on Docker Hub: [flwrs in a container](release/image/README.md) |
| **Kubernetes** | A [Helm chart](deploy/helm/flwrs/README.md) and an [operator](operator/README.md) |
| **From source** | Rust, a C compiler and Node.js: [Building](docs/building.md) |

Before others can reach your server, set a [secret key](docs/running.md#access-keys-and-tokens). Until then it only answers its own machine. What hardware it takes: [System requirements](docs/system-requirements.md).

## Performance

On a Raspberry Pi 3 B+ (1 GB), measured end to end over the network from a second machine:

| | Events/s at most | Latency at 100 events/s (p50 / p99) |
|---|---:|---|
| WebSocket in, WebSocket out | 1,837 | 1.9 / 2.5 ms |
| HTTP requests out, 1 KB | 2,170 | 2.4 / 3.1 ms |
| Through a durable queue, on an SD card | 531 | 20 / 76 ms |

The [benchmark suite](bench/README.md) has the full results and all 42 scenarios, to run on your own machines.

## How does flwrs compare?

**Fast and small.** flwrs puts a visual editor, delivery guarantees, isolated steps in any language and clustering into one small server, all of it free. The same workflows in each tool, with 3 cores and 3 GB on an Apple M2:

| | flwrs | Node-RED | n8n | Apache NiFi |
|---|---:|---:|---:|---:|
| **Heavy analysis** (Fourier transforms, 1,500 comparisons), messages/s | **2,610** | 345 | 30 | 1,570–2,150 |
| A small workflow's delay next to it, p99 | **1.6 ms** | 51 ms | 337 ms | 25 ms |
| **One small calculation**, messages/s | 47,800 | 47,200 | 140 | 8,300 |
| **18 small steps in a row**, messages/s | **8,200** | 7,300 | 84 | 5,900 |
| **Memory**, idle | **66–88 MB** | 108–111 MB | 513–515 MB | 1,177–1,185 MB |

- **Heavy steps are where it shines:** as a compiled plugin working on two messages at once, seven times Node-RED's rate, and more than NiFi in a fifteenth of its memory.
- **No noisy neighbours.** A small workflow next to a large one stayed fast: 0.4 ms at the median, 1.6 ms at the 99th percentile.
- **Nothing lost.** All 4.9 million messages sent through flwrs in these runs came back with the right result, at full load too.
- **Memory stays flat under load**, even with 21 plugin processes: at most 110 MB here.

A long chain of tiny steps is where isolation has its price: flwrs keeps up, but uses more CPU than Node-RED. The [set-up, all the figures and eKuiper's](docs/comparison.md#footprint) are in the full comparison, and [you can run it yourself](bench/compare/README.md).

What else sets them apart:

| | flwrs | Node-RED | n8n | Apache NiFi | MediaPipe |
|---|---|---|---|---|---|
| **Made for** | Event workflows, edge to data centre | Event workflows, IoT | Automation between apps | Enterprise data flows | ML inside your app |
| **Steps run in** | A process per node | One Node.js process | Node.js, workers | The JVM | Your process |
| **Extend it in** | Any language | JavaScript | TypeScript / JavaScript | Java; Python (beta) | C++ |
| **Waiting events survive a crash** | With durable queues | Not built in | Executions, in queue mode | Yes | No |
| **One workflow over several devices** | Yes | No; FlowFuse links separate flows | No | No; MiNiFi agents run their own | No |
| **Several servers** | Yes | Through FlowFuse | Workers; several mains need a licence | Yes | Not applicable |
| **License** | Apache 2.0 | Apache 2.0 | [Source-available](https://docs.n8n.io/sustainable-use-license/), limits commercial use | Apache 2.0 | Apache 2.0 |

- **vs Node-RED:** a crashing node can't take the others down, one workflow can span a central box and the devices around it, each running only its plugins, and events are acknowledged and redelivered. Clusters are included, where Node-RED needs FlowFuse. Node-RED has the larger library of nodes.
- **vs n8n:** events stream continuously instead of a run per trigger, devices and the edge are at home, and the license has no commercial limits. n8n connects more SaaS apps.
- **vs NiFi:** the same small program on a Raspberry Pi and in a cluster, without a JVM. NiFi is the veteran, with data provenance.
- **vs MediaPipe:** not a library but the whole way from camera to action, and it runs several of MediaPipe's models.

The [full comparison](docs/comparison.md) has the details, eKuiper and others, and the sources.

## Documentation

All of it is on the [documentation site](https://hyarthi.github.io/flwrs/docs/), and in [`docs/`](docs/README.md).

| Using flwrs | Building on flwrs |
|---|---|
| [Installing and running](docs/running.md) | [Writing a plugin](docs/writing-a-plugin.md), step by step |
| [Scenes](docs/scenes.md), [mappings](docs/mappings.md), [event delivery](docs/delivery.md) | [Plugin protocol](docs/protocol.md) and [plugin specification](docs/plugin-spec.md) |
| [Plugins](docs/plugins.md) | [`flwrs-plugin`](plugin/README.md), the Rust SDK |
| [Configuration](docs/configuration.md), [storage](docs/storage.md) | [`flwrs-trellis`](trellis/README.md): package, audit, test and benchmark plugins |
| [Operations](docs/operations.md), [clusters](docs/cluster.md) | [Example plugins](examples/plugins/README.md) in Python, Go, TypeScript and Java |
| [API overview](docs/api.md) | [Building](docs/building.md) flwrs |

**Demos** to install and play with are in [flwrs-demos](https://github.com/hyarthi/flwrs-demos). The first is a cartoon dog on a web page that obeys hand gestures seen by a webcam.

## Roadmap

What's planned, and how to have a say in it: [docs/roadmap.md](docs/roadmap.md).

## Contributing

Bug reports, ideas, plugins and fixes are welcome: see [CONTRIBUTING.md](CONTRIBUTING.md). Questions go to [Discussions](https://github.com/hyarthi/flwrs/discussions) or [Discord](https://discord.gg/ZfpreDMgAn), and security problems [privately to the maintainer](SECURITY.md).

Working with an AI agent? Its instructions are in [AGENTS.md](AGENTS.md).

flwrs began for me as a test and learning bed for Rust, edge and heavy-load event systems and ML/AI models, and still is one. Happy to hear suggestions to help improve my understanding of the topics and flwrs itself.

## License

[Apache 2.0](LICENSE)

# Benchmarks

The benchmark suite for flwrs: the server and each of its plugins measured on a
machine (the *target*), with the load generated and timed on another one (the
*load machine*). The target runs only the server and its plugins. Scenarios
are files with versions, so runs on different machines (a Raspberry Pi 3, a
laptop, a server) compare like for like. The tool is trellis
(`flwrs-trellis suite`, [trellis/README.md](../trellis/README.md#suite)); this
folder holds the scenarios, the machines and the results.

## Results so far

Every event goes out from the load machine through a source, the hub and a sink, and comes back to it, so latency is end to end on one clock, network included.

### Raspberry Pi 3 Model B+

The machine (4 × Cortex-A53 at 1.4 GHz, 1 GB, Debian 13, SD card), wired to the load machine, flwrs `c67f4f1`. The figures are from the run with the CPU governor set to `performance`:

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

- [pi3, governor `performance`](results/pi3/20261205-112828-c67f4f1/report.md)
- [pi3, governor `ondemand`](results/pi3/20261204-192842-c67f4f1/report.md)

## Running the suite

```sh
cargo trellis-release suite build  --target pi3          # the server (edge flavour) + every plugin, for the target's platform
cargo trellis-release suite deploy --target pi3          # copy them over, install the plugins
cargo trellis-release suite run    --target pi3 --var clip=c.mjpeg   # every scenario (or ids / globs: 'hub.*' ws_sink.m)
cargo trellis-release suite report bench/results/pi3/<run> [bench/results/<target>/<run>]   # Markdown tables; two runs → a comparison
cargo trellis-release suite list
```

From the repo root: `cargo trellis-release` is trellis as a release build,
and the suite folder (`--dir`) defaults to `bench`. `suite run` refuses a
debug build of trellis: its load generator would be the bottleneck.

Needs on the load machine: Rust, rsync and ssh; for an arm64 Linux target from
an Apple Silicon Mac, Podman or Docker (the build runs in a `linux/arm64`
container, natively). On the target: Python 3 and curl. Nothing else is
installed there.

## How a scenario runs

1. The server starts fresh on the target (`.data/` keeps only the installed
   plugins between scenarios): logging at WARN, plugins left to pick their own
   thread counts, defaults otherwise (`run.json` has its config).
2. The load generator starts on the load machine (inside trellis, on threads
   of its own): its receivers (an HTTP server, a WebSocket server, and an MQTT
   broker when the scenario uses MQTT). Then the scene is created through the
   REST API, with sinks pointed at those receivers, and enabled.
3. Phases, each with a warm-up (not counted), a measured part and a drain:
   - `idle`: nothing sent (the idle cost of the scene);
   - `max_c<N>`: closed loop, N events on their way end to end at once: the
     most it takes;
   - `rate_<R>`: open loop, R events/s on a fixed schedule: latency at a
     given load. Rates over 1.5 × what the closed loop reached are skipped,
     and so are higher rates once one falls behind. The schedule is kept by
     a thread of its own (short sleeps, then a spin); an event's latency
     starts when it's handed to a connection, so the pacer's own lateness
     (`pacing_us`, reported apart; microseconds on an idle load machine)
     isn't counted, while time queued behind busy connections is;
   - `steady`: sources that make their own events (ticker, vision).
4. Every event the load generator sends is JSON carrying an id and its send
   time (`{"bid", "bt", "device", "v", "readings"?, "pad"}`, padded to the
   scenario's size), and it comes back to the load generator through a sink,
   so **latency is measured on one clock**, end to end: load machine →
   source → hub → (transforms) → sink → load machine, network included. A
   ticker's events carry the target's time; the clock offset measured at the
   start of the run (closest of 20 round trips over ssh) corrects it.
5. On the target, a sampler samples every second: CPU time and RSS of the
   server and every plugin process, the machine's CPU, memory, disk writes,
   network, and on a Pi temperature, clock and throttling. The server's
   per-node counters (emitted, received, dropped, queue stats) are read at the
   start and end of each measured part.

## Next to other tools

[compare/](https://github.com/hyarthi/flwrs/tree/main/bench/compare) runs the same workflows in flwrs, Node-RED, eKuiper, n8n and NiFi, apart from this suite: [its README](compare/README.md).

## Scenarios

`scenarios/<family>/<tier>.toml`: a family per plugin, plus `hub` (the hub's
own cost) and `queue` (spill and durable queues), each in three tiers: `s`
(simple: the plugin in a minimal pipeline, 100 B events), `m` (medium: more
connections, 1 KB typed events, state, fan-out), `l` (large: many
connections or nodes, 4–16 KB events, heavier settings). A plugin under test is
paired with the cheapest partners: the WebSocket source to feed it, the
WebSocket sink to bring events back (`hub.s` is that pair alone, the
baseline).

A scenario's file is all of it: the nodes (plugin, settings, files), the
edges and their mappings, the load (injector, receivers, payload, copies per
event), the phases. **Don't change a scenario's meaning without raising its
`version`**: results record the version and the file's hash, and the
comparison only lines up equal versions.

```toml
id = "hub.s"
version = 1
title = "..."

[scene]
replicas = 1                  # copies of the graph, each its own scene

[nodes.src]
plugin = "ws-source"
args = { listen = "0.0.0.0:${port.src}", paths = ["/in"], auth = "none" }
# args_file = "x.json"        # settings from a JSON file (merged under args)
# args_text = { openapi = "../_shared/reading.openapi.yaml" }   # a setting as a file's text
# args_json = { graph = "pose.graph.json" }                     # a setting as a file's JSON
# runtime = { queue = { durable = true } }                      # the node's run-time settings
# uploads = ["model.onnx"]    # files uploaded to the node (pinned in the family's models.txt)

[[edges]]
from = "src"
to = "sink"                   # or a list: fan-out
mapping = { mode = "replace", rules = [{ target = "data", source = "data" }] }

[load]
injector = { kind = "ws", urls = ["ws://${target}:${port.src}/in"], connections = 1 }
receivers = [{ kind = "ws" }] # http, ws (reply_id_path), mqtt (filter, qos), sse / ws_client (url, count)
payload = { bytes = 100, keys = 1, readings = 0 }
copies = 1                    # arrivals expected per event (fan-out × subscribers)
correlate = true              # false: outputs aren't one per input (windows, own events)
# broker = true               # the embedded MQTT broker (${recv.broker})

[run]
max = { concurrency = 16 }
rates = [100, 1000, 5000]
# idle_s = 10; warmup_s = 3; duration_s = 15; drain_s = 5; steady_s = 30
```

Placeholders: `${target}` / `${loadgen}` (the addresses in the target file),
`${port.<node>}` (a port per node and replica on the target),
`${recv.http}` / `${recv.ws}` / `${recv.broker}` (the load generator's),
`${var.<name>}` (`--var`), `${file.<name>}` (a `[files]` entry copied to the
target, its path there). Unknown keys are refused.

The vision scenarios (`cv_source.*`) need a clip, `--var clip=<file.mjpeg>`
(its SHA-256 goes into the results; compare runs on the same clip only); they
are skipped without one. Their models are downloaded once, checked against
the pins in `scenarios/cv_source/models.txt`.

## Targets

`targets/<name>.toml` (git-ignored but for `example.toml`, which documents the
keys): the platform to build for, the two addresses, the folder on the target,
ssh, and optionally the CPU governor runs need (`cpu_governor =
"performance"`: checked before a run, set with `sudo -n` if the login may,
and put back after; `--cpu-governor` overrides it). `--target local` runs the
server on the load machine itself (a quick check; the two then compete for
the CPU, so don't compare it with real targets). Use a cable between the
machines: WiFi's jitter ends up in the latencies.

## What results hold

`results/<target>/<date>-<flwrs commit>/`:

- `run.json`: the target's hardware and OS (incl. its CPU governor), the flwrs
  commit and build, binary and package sizes, the clock offset, the server
  config, the suite's commit and trellis version;
- `scenarios/<id>.json`: per scenario its file and hash, the load generator's
  set-up, the scene's node ids, and per phase the load generator's numbers
  (sent, completed, lost, failed, refused, latency percentiles), the resources
  per process and the machine's, the per-node counters, and the server log's
  tail;
- `summary.csv`: a row per scenario and phase;
- `report.md`: `trellis suite report`'s tables;
- `flwrs.diff`: the uncommitted changes the server was built with, if any
  (the folder name then ends in `-dirty`).

`run --resume <folder>` continues a run that broke off (scenarios with results
are skipped). `run --quick` runs every phase short, with the first rate only,
into `.state/quick/`: a check that scenarios run, not a measurement.

| Run | Machine | Notes |
|---|---|---|
| [pi3/20261205-112828-c67f4f1](results/pi3/20261205-112828-c67f4f1/report.md) | Raspberry Pi 3 Model B+ (4 × Cortex-A53, 1 GB), Debian 13 | CPU governor `performance` |
| [pi3/20261204-192842-c67f4f1](results/pi3/20261204-192842-c67f4f1/report.md) | Raspberry Pi 3 Model B+ (4 × Cortex-A53, 1 GB), Debian 13 | CPU governor `ondemand` |

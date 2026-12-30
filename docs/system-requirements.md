# System requirements

What flwrs needs to run, for the server (the hub and its ordinary plugins) and for the vision source. Two machines are measured so far: a Raspberry Pi 3 Model B+ (the benchmark suite) and an Apple M2 running Linux in a virtual machine (memory and higher rates). Every figure for other machines is an **extrapolation** from those, marked as one, and will be replaced by measurements as other machines are benchmarked.

The measurements: two runs of the benchmark suite on a Raspberry Pi 3 Model B+ (4 × Cortex-A53 at 1.4 GHz, 1 GB RAM, SD card, Debian 13 64-bit), flwrs `c67f4f1`, the load generator on another machine:
- [Run 2026-12-05](../bench/results/pi3/20261205-112828-c67f4f1/report.md) (CPU governor `performance`), cited below.
- [Run 2026-12-04](../bench/results/pi3/20261204-192842-c67f4f1/report.md) (governor `ondemand`): the same figures within a few percent.

Scenario definitions are in [`bench/scenarios/`](../bench/scenarios/); how the suite measures is in [`bench/README.md`](../bench/README.md).

## How load is counted

**Events per second** here means **handovers**: an event delivered from one node to the next. An event that a source emits and that passes through a transform to a sink is two handovers. Summed over all scenes, this is the rate of the `received` counters on the overview page. It's the unit the hub's work scales with: each handover is a routing step, a mapping, a queue push, and a delivery to a plugin process.

A scene's handover rate is its source rate times the number of edges an event crosses. For example, 100 events/s from a source through a 5-node pipeline (4 edges) is 400 handovers/s. A fan-out to four sinks also counts four.

## The server

### Measured on the Pi 3 B+

| Scenario | Handovers/s | CPU (server + plugins, % of one core) | CPU time per handover | p99 latency | Resident memory, summed (server + plugins) |
|---|---:|---:|---:|---:|---:|
| [`hub.s`](../bench/scenarios/hub/s.toml): source → sink, 100 B | 1000 | 72 + 114 | 1.9 ms | 7.4 ms | 34 + 13 MB (2 plugins) |
| [`hub.l`](../bench/scenarios/hub/l.toml): 4 scenes × (source → 4 sinks), 4 KB, 20 plugin processes | 400 (100 in) | 24 + 48 | 1.8 ms | 4.3 ms | 39 + 107 MB |
| `hub.l` | 2000 (500 in) | 106 + 252 | 1.8 ms | 91 ms | 39 + 107 MB |
| [`hub.m`](../bench/scenarios/hub/m.toml): fan-out to 2 sinks, Lua filter + rule, 1 KB | 200 (100 in) | 23 + 21 | 2.2 ms | 4.0 ms | 35 + 17 MB |
| [`queue.s`](../bench/scenarios/queue/s.toml): `hub.s` with a durable queue on the SD card | 500 | 56 + 45 | 2.0 ms | 123 ms | 34 + 13 MB |

The most each scenario sustained (its `max` phase): `hub.s` 1840 handovers/s, `hub.l` about 2340 (585 in × 4), `hub.m` about 1140 (570 in × 2). At these rates the Pi's four cores are close to fully used.

From these:
- **CPU:** about **1.8–2.2 ms of Cortex-A53 time per handover** (1.4 GHz), plugins included. That's about 500 handovers/s per core. The server's own share is 30–40 %, the rest is the plugins'. Lua in a mapping adds about 0.4 ms.
- **Durable queues on an SD card:** fine for throughput at 500/s, but each commit waits for the card, so p50 latency rises to about 25 ms and p99 to about 120 ms.
- The memory column sums each process's resident size, which counts the pages processes share (the plugin executable's code, the C library) once per process. It overstates what the processes use together; the next section measures that properly.

### Memory, measured by each process's share

Three scenes of 7 nodes (a ticker → a Lua script transform → 5 debug sinks, which keep every event in SQLite), 21 plugin processes, small events, on Linux aarch64 (Debian 13 in a container, an Apple M2 virtual machine with 6 cores), the 0.0.1 `linux` release build, December 2026. Memory is the proportional set size (PSS): each shared page is split between the processes that map it, so the figures add up to what the machine actually spends. Measured with a one-off script, not yet a scenario of the benchmark suite.

| Handovers/s | Server | 21 plugin processes | Total | CPU (server + plugins, M2 cores) |
|---:|---:|---:|---:|---:|
| 200 | 38 MB | 27 MB | **65 MB** | 0.14 |
| 500 | 38 MB | 32 MB | **70 MB** | 0.26 |
| 1000 | 39 MB | 41 MB | **79 MB** | 0.46 |
| 4800 | 39 MB | 65 MB | **104 MB** | 0.82 |
| 9800 | 39 MB | 67 MB | **106 MB** | 0.95 |

- The **server** stays at about **38–39 MB** at every rate.
- A **plugin process** costs about **1.3 MB** at 200/s for a second or later instance of a plugin already running (they share its code), rising to about 3 MB each at thousands of events/s (buffers, the debug sinks' SQLite caches). The **first instance** of each plugin also brings its code: about **4–6 MB**, more for Lua plugins. A scene whose 30 nodes are all different plugins costs up to about 6 MB per node; one that uses a few plugins many times, much less.
- Shrinking the queue limits to the small-device settings below changed nothing at these steady rates: same throughput, no drops, the same memory and CPU within 1 MB and 0.06 cores. Queues are nearly empty while consumers keep up; their limits only matter when events back up.

### Minimum and recommended (extrapolated)

Target: **2–3 scenes of 5–10 nodes (up to 30 nodes)**, running comfortably (**at most half the CPU in use**). CPU figures for A53 boards come from the Pi 3 B+ rate (about 2 ms per handover); for faster machines, from the M2 measurement above. The cost per handover falls as the rate rises (fixed costs such as timers and heartbeats are spread over more events), so the Pi 3 rate is conservative at high rates.

| | 200 handovers/s | 500 | 1000 | 5000 | 10 000 |
|---|---|---|---|---|---|
| CPU time needed | ≈ 0.4 Cortex-A53 core at 1.4 GHz | ≈ 1 A53 core | ≈ 2 A53 cores (*measured*: `hub.s`) | ≈ 1 M2 core (*measured*) | ≈ 1–1.5 M2 cores (*measured*) |
| **Minimum CPU** (*extrapolated*) | 2 × 64-bit Cortex-A53-class cores at ≥ 1 GHz | 4 × A53 at ≥ 1 GHz (Raspberry Pi Zero 2 W, Pi 3), or 2 cores at ≥ 1.8 GHz | 4 × A53 at 1.4 GHz (Pi 3 B+: about half its CPU) | 4 × Cortex-A76 (Raspberry Pi 5), or a recent x86_64 with 2 cores | a recent x86_64 or Apple silicon machine with 4 cores |
| Memory for flwrs (*measured* above) | ≈ 65 MB | ≈ 70 MB | ≈ 80 MB | ≈ 105 MB | ≈ 105 MB |

| Resource | Minimum (*extrapolated*) | Notes |
|---|---|---|
| Architecture | 64-bit: x86_64 or aarch64 | Release builds are 64-bit only; 32-bit ARM has to be built from source and is untested. |
| Memory | **256 MB** with the small-device settings below and scenes that use a handful of plugins; **512 MB** otherwise | flwrs ≈ 65–110 MB (above) + up to 6 MB per node that runs a plugin no other node runs + what the queues may hold (see below) + the OS (about 100–150 MB for a minimal Linux). |
| Disk | about **300 MB** for the server and its plugins, plus free space for queues that spill to disk | The spill and durable queues refuse writes below `[director] spill_min_free_bytes` (1 GiB by default); lower it on small cards. |
| OS | Linux (glibc 2.28+, or any with the static musl build; with the system's CA certificates, usually the package `ca-certificates`, for object stores and other HTTPS), macOS on Apple silicon, Windows 10+ | See [`release/README.md`](../release/README.md) for each build's requirements. |

What raises the cost per handover above these figures: Lua scripts in mappings or in script transforms (`script_transform`: about 4–5 ms per event on the Pi 3 in the [measured runs](../bench/results/pi3/20261205-112828-c67f4f1/report.md)), template rules, large payloads (the 4 KB events of `hub.l` cost about the same as 100 B, but megabyte payloads won't), and durable queues on slow storage. A node that emits more than it receives, such as a split, multiplies the handovers after it.

### Small devices: bounding what a backlog may use

The memory above is what flwrs uses while every consumer keeps up. When one doesn't (a sink whose service is down, a burst), events wait in queues, and the defaults are sized for servers: all in-memory queues together may hold up to **512 MiB** of events (`[hub] max_inflight_bytes`), and one node's queue up to 1024 events or 64 MiB. On a board with 256 MB or 512 MB, a long backlog could use up the memory. To bound it:

```toml
[hub]
max_inflight_bytes = 67108864      # 64 MiB of events in memory, all queues together
max_event_bytes = 1048576          # 1 MiB per event (if your events are small)

[director]
spill_default = true               # backlogs go to disk rather than memory
memory_soft_inflight_bytes = 16777216   # spilling queues keep at most 16 MiB in memory
spill_min_free_bytes = 268435456   # stop spilling when the card has less than 256 MiB free
```

- These limits count the events' bytes; the memory a backlog uses is somewhat higher (each queued event's bookkeeping).
- **Measured** (the setup above, 1000 handovers/s, one debug sink stopped for 30 s): with 16 KB events and the default limits, the backlog grew the server from 39 to 67 MB while the other nodes carried on. With small events it stayed at 39 MB: the stopped sink's queue reached its 1024 events, about 100 KB.
- **Don't make the shared budget smaller than one node's backlog.** `max_inflight_bytes` is shared by every queue: with it cut to 2 MiB in the same test, the stopped sink's backlog took all of it, and every scene slowed to 75 handovers/s (a full budget blocks every producer under the default `when_full: block`). Keep it several times larger than any one node's queue may grow (`runtime.queue.max_bytes`), so a stuck consumer only holds up its own producers.
- With spilling, a backlog costs disk instead: writes to an SD card, which wear it. Without spilling, a full queue blocks its producers (the default `when_full: block`) or drops events by the node's `when_full` policy.
- A node's own limit is `runtime.queue.capacity` / `max_bytes` (1024 events / 64 MiB by default, in its run-time settings). With the 64 MiB budget above, lower `max_bytes` to about 8 MiB on nodes whose consumers may stall (for example a sink talking to a remote service), so one of them can't take the whole budget.
- Fewer plugin processes save the most: about 1–6 MB each, as above.

## The vision source

**Minimum: Raspberry Pi 3 Model B+** (4 × Cortex-A53 at 1.4 GHz, 1 GB): measured.

| Scenario | Frames/s | CPU (plugin, % of one core) | Memory (plugin) | Max temperature |
|---|---:|---:|---:|---:|
| [`cv_source.s`](../bench/scenarios/cv_source/s.toml): MoveNet MultiPose (256 px), every frame | 2.8 | 316 | 91 MB | 74 °C |
| [`cv_source.m`](../bench/scenarios/cv_source/m.toml): pose + tracker + one hand (only when raised) + gesture | 2.8 | 315 | 110 MB | 73 °C |
| [`cv_source.l`](../bench/scenarios/cv_source/l.toml): the full cv-dog graph (pose, tracker, hands, gestures, Lua rule) | 2.9 | 316 | 130 MB | 71 °C |

- The vision source takes about **three of the Pi 3's four cores** at its own frame rate. The full graph runs at the same frame rate as the pose model alone, so the pose model sets the pace on this board.
- On a Pi 3, the hub sharing the machine has about one core left: keep the rest of its scenes **around 200 handovers/s or less** (*extrapolated*: 0.4 core at the measured rate, so half of what's left).
- **Cooling:** the board reached 74 °C under this load. Use a heatsink, and expect a fan to be needed in an enclosure.
- Faster machines raise the frame rate roughly with CPU speed (*extrapolated* until measured). Per-model figures and execution settings are in the [vision source's README](../plugins/cv_source/README.md).

### Several cameras on one machine

One vision source node per camera, each reading a 1280×720 H.264 stream at 15 frames/s over RTSP (decoded in software by the GStreamer helper) and running a small detector (NanoDet, 416 px) on every frame. Measured on the Apple M2 virtual machine above (6 cores, Linux aarch64), a release build, December 2026, with a one-off script; the RTSP test server ran on the same machine (one shared stream, encoded once).

| Cameras | Inference threads per node | Frames/s per camera | CPU (M2 cores) | Memory (PSS) |
|---:|---:|---:|---:|---:|
| 1 | 6 (all cores) | 15 | 0.90 | 128 MB |
| 1 | 1 | 15 | 0.49 | 124 MB |
| 2 | 3 | 15 | 1.51 | 192 MB |
| 4 | 1 | 15 | 2.01 | 341 MB |
| 6 | 1 | 15 | 2.95 | 479 MB |
| 8 | 1 | 15 | 3.95 | 620 MB |
| 10 | 1 | 15–16 | 5.25 | 787 MB |
| 12 | 1 | 12–15 | 5.86 (saturated) | 936 MB |

- Each camera costs about **0.5 M2 core** (decoding and the detector) and **about 75 MB** after the first (about 125 MB). The cost grows linearly: cameras don't slow each other down until the CPU runs out, so batching frames of several cameras through one model would save no CPU.
- **One inference thread per model is the default** for a node that sets no `runtime.threads`, and suits several cameras on a machine. A node given every core (`runtime.threads` = the core count) runs its detector 5 ms faster per frame, but its idle inference threads spin: one camera then used 0.90 cores instead of 0.49.
- On a Raspberry Pi 5 or other board with a hardware decoder (V4L2, or GStreamer's `v4l2sl*` decoders), decoding moves off the CPU. Per-camera figures for such boards are *extrapolated* until measured.

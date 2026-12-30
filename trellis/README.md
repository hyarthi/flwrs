# flwrs-trellis

Developer toolkit for [flwrs](https://github.com/hyarthi/flwrs) plugins, a lightweight server for pluggable workflows (data flows). It works for plugins in any language:

- **`package`** builds a plugin and packages it as a ZIP the server accepts. The ZIP is checked with the server's own rules.
- **`audit`** runs the plugin against a fake hub and checks that it follows the [plugin protocol](https://github.com/hyarthi/flwrs/blob/main/docs/protocol.md) (version 2).
- **`test`** runs behavioural end-to-end tests: send events, trigger sources, and check ACKs, NACKs and outputs, through redeliveries, disconnects and restarts.
- **`bench`** measures the plugin's throughput, latency, startup time, CPU and memory.
- **`suite`** benchmarks a flwrs server and its plugins on a machine (a Raspberry Pi, a server), with the load generated and timed on another one, from versioned scenario files.

> **Status:** 0.1.0 released, with the first official flwrs release. 0.0.1 was the protocol audit alone (then the `flwrs-trellis <package>` command); 0.0.2 adds `package`, `test` and `bench`, and the audit is now `flwrs-trellis audit <package>` (in Rust, `Audit::new(target).run()` instead of `run(&target, &[])`). 0.0.3 reads manifest version 2 packages and runs plugins as the server now does: in a node folder (a link to each of the package's top-level entries, and `config/` with the files the server delivers), with launch args delivered as arguments, environment variables or files, the node's own payload schemas, and uploaded files (`[uploads]`, `uploads` in test files, `--upload`, `Target::with_upload`). It needs `flwrs-plugin` 0.0.6. 0.0.4 fixes two bugs: `package` now includes the files the launch-args schema names (a code field's `definitions`), and `test` no longer matches a new connection's events with the previous connection's answers and outputs (after a `disconnect` or `restart` step). It needs `flwrs-plugin` 0.0.7. 0.0.5 adds `configure` and configurator tests (`*.configure.toml`; `Target::with_configurator_executable`, `Target::configure`, and `with_launch_args` running the configurator as the server does), quoted keys in output paths (`paths["/a/{b}"].x`), packaging a configurator binary, and paced open and step loops (a thread instead of tokio's timer, which woke about 1 ms late; the harness's own lateness is reported apart as `pacing_us`). It needs `flwrs-plugin` 0.0.8. 0.0.6 reads manifests with `threads` and `x-flwrs-listen`, and doesn't repeat a flavor in the package's file name when the plugin's id already ends with it (`http-source-edge-0.0.1-<platform>.zip`). It needs `flwrs-plugin` 0.0.9. 0.0.7 packages the files the launch-args schema names as `x-flwrs-template` (templates an editor fills an empty field with). It needs `flwrs-plugin` 0.0.10. 0.0.8 adds the `live-feed` audit case, configurator pre-flight tests (`mode = "preflight"` in `*.configure.toml`) and packages with the newer launch-args annotations (`x-flwrs-graph` catalogs among the packaged files). It needs `flwrs-plugin` 0.0.11. 0.0.9 adds nothing new: its locks are `parking_lot`'s, and the audit's waits are simpler timeouts (same limits, same messages). It needs `flwrs-plugin` 0.0.12. 0.0.10 adds `suite`, a benchmark suite for the flwrs server and its plugins on a target machine (scenarios as versioned files, an embedded load generator timing events end to end on one clock, per-process resource sampling on the target, Markdown reports and run comparisons). It needs `flwrs-plugin` 0.0.12. 0.0.11 adds the `event-log` audit case (a plugin offering `EVENT_LOG` answers pages, refuses bad queries and follows until cancelled), and packages a Rust crate's remote plugin definition into its cargo target folder's `plugins/`, like its builds. It needs `flwrs-plugin` 0.0.13. 0.0.12 adds the `follows-redirect`, `credit-bytes`, `reservations` and `state` audit cases (a fake hub that grants reservations and keeps a node's state on the server as the server does), packages with several targets (`[[targets]]` in `trellis.toml`, `--targets` / `--all-targets`: manifest version 3, a folder per target), `merge` (packages of one version with different targets into one) and `retarget` (a single-platform package into a single-target one, for `merge`), and a manifest's probes built and packed. It needs `flwrs-plugin` 0.0.14. 0.0.13 adds the `slots` audit case (a plugin offering `SLOTS` answers a release of claimed slots with `SLOT_RELEASED`), and stops the plugin at the end of a test file as the server does (`SHUTDOWN`, then 5 s to exit before it's killed), so it can clean up after itself. It needs `flwrs-plugin` 0.0.15. 0.0.14 adds the `blob-ref` audit case and blobs (`BLOB_REF`) in the fake hub: blob requests answered, blob events read back, and BLOB_REF values in payload files written by their contents. 0.0.15 adds the `tracing` audit case (a plugin offering `TRACING` sends valid spans, in the trace of the event they're about, and none while the hub hasn't enabled it), and `trace = true` with `expect_spans` in test files. It needs `flwrs-plugin` 0.0.16. 0.1.0 keeps every program's executable permission in packages built on Windows; until then `retarget` and `merge` could miss it, and helper programs beside the executable lost it on Linux and macOS. It needs `flwrs-plugin` 0.1.0. It speaks plugin protocol version 2.

## Install

```sh
cargo install flwrs-trellis --locked
flwrs-trellis --help
```

In a Rust plugin crate, you can use it as a dev-dependency instead, pinned by your `Cargo.lock` (see [As a library](#as-a-library)).

## `package`

```sh
flwrs-trellis package path/to/plugin                      # → <cargo target dir>/plugins/<id>-<version>-<platform>.zip
flwrs-trellis package path/to/plugin --target aarch64-unknown-linux-gnu   # cross-build (e.g. a Raspberry Pi)
flwrs-trellis package path/to/plugin --flavor edge --debug --out dist/
```

How the plugin is built depends on what its folder contains:

- **A Rust crate** (`Cargo.toml`): `cargo build` (release unless `--debug`). The crate's version must equal `manifest.json`'s, and the manifest's `platforms` becomes the build's platform. For a Windows target the executables are packed with `.exe` (in the ZIP and the packed manifest) when the manifest's paths have no extension. Other programs the manifest names are binaries of the crate named as their files: the configurator, and a probe (manifest version 3 `probes`) that isn't a file in the folder; a flavor's `binaries` go beside the executable.
- **A `[build]` section in `trellis.toml`**: its command runs, and its `executable` goes into the package. The command gets `TRELLIS_PROFILE`, `TRELLIS_FLAVOR` and `TRELLIS_TARGET` in its environment.
- **Neither**: the manifest's executable goes in as it is, e.g. a script.
- **A remote plugin definition** (`"launch": "remote"` in the manifest: a plugin that runs elsewhere, which the server only describes): nothing is built. The package holds the manifest and its files, without an executable or a platform (`<id>-<version>.zip`), and the server takes it like any package. It goes where the folder's builds go: `<cargo target dir>/plugins/` in a Rust crate (without `[build]`), `dist/` otherwise.

### Several targets in one package

A plugin built per platform (Rust, Go, C, …) can ship one package with a program per target (manifest version 3): the server runs the first target whose `requires` its machine meets. List the targets in `trellis.toml` as `[[targets]]`, in order of preference, and build some or all of them:

```sh
flwrs-trellis package path/to/plugin --all-targets                 # → <id>-<version>-multi.zip
flwrs-trellis package path/to/plugin --targets linux-gnu           # → <id>-<version>-linux-gnu.zip
flwrs-trellis merge a-linux-gnu.zip a-linux-musl.zip [--order linux-gnu,linux-musl] [--out dist/]
flwrs-trellis retarget a-0.1.0-linux-x86_64.zip --key linux-gnu [--requires '{"libc":{"name":"glibc","min":"2.28"}}'] [--out dir/]
```

Each target is built on its own (a Rust crate with `--target <triple>` and its features; a `[build]` command with `TRELLIS_TARGET` and `TRELLIS_TARGET_KEY` set, its `executable` the target's) and packed into `targets/<key>/`; the files every target shares stay at the root. The packed manifest becomes version 3: `platforms` goes, `targets` lists each target's `key`, `dir` and `requires` (its `os` and `arch` filled in from the triple when not given), and its own `executable` / `configurator` where those differ from the manifest's (a Windows build's `.exe`). `merge` puts per-target packages of one version together (e.g. built on different machines): they must be the same apart from their targets (the manifest without `targets`, and every file outside the targets' folders), and a target found in several must be identical in each. Merging every target's package gives the same bytes as building them all at once. A server does the same when a package of the installed version brings other targets ([plugin spec](../docs/plugin-spec.md#21-targets-a-build-per-machine)), so per-target packages can also be uploaded one after another.

A manifest that already names its `targets` (programs built by other tools, in their folders) is packed as it is: nothing is built.

`retarget` turns a package built for one platform (`package --target <triple>`: manifest `platforms` with one entry) into a single-target package that `merge` takes: its programs (the executable, the configurator, and any other executable file but probes) move into `targets/<key>/`, the rest stays at the root, and the target requires the platform's `os` and `arch` plus what `--requires` adds. The manifest's program names lose a `.exe`, which a Windows target then names itself, so Windows builds merge with the others. That's how to make one package for a cluster of mixed machines from flwrs' own per-platform releases.

The package holds the manifest, the executable (mode 0755), the files the manifest references, the files its launch-args schema names (a code field's `definitions`, a field's `x-flwrs-template`, a graph setting's catalog), and the `[package] include` patterns. It's reproducible: the same input gives the same bytes.

## `audit`

```sh
flwrs-trellis audit path/to/package.zip             # every case
flwrs-trellis audit path/to/plugin --list           # the cases
flwrs-trellis audit path/to/plugin --case handshake -- --extra plugin-arg
```

The argument is a package ZIP or a plugin folder. A folder that needs a build is packaged first, so the run uses what would ship. Each case starts the plugin afresh with the usual bootstrap arguments (`--id`, `--host`, `--port`, `--log-level`, and the token in `FLWRS_TOKEN`), as the server would:

- **Working directory:** a temporary node folder with a link to each top-level entry of the package, so relative paths to the package's files work.
- **Launch args** (`--launch-args <file>` or `[audit] launch_args`): checked against the manifest's schema and delivered as the manifest says: command-line arguments, environment variables, or files in the node folder's `config/` (manifest version 2). A plugin that takes its payload schemas from its launch args (manifest version 2) is held to the schemas in them.
- **Uploaded files** that the launch args name (`"source": "upload"`): from `[uploads]` in `trellis.toml` or `--upload NAME=PATH`, linked into `config/`.

The cases:

| Case | Checks |
|---|---|
| `handshake` | `Initialize` first, with the right id, token, type, version, protocol range and schemas |
| `waits-for-acceptance` | no data, acks or pings before `InitializeResponse` |
| `answers-ping` | `PING` is answered with `PONG` and the same nonce |
| `data-events` | events flow by the rules: seq numbers, credit, acks, `input_seq` |
| `shuts-down` | `SHUTDOWN` is answered with `EXIT`, then the process exits |
| `stops-when-rejected` | `SHUTDOWN` instead of `InitializeResponse`: exits, no reconnect |
| `reconnects` | after a dropped connection: reconnects with the same `Initialize` |
| `closes-on-violation` | a frame with an unknown framing version closes the connection |
| `credit-bytes` | a plugin offering `CREDIT_BYTES` keeps a byte balance: no event while it's 0 or less, one event may overdraw a positive balance, then nothing until more bytes come (passes for plugins without it; the fake hub enables it only in this case) |
| `follows-redirect` | a plugin offering `REDIRECT` that's redirected skips a named hub that doesn't answer, connects to the next with the same `Initialize`, and comes back to its own hub once that connection is lost and no named hub answers (passes for plugins without it: the capability is optional, a cluster proxies their connections) |
| `live-feed` | a plugin offering `LIVE_FEED` sends none while the hub hasn't enabled it |
| `reservations` | a plugin offering `RESERVATIONS` sends no `RESERVE` / `RELEASE` while the hub hasn't enabled it. In every other case, test and benchmark the fake hub enables it and grants every request |
| `event-log` | a plugin offering `EVENT_LOG` answers pages in order with `done`, refuses bad queries with an error, and follows until cancelled (passes for plugins without it) |
| `blob-ref` | a consumer offering `BLOB_REF` gets an event sent as a blob, reads it through the hub (`BLOB_READ`) and answers it: an `ACK`, or a `NACK` only once it has read it (passes for plugins without it, and for sources). In every other case, test and benchmark the fake hub enables `BLOB_REF` when offered, answers blob requests from blobs it keeps in memory, and reads a plugin's blob events back into ordinary ones |
| `tracing` | with `TRACING`: spans are valid and in the trace of the event they're about; none while the hub hasn't enabled it. A plugin without it takes a traced event like any other. |

### Remote plugins

A plugin that runs elsewhere (a remote plugin definition, or any plugin checked as a remote node) isn't started by trellis. `[remote]` in `trellis.toml` says how it's made to connect, and where its configurator endpoint is ([plugin spec §4.1](../docs/plugin-spec.md#41-configuring-a-remote-node)):

```toml
[remote]
start = ["ssh", "edge-1", "systemctl start my-plugin@${hub_host}:${hub_port}"]   # starts it, or makes it connect
stop = ["ssh", "edge-1", "systemctl stop my-plugin@${hub_host}:${hub_port}"]     # optional: after each case, before a restart
host = "0.0.0.0"          # where trellis's hub listens (default 127.0.0.1)
port = 7401               # its port (default: a free one)
advertise = "10.0.0.5"    # the hub address the plugin is given (default: host; loopback for 0.0.0.0)
id = "edge-1-sensor"      # the instance id it declares (its remote_id), if fixed
token = "${env:EDGE_TOKEN}"  # its pre-shared token, if fixed (default: a fresh one per start)

[remote.configurator]
url = "https://edge-1:9443/configure"
auth = { type = "bearer", token = "${env:CONFIG_TOKEN}" }   # or basic (username, password), or mtls (cert, key: PEM files)
ca = "certs/edge-ca.pem"  # default: the bundled Mozilla roots
send_secrets = false
```

- `start` and `stop` get `${hub_host}`, `${hub_port}`, `${id}`, `${token}` and `${log_level}`, and the token in `FLWRS_TOKEN`. `start` may keep running (a wrapper running the plugin, stopped when the case ends) or exit once the plugin is on its way. `${env:NAME}` anywhere in the section is an environment variable, to keep secrets out of the file.
- Its **launch args** aren't delivered (the server never delivers a remote node's): they only set the node's own payload schemas, and are checked only for those.
- Its **configurator** runs at the endpoint, called as the server calls it: the request with `config/`'s files inline, the answer checked like a local configurator's, returned files downloaded with the same credentials. `configure`, `*.configure.toml` files and `--launch-args` all go through it.
- The process can't be watched from here, so `shuts-down` checks that the connection closes after `EXIT`, and `stops-when-rejected` that it closes and doesn't come back. `restart` steps in test files run `stop`, then `start`. Bench reports the start command's CPU and memory, not the plugin's (with a warning).
- `--executable <program>` runs a local stand-in instead (with the bootstrap arguments, in an empty folder; `[remote] start` doesn't apply). In a definition's folder without `[remote] start`, a `[build]` section or a `Cargo.toml` builds one for the checks (it isn't packaged).

In Rust: `Target::with_remote(RemoteLaunch { … })`.

A source that only emits when something outside happens (an HTTP request, an MQTT message) needs a **stimulus**, otherwise `data-events` is skipped. Set one in `trellis.toml` (`[audit] stimulus`) or, in Rust, pass one to `Audit::stimulus`. It fires once the plugin has taken its acceptance (it answered a `PING` sent after it), so a server that refuses requests until then doesn't lose the one it gets.

The exit status is 1 if a case fails, so it fits in CI.

## `test`

```sh
flwrs-trellis test path/to/plugin                              # trellis.toml [test] files, else tests/*.test.toml
flwrs-trellis test path/to/plugin tests/upper.test.toml --var mock=8081
flwrs-trellis test path/to/package.zip                         # no test files: a smoke test
flwrs-trellis test path/to/plugin --update                     # write actual outputs as the expected ones
flwrs-trellis test path/to/plugin --format junit > report.xml
```

A test file is TOML. Payloads live in JSON files next to it, as plain JSON shaped by the plugin's schema (`{"text": "hi", "n": 3}`):

```toml
name = "uppercases the text"
launch_args = "node.json"            # the node's launch_args (JSON), optional
uploads = { "model.onnx" = "model.onnx" }   # files uploaded to the node (on top of [uploads]), optional

[[steps]]
send = "payloads/hello.json"
expect_ack = "ack"
expect_outputs = [{ payload = "expected/hello.json" }]

[[steps]]
send = "payloads/hello.json"
expect_outputs = [{ path = "text", eq = "HELLO" }, { count = 1 }]

[[steps]]
send = "payloads/bad.json"
expect_ack = { nack = { retryable = false } }

[[steps]]
redeliver = 1                        # step 1's event again: same event id, attempt + 1
expect_outputs = [{ same_as_step = 1 }]

[[steps]]
restart = true                       # kill the plugin and start it again

[[steps]]
stimulus = ["curl", "-s", "-d", "{}", "http://127.0.0.1:${port}/in"]   # sources
expect_outputs = [{ match = "subset", payload = "expected/in.json" }]
```

- **Actions**, one per step:
  - `send`: send a payload file (sinks, transforms).
  - `redeliver = N`: send step N's event again.
  - `stimulus`: a command, or `true` for the stimulus given in code.
  - `wait_ms`: wait.
  - `grant = N`: give N credits.
  - `disconnect`: drop the connection and wait for the plugin to reconnect.
  - `restart`: kill the plugin and start it again.
  - `fence = N`: as after a takeover in a cluster: connections are accepted with ownership epoch N from now on (`InitializeResponse.fence`; 0 at first), and the current one is dropped, so the plugin reconnects with it. For plugins fencing a store of their own.
- A node whose manifest `state` (and settings) keep its state on the server gets `STATE` from the fake hub, answered from memory and kept across restarts within a test.
- When the file's steps are done, the plugin is stopped as the server stops it: `SHUTDOWN`, then 5 s to exit before it's killed, so it can clean up after itself (leave its consumer groups, close its files).
- **`expect_ack`**: `"ack"`, `{ nack = {} }`, `{ nack = { retryable = … } }`, `"none"` or `"any"`.
- **`expect_spans`** (with `trace = true` for the file): the names of spans the plugin sends for the step, e.g. `["handle", "POST"]`; others may come too. With `trace`, every event sent belongs to a recorded trace (`4bf92f3577b34da6a3ce929d0e0e4736`, the seq as its delivery's span id), and a source is told to record all of its own. For plugins with `TRACING`.
- **`expect_outputs`**:
  - Positional items: the first item checks the first output, and so on.
    - `payload`: compare with a file, `match = "exact"` (the default) or `"subset"`.
    - `path` with `eq`, `ne`, `gt`, `ge`, `lt`, `le`, `contains` or `exists`: check a value inside the output. Paths are dot paths: `a.b`, `items[0]`, and quoted keys for unusual names, `paths["/devices/{id}"].post.body.temp`.
  - `count`: how many outputs came.
  - `same_as_step = N`: the outputs equal step N's.
  - Without `count`, the number of positional items is the number of outputs expected.
  - Outputs are always checked against the out schema.
- **Settings** for the whole file: `args`, `env`, `setup` / `teardown` commands, `initial_credit`, `return_credit` and `within_ms` (how long a step waits).
- **Variables**: `${port}` is a free port for the run (also in `TRELLIS_PORT`). `${name}` comes from `--var name=value` or `Tester::var`. Both are replaced in payload files, launch args, args and commands.
- **Payload files**: a file named `*.pb.json` holds proto3 JSON of a `PluginPayload` instead of plain JSON. In plain JSON, DATETIME values are RFC 3339 strings, and BYTES are a UTF-8 string or an array of numbers. A BLOB_REF value is written by its contents, `{"blob_text": "…"}` or `{"blob_bytes": [0, 255]}`: the fake hub stores it as a blob before sending, and an output's blobs are read back into that form before they're compared (or written as snapshots), so a file never names a blob by its id.

## `configure`

For plugins with a **configurator** (manifest `configurator`: a program that sets some of a node's settings from its others; see the plugin specification). `configure` runs it the way the server does, on `--launch-args` (and `--upload` files), and prints its result:

```sh
flwrs-trellis configure path/to/plugin --launch-args node.json
```

`with_launch_args` (and so `test`, `audit` and `bench`) run the configurator too, so the plugin gets what it would get on the server. Values the launch args give for configured fields are refused, as the server refuses them.

Configurator tests are `*.configure.toml` files, run by `test` next to the behavioural ones:

```toml
# tests/devices.configure.toml
name = "derives the out schema"
launch_args = "devices.json"                 # the node's settings (configured fields left out)
uploads = { "api.yaml" = "api.yaml" }        # optional
expect = "ok"                                # or "error"
values = "expected/devices.values.json"      # optional: the configured values, exactly (--update writes them)
warnings_contain = ["webhooks"]              # optional
# errors_contain = ["oneOf"]                 # with expect = "error"
```

A plugin whose manifest declares `configurator.preflight` also answers "can this node run on this machine right now?". `mode = "preflight"` tests that answer (the configurator first runs for its fields, as on the server):

```toml
# tests/no-camera.configure.toml
mode = "preflight"
launch_args = "devices.json"
expect = "error"                             # "ok": no problems at all
problems_contain = ["no camera"]             # optional
retryable = true                             # optional: every problem is retryable (false: at least one is permanent)

[[releasing]]                                # optional: running nodes this change stops first
node_id = "old-camera"
launch_args = { device = "/dev/video0" }

[[machines]]                                 # optional: what a configurator declaring `machines` is told (default: this machine)
instance = "flwrs-1"
capabilities = { os = "linux", arch = "aarch64", cores = 4 }
```

In Rust, `Target::with_configurator_executable(env!("CARGO_BIN_EXE_<name>-config"))` runs the configurator cargo built, `Target::configure(&args)` runs it alone, and `Target::preflight(&args)` runs its pre-flight check (`Target::preflight_releasing` also passes `releasing`); `Target::with_machines` sets what a configurator declaring `machines` is told.

## `bench`

```sh
flwrs-trellis bench path/to/plugin                          # trellis.toml [bench] files, else benches/*.bench.toml, else a default closed loop
flwrs-trellis bench path/to/plugin --format json > base.json
flwrs-trellis bench path/to/plugin --baseline base.json --max-regression 10
```

```toml
name = "small events"
payloads = ["payloads/small.json"]     # cycled; default: a sample from the in schema
warmup_ms = 1000
duration_ms = 5000
repetitions = 3

[load]
model = "closed"      # closed: keep in_flight events in flight; open: a fixed rate; step: rising rates until a limit
in_flight = 64
# rate = 1000
# start_rate = 100, step_rate = 100, step_ms = 2000, max_rate = 100000, max_p99_ms = 50
```

**What it measures:**
- **Latency.** For sinks and transforms: from sending an event to the plugin's ACK or NACK, so the plugin needs the ACKS capability. In open and step loops a thread paces the sends (an OS sleep: tokio's timer would wake about a millisecond late). When the sender slept until an event's time, latency counts from when it woke, so the harness's own timer isn't charged to the plugin (it's reported apart, as `pacing_us`: "harness late"). When the sender was already behind because the plugin's window was full, latency counts from when the event was meant to go out, so a stalled plugin can't hide its delays. For sources: events per second against a credit window, and with a stimulus, latency from stimulus to event.
- **Startup**: from launch until the plugin is ready.
- **Resources**: CPU and memory of the plugin's process tree, sampled every 100 ms.

Each run starts with a **calibration** against a no-op peer, which shows the fake hub's own ceiling. Results are reported per repetition and as medians with their spread. The report warns about conditions that make numbers unreliable, such as a debug build or a CPU frequency governor that isn't set to `performance`. `--baseline` compares against earlier JSON results and exits 1 on a regression. Shared CI runners are noisy, so use it to catch large regressions.

This benchmarks the plugin alone. The server's own costs (queues, mappings, other plugins) aren't included: that's what `suite` measures.

## `suite`

The benchmark suite: a flwrs server and its plugins measured on a machine (the *target*: a Raspberry Pi, a laptop, a server), with the load generated and timed on this one. Scenarios are TOML files with versions, so runs on different machines compare like for like. flwrs' own suite, with its scenarios and results, is the repo's [`bench/`](https://github.com/hyarthi/flwrs/tree/main/bench) folder; its README documents the scenario format.

```sh
flwrs-trellis suite build  --target pi3 --flwrs path/to/flwrs   # a kit: the server and plugin packages for the target's platform
flwrs-trellis suite deploy --target pi3                         # copied over ssh, plugins installed
flwrs-trellis suite run    --target pi3 'hub.*' ws_sink.m       # every scenario, or ids and globs
flwrs-trellis suite report results/pi3/<run> [results/<other>/<run>]
flwrs-trellis suite list
```

`--dir` names the suite folder (default `bench`): `scenarios/<family>/<tier>.toml`, `targets/<name>.toml` (the machines: platform, addresses, ssh, an optional `cpu_governor`), `results/`, and the git-ignored `.build/` and `.state/`. A kit is `bin/flwrs-app` and `packages/*.zip` in `.build/<platform>/`: `build` makes one from a flwrs checkout (natively, or in a `linux/arm64` container with Podman or Docker on an Apple Silicon Mac), and one put together by hand (a released server, packages from `package`) works the same.

Each scenario runs on a freshly started server: the scene is created through the REST API, then phases: idle, a closed loop (most events/s), open loops at fixed rates (latency at a load), or a steady phase for sources that make their own events. Every event carries its id and send time and comes back to the load generator through a sink, so latency is end to end on one clock. A sampler on the target (Python 3, standard library) records CPU and memory per process, and the machine's CPU, memory, disk, network, temperature and throttling. Results: `run.json` (the machine, build and suite), `scenarios/<id>.json`, `summary.csv`; `report` prints Markdown tables and compares two runs. `run` refuses a debug build of trellis: its load generator would be the bottleneck.

## `trellis.toml`

Optional settings for the plugin's developer, kept next to `manifest.json`:

```toml
[build]                          # not needed for a Rust crate
command = ["./build.sh"]
executable = "dist/plugin.py"

[package]
include = ["models/**"]
exclude = ["**/__pycache__/**"]

[flavors.edge]                   # flwrs-trellis package --flavor edge
features = []
no_default_features = true
manifest = "manifest.edge.json"
binaries = []                    # Rust crates: more of its binaries, built and packed beside the executable

[[targets]]                      # flwrs-trellis package --targets <key>,… / --all-targets (in order of preference)
key = "linux-gnu"
triple = "x86_64-unknown-linux-gnu"   # cargo --target; a [build] command gets TRELLIS_TARGET (+ TRELLIS_TARGET_KEY)
requires = { libc = { name = "glibc", min = "2.28" } }   # os / arch from the triple
features = []                    # added to the flavor's; no_default_features = false
executable = "dist/linux-gnu/plugin"   # with [build]: what it built for this target

[uploads]                        # files uploaded to the node, for "source": "upload" launch args
"model.onnx" = "tests/model.onnx"

[audit]
launch_args = "tests/node.json"
args = []
stimulus = ["curl", "-s", "-d", "{}", "http://127.0.0.1:${port}/in"]

[test]
files = ["tests/*.test.toml"]

[bench]
files = ["benches/*.bench.toml"]
```

## As a library

Everything above is available as a library, for example in a Rust plugin's own integration tests, with trellis as a dev-dependency:

```toml
[dev-dependencies]
flwrs-trellis = "0.1.0"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

```rust,ignore
// tests/trellis.rs
use flwrs_trellis::{Audit, Outcome, StimulusCtx, Target, Tester};
use std::path::Path;

fn target() -> Target {
    Target::from_package(Path::new(env!("CARGO_MANIFEST_DIR")))
        .unwrap()
        .with_executable(env!("CARGO_BIN_EXE_my-plugin")) // the binary cargo built for this test
}

#[tokio::test]
async fn follows_the_protocol() {
    let results = Audit::new(target()).run().await;
    assert!(results.iter().all(|r| r.outcome == Outcome::Pass), "{}", flwrs_trellis::report(&results));
}

#[tokio::test]
async fn behaves() {
    let mut tester = Tester::new(target())
        .var("mock", "8081")
        // Sources: a stimulus is any async closure; returning an id lets `correlate` find its event.
        .stimulus(|ctx: StimulusCtx| async move { trigger(ctx.url("/in")).await.map(|_| None) });
    let result = tester.run_file(Path::new("tests/basic.test.toml")).await;
    assert_eq!(result.outcome, Outcome::Pass, "{}", flwrs_trellis::testing::report(&[result.clone()]));
}
```

To get the command at the version your lockfile pins, without a global install, add a one-line example and an alias:

```rust,ignore
// examples/trellis.rs
fn main() -> std::process::ExitCode { flwrs_trellis::cli::main() }
```

```toml
# .cargo/config.toml
[alias]
trellis = "run --quiet --example trellis --"
```

Then `cargo trellis package .`, `cargo trellis bench .` and so on work in that repo.

## License

Apache-2.0

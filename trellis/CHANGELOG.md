# Changelog

What changed in each version of `flwrs-trellis`. From 0.1.0 on, minor and patch versions keep existing plugins working.

## 0.1.0

Keeps every program's executable permission in packages built on Windows; until then `retarget` and `merge` could miss it, and helper programs beside the executable lost it on Linux and macOS. A stimulus fires only once the plugin has taken its acceptance (it answers a `PING` sent after it), in audits, tests and benchmarks, so a server that refuses requests until then doesn't lose the one it gets. It needs `flwrs-plugin` 0.1.0. It speaks plugin protocol version 2.

## 0.0.15

Adds the `tracing` audit case (a plugin offering `TRACING` sends valid spans, in the trace of the event they're about, and none while the hub hasn't enabled it), and `trace = true` with `expect_spans` in test files. It needs `flwrs-plugin` 0.0.16.

## 0.0.14

Adds the `blob-ref` audit case and blobs (`BLOB_REF`) in the fake hub: blob requests answered, blob events read back, and BLOB_REF values in payload files written by their contents.

## 0.0.13

Adds the `slots` audit case (a plugin offering `SLOTS` answers a release of claimed slots with `SLOT_RELEASED`), and stops the plugin at the end of a test file as the server does (`SHUTDOWN`, then 5 s to exit before it's killed), so it can clean up after itself. It needs `flwrs-plugin` 0.0.15.

## 0.0.12

Adds the `follows-redirect`, `credit-bytes`, `reservations` and `state` audit cases (a fake hub that grants reservations and keeps a node's state on the server as the server does), packages with several targets (`[[targets]]` in `trellis.toml`, `--targets` / `--all-targets`: manifest version 3, a folder per target), `merge` (packages of one version with different targets into one) and `retarget` (a single-platform package into a single-target one, for `merge`), and a manifest's probes built and packed. It needs `flwrs-plugin` 0.0.14.

## 0.0.11

Adds the `event-log` audit case (a plugin offering `EVENT_LOG` answers pages, refuses bad queries and follows until cancelled), and packages a Rust crate's remote plugin definition into its cargo target folder's `plugins/`, like its builds. It needs `flwrs-plugin` 0.0.13.

## 0.0.10

Adds `suite`, a benchmark suite for the flwrs server and its plugins on a target machine (scenarios as versioned files, an embedded load generator timing events end to end on one clock, per-process resource sampling on the target, Markdown reports and run comparisons). It needs `flwrs-plugin` 0.0.12.

## 0.0.9

Adds nothing new: its locks are `parking_lot`'s, and the audit's waits are simpler timeouts (same limits, same messages). It needs `flwrs-plugin` 0.0.12.

## 0.0.8

Adds the `live-feed` audit case, configurator pre-flight tests (`mode = "preflight"` in `*.configure.toml`) and packages with the newer launch-args annotations (`x-flwrs-graph` catalogs among the packaged files). It needs `flwrs-plugin` 0.0.11.

## 0.0.7

Packages the files the launch-args schema names as `x-flwrs-template` (templates an editor fills an empty field with). It needs `flwrs-plugin` 0.0.10.

## 0.0.6

Reads manifests with `threads` and `x-flwrs-listen`, and doesn't repeat a flavor in the package's file name when the plugin's id already ends with it (`http-source-edge-0.0.1-<platform>.zip`). It needs `flwrs-plugin` 0.0.9.

## 0.0.5

Adds `configure` and configurator tests (`*.configure.toml`; `Target::with_configurator_executable`, `Target::configure`, and `with_launch_args` running the configurator as the server does), quoted keys in output paths (`paths["/a/{b}"].x`), packaging a configurator binary, and paced open and step loops (a thread instead of tokio's timer, which woke about 1 ms late; the harness's own lateness is reported apart as `pacing_us`). It needs `flwrs-plugin` 0.0.8.

## 0.0.4

Fixes two bugs: `package` now includes the files the launch-args schema names (a code field's `definitions`), and `test` no longer matches a new connection's events with the previous connection's answers and outputs (after a `disconnect` or `restart` step). It needs `flwrs-plugin` 0.0.7.

## 0.0.3

Reads manifest version 2 packages and runs plugins as the server now does: in a node folder (a link to each of the package's top-level entries, and `config/` with the files the server delivers), with launch args delivered as arguments, environment variables or files, the node's own payload schemas, and uploaded files (`[uploads]`, `uploads` in test files, `--upload`, `Target::with_upload`). It needs `flwrs-plugin` 0.0.6.

## 0.0.2

Adds `package`, `test` and `bench`, and the audit is now `flwrs-trellis audit <package>` (in Rust, `Audit::new(target).run()` instead of `run(&target, &[])`).

## 0.0.1

Was the protocol audit alone (then the `flwrs-trellis <package>` command).

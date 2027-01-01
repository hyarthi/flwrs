# Contributing to flwrs

Thank you for wanting to help. Bug reports, ideas, documentation, plugins and fixes are all welcome, and none is too small.

- [Asking and reporting](#asking-and-reporting)
- [Suggesting a change](#suggesting-a-change)
- [Setting up](#setting-up)
- [Checks and tests](#checks-and-tests)
- [Pull requests](#pull-requests)
- [What to keep in mind](#what-to-keep-in-mind)
- [Working with AI agents](#working-with-ai-agents)
- [Repository layout](#repository-layout)

Everyone taking part is expected to follow the [code of conduct](CODE_OF_CONDUCT.md).

## Asking and reporting

- **Questions and ideas:** [Discussions](https://github.com/hyarthi/flwrs/discussions), where others can find the answer later, or [Discord](https://discord.gg/ZfpreDMgAn) for a chat.
- **Bugs:** an [issue](https://github.com/hyarthi/flwrs/issues/new/choose), with the version, the system it runs on, and what's in the log. An exported scene helps a lot (secrets are left out unless you ask for them).
- **Security problems:** please don't open an issue. [SECURITY.md](SECURITY.md) says how to report them privately.

## Suggesting a change

Small fixes can go straight into a pull request. For anything larger (a new plugin, a feature, a change to the protocol, a new dependency), please open an issue or a discussion first, so nobody works on something that then doesn't fit. The [roadmap](docs/roadmap.md) lists what's planned.

**Plugins don't need to live here.** Any language, any repository, any license: a plugin is a package that follows the [protocol](docs/protocol.md). [Writing a plugin](docs/writing-a-plugin.md) shows how. A plugin belongs in this repository when most users could need it and we can test it.

## Setting up

You need Rust, a C compiler and Node.js: see [Building](docs/building.md).

```sh
git clone https://github.com/hyarthi/flwrs.git && cd flwrs
cargo dev                                  # the server, on http://127.0.0.1:8080, data in ./.data/
cargo trellis package plugins/ticker       # a plugin, → target/plugins/
```

For the web UI, `npm run dev` in `app/web/` serves it with hot reload in front of the running server.

## Checks and tests

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run --workspace --exclude flwrs-e2e    # needs cargo-nextest
cargo nextest run -p flwrs-e2e                       # end to end, a few minutes
python3 ci/docs.py check                             # links in the documentation
```

`cargo nextest` is a faster test runner (`cargo install cargo-nextest --locked`); `cargo test --workspace` works too. For one change, the tests of the crates it touches are enough. CI runs the rest.

Tests that need a database or broker are skipped without one. To run them, start throwaway containers with Docker or Podman:

```sh
ci/services.sh up postgres nats
eval "$(ci/services.sh env postgres nats)"
```

Server features are cargo features, and the server must build without each of them. After touching something behind a feature, `ci/features.sh server` (or `libraries`, `kit`, `plugins`) checks them all.

## Pull requests

- **One topic each**, with a short description of what changes for users and why.
- **Tests** for what you add or fix. A bug fix comes with a test that failed before it.
- **Documentation** in the same pull request, when behaviour or a setting changes.
- **CI** must pass. Pull requests run a quick part of the tests, `main` runs all of them.

Contributions are accepted under the project's [Apache 2.0 license](LICENSE) (its section 5).

## What to keep in mind

- **Compatibility.** Since 0.1.0, people rely on the REST API, config files, scene files, the plugin protocol and packages, the crates' APIs, and the Helm charts' values. Extend them, don't break them.
- **The protocol is for every language.** What a plugin must do is written in [docs/protocol.md](docs/protocol.md), not only in the Rust SDK.
- **Small machines count.** The same code runs on a Raspberry Pi. Memory, disk writes and new dependencies are weighed.
- **Every platform counts.** Linux, macOS, Windows and the BSDs. Code for one system goes behind `cfg`, with a fallback.
- **`unsafe` is off** across the workspace, apart from a few platform files.

## Working with AI agents

Using one is fine. [AGENTS.md](AGENTS.md) has their instructions, along with a file-by-file map of the repository, which people may find useful too. You're responsible for what you submit: read it, understand it and test it before opening a pull request.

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
| `bench/` | — | The benchmark suite's scenarios, machines and results. |
| `docs/` | — | Specifications for plugin authors: the [plugin protocol](docs/protocol.md) and the [plugin specification](docs/plugin-spec.md) (packages, manifests, launching); the server's [configuration reference](docs/configuration.md) and [sample configs](docs/config-examples/); scenes kept as data in a repository: [managed scenes](docs/managed-scenes.md). |
| `release/` | — | Release builds: every flavour and platform, the container images. |
| `deploy/` | — | Deployment examples: [Kubernetes](deploy/kubernetes/) (a three-instance cluster) and [systemd](deploy/systemd/). |
| `ideas/` | — | Design notes for possible future work. |

See [AGENTS.md](AGENTS.md) for a file-by-file map.

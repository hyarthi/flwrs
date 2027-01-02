# Release builds

How the release artefacts are built: the server and its plugins (*core*), and the CV source on its own (it carries ONNX Runtime, which ties it to particular toolchains and systems, so it has more flavours than the rest).

```sh
release/release.sh                         # every flavour this machine can build
release/release.sh core/linux/aarch64 cv/linux-bookworm/x86_64   # some of them
```

Releases themselves are made on GitHub Actions, with the same script: see [Making a release](#making-a-release).

Linux, musl and Windows builds run in a container (`Containerfile`, with podman or docker), for both architectures, on an arm64 or x86_64 host; macOS builds run on a Mac. Output goes to `target/release-dist/`: `builds/` (one folder per build), `notices/`, and `dist/` (the artefacts and `SHA256SUMS`). Container volumes `flwrs-release-{src,target,cargo,cache}` keep sources, build folders and downloads between runs.

## Flavours

**Core** (the server, and every plugin except the CV plugins). The server is built in each **server flavour** (cargo features of `flwrs-app`; the plugins are the same for all):

| Server flavour | What it is |
|---|---|
| `edge` | One server on a small device: the web UI, Lua, templates and data formats in mappings, remote plugins, telemetry; no database or broker stores (SQLite only), no Swagger UI. |
| `single` | One server, no cluster mode: everything else `full` has (the web UI, Lua and templates in mappings, remote plugins, telemetry, Postgres and MySQL stores, Swagger UI). |
| `cluster` | `single` plus cluster mode, for data centres ([`docs/cluster.md`](../docs/cluster.md)). `full` (the cargo default) is the same build for now, so it isn't released separately. |

Its platform flavours:

| Flavour | Builds | Runs on |
|---|---|---|
| `linux` | glibc 2.28, with zig | Debian 10+, Ubuntu 20.04+, RHEL 8+, Raspberry Pi OS (64-bit) |
| `nix-musl` | static musl, with zig | Alpine, any Linux |
| `windows` | MSVC, with cargo-xwin; C runtime linked in | Windows 10+ |
| `macos` | on a Mac | macOS on Apple silicon |

**CV source**:

| Flavour | Runtime | Runs on |
|---|---|---|
| `linux` | ONNX Runtime (CPU) | glibc 2.38+: Debian 13, Ubuntu 24.04+ |
| `linux-bookworm` | ONNX Runtime (CPU), the `compat` build | glibc 2.35+: Debian 12, Ubuntu 22.04, Raspberry Pi OS bookworm |
| `nix-tract` | tract (pure Rust) | glibc 2.28+ |
| `nix-musl` | tract | Alpine, any Linux |
| `windows` | ONNX Runtime (CPU, DirectML) | Windows 10+ with the Visual C++ Redistributable (2015–2022); Media Foundation (Windows "N" editions: the Media Feature Pack) |
| `macos` | ONNX Runtime (CPU, CoreML) | macOS on Apple silicon |

Hardware: [`docs/system-requirements.md`](../docs/system-requirements.md). Each for `x86_64` and `aarch64`, except macOS (`aarch64` only: ONNX Runtime has no Intel Mac build). Not built: 32-bit ARM, the BSDs and illumos (build from source; ONNX Runtime has no builds for them, so the CV source there would be `tract` only). illumos is best effort: the code is kept compiling for it where we can, so it should work, but it isn't tested and isn't guaranteed.

The CV source's `compat` cargo feature links libstdc++ and libgcc statically and provides glibc 2.38's C23 `strto*` symbols from a C file (`plugins/cv_source/compat/`); it needs `ORT_CXX_STDLIB=` (empty) at build time, which `build.sh` sets.

## Artefacts

Per core flavour and architecture (`.tar.gz`; `.zip` for Windows), with `<server>` = `edge`, `single` or `cluster`:
- `flwrs-<server>-<version>-<flavour>-<arch>`: the server, a starting `config.toml` (a single server; the edge and cluster ones also carry `edge.example.toml` / `cluster.example.toml`) and the base probe for its OS in `probes/` (`base.sh`, or `base.ps1` on Windows; see `docs/probes.md`), to copy into `[capabilities] probes_dir`.
- `flwrs-plugins-<version>-<flavour>-<arch>`: the plugin packages, to upload in the web UI (or the API).
- `flwrs-<server>-with-plugins-<version>-<flavour>-<arch>`: both; the packages in `plugins/` are installed at the first start (`[plugins] install_dir`), and newer ones on later starts.

`SERVER_FLAVOURS` (default `edge single cluster`) limits which server flavours a build makes, and `PLUGINS` which plugins, e.g. `SERVER_FLAVOURS=single PLUGINS="ticker debug_sink"` for a quicker test build (pass them in `release.sh`'s environment). `LTO=off` leaves link-time optimisation out: linking the server with it takes more than 8 GB of memory, also in podman's or docker's machine.

A plugin archive is for one platform. For a cluster of mixed machines (x86-64 and ARM, say), make one package of the plugins it uses from the archives of its platforms, and upload that ([trellis](../trellis/README.md#several-targets-in-one-package)):

```sh
flwrs-trellis retarget linux-x86_64/ticker-0.1.0-linux-x86_64.zip --key linux-x86_64 --out parts/
flwrs-trellis retarget linux-aarch64/ticker-0.1.0-linux-aarch64.zip --key linux-aarch64 --out parts/
flwrs-trellis merge parts/ticker-*.zip        # → ticker-0.1.0-multi.zip
```

Per CV flavour and architecture: `flwrs-cv-source-<version>-<flavour>-<arch>.zip`, the plugin package itself. The glibc Linux ones (`linux`, `linux-bookworm`, `nix-tract`) also carry the GStreamer helper `flwrs-cv-gst` beside the plugin. It links GStreamer dynamically (LGPL; nothing of GStreamer is shipped), against copies of its libraries the image extracts from Debian's packages into `/opt/gst/<arch>` (`build.sh` names them through `SYSTEM_DEPS_*`, so no pkg-config or headers for the target), and runs with whatever GStreamer 1.14+ the host has.

Every artefact carries the licences: flwrs' own, the Rust crates' (`cargo about`, `about.toml`), the web UI's npm packages (`web-licenses.mjs`), ONNX Runtime's in the CV source (`notices/onnxruntime/`, from its 1.31.0 release; update them with `ort`), DirectML's in the Windows CV source (`notices/directml/`, from the `Microsoft.AI.DirectML` 1.15.4 NuGet package, the `DirectML.dll` ORT's download carries; its licence allows shipping it inside an application, on Windows only), and C code cargo-about can't see: Lua (`notices/lua/`, compiled in by the build dependency `lua-src`; update with it) and, in the `nix-musl` builds, musl (`notices/musl/`, from zig's copy). The core bundles also carry `notices/trademarks/TRADEMARKS.txt`: the third-party marks the plugins' icons use (Kafka, NATS). The notices are generated at release time from the exact `Cargo.lock` being built (`--all-features`, so every flavour's crates are in), never committed; a dependency under a licence `about.toml` doesn't accept stops the release.

`flwrs-operator-<version>-nix-musl-<arch>.tar.gz` is the [Kubernetes operator](../operator/README.md) with its resource definitions (`crds.yaml`): what its image is made of.

## Container images

The server without plugins, for amd64 and arm64, on Docker Hub: `hyarthi/flwrs:<version>-<server>`, with `<version>` and `latest` for `single`. `single` and `cluster` are the `linux` bundles on Debian (trixie-slim), `edge` the `nix-musl` one on Alpine. Using them: [`image/README.md`](image/README.md) (also the text for the Docker Hub page); in a cluster: [docs/cluster.md](../docs/cluster-deploying.md). And the Kubernetes operator, `hyarthi/flwrs-operator:<version>` (and `latest`), on Alpine; [`image/operator.md`](image/operator.md) is the text for its Docker Hub page.

`image.sh` makes them from the artefacts, for one architecture, in the machine's own podman or docker (no `RUN` steps, so the other architecture needs no emulation to build), and `smoke_image.py` tries them:

```sh
release/image.sh target/release-dist/dist aarch64           # → flwrs:<version>-edge, -single, -cluster, flwrs-operator:<version>
release/smoke_image.py aarch64 target/release-dist/dist
```

The release workflow does both before a draft is made. Publishing the release starts `.github/workflows/publish-images.yml`: it takes the release's files, checks their attestations, makes and tries the images again on each architecture, pushes them, and only then sets the tags and attests the images. Run it by hand on a release's tag to make that release's images again on newer base images (security fixes in Debian or Alpine): the tags move to the new ones. It needs an environment `docker-hub` in the repository's settings, with the secret `DOCKERHUB_TOKEN` (an access token that may read and write), the variable `DOCKERHUB_USERNAME`, and `DOCKERHUB_REPOSITORY` if it isn't `hyarthi/flwrs` (the operator's is that name with `-operator`; the token must reach both); limit the environment to tags `v*`.

## Helm charts

[`deploy/helm/flwrs`](../deploy/helm/flwrs/) and [`deploy/helm/flwrs-operator`](../deploy/helm/flwrs-operator/) are published on GitHub Pages, <https://hyarthi.github.io/flwrs>, by `.github/workflows/publish-chart.yml`: after a release's images, and by hand on `main` for a change to a chart alone. Each chart has a version of its own, to raise with every change; a published version is never changed. The packages and the index are on the branch `gh-pages`, which the first run makes (`ci/publish_chart.sh`); `.github/workflows/pages.yml` then deploys the site. That one puts the whole site together from its parts (`ci/site.sh`: the start page in `site/`, the charts), since a deployment replaces all of it; run it by hand on `main` after a change to the start page. It needs Settings → Pages → Source set to *GitHub Actions*, and an environment `github-pages` that allows the branch `main` and tags `v*`. Artifact Hub reads the same address: register it there once as a Helm repository, and put the id it gives into `deploy/helm/artifacthub-repo.yml`.

`ci/chart.py <artefacts>` tries the chart on a throwaway cluster ([kind](https://kind.sigs.k8s.io/)) with the images `image.sh` made: one server, one with its keys from a vault through a CSI driver, then a cluster of three through a lost pod and a rolling upgrade, then the same with the example without Helm (`deploy/kubernetes/`) on an S3 store. `ci/kube_operator.py <artefacts>` does it for the operator: its chart installed and upgraded, a cluster upgraded from the last release's image (`UPGRADE_FROM`) with a scene running, a scene as a resource, its passwords moved to a vault. The release workflow runs both.

## Making a release

`.github/workflows/release.yml` does it, started by a tag:

1. Set the version (`[workspace.package] version` in the root `Cargo.toml`; both Helm charts' `appVersion` to the same, and their own `version` up, in `deploy/helm/*/Chart.yaml`; the tag in `deploy/kubernetes/kustomization.yaml`), and get it onto `main` (or a `release/…` branch).
2. Tag that commit and push the tag: `git tag -a v0.1.0 -m "flwrs 0.1.0" && git push origin v0.1.0`.
3. The workflow checks that the tag is the version and on such a branch, runs every test, builds every flavour (Linux and Windows in the container, macOS on a Mac), makes the artefacts, runs each server bundle on its own platform (`smoke.py`: it starts, installs its plugins and runs a scene), attests where they were built, and leaves a **draft release** with all files.
4. Read the draft, edit its notes, publish it. Nothing is public before that. Publishing starts the [container images](#container-images), and then the [Helm charts](#helm-charts).

A failed run can be started again on the same tag: it replaces its own draft, never a published release. macOS jobs GitHub has no machine for are started again by themselves (`retry-macs.yml`), for up to 5 hours. Started by hand (Actions → Release → Run workflow), it's a rehearsal: everything is built and run, the artefacts stay on the run's page for a week, and no release is made; tests only if asked for.

The container's Rust (`RUST_VERSION` in the `Containerfile`) must be the one the tests run on (`RUST_TOOLCHAIN` in `tests.yml`); the workflow refuses otherwise.

## Verifying

Every file of a release is attested: signed proof of the commit and workflow that built it, checked with GitHub's command line tool:

```sh
gh attestation verify flwrs-single-0.1.0-linux-x86_64.tar.gz --repo hyarthi/flwrs
```

The proof is also attached to the release (`flwrs-<version>.sigstore.json`), to give to `--bundle` where GitHub can't be reached (`gh attestation trusted-root` fetches the keys that needs beforehand).

`SHA256SUMS` lists every artefact's SHA-256:

```sh
sha256sum -c --ignore-missing SHA256SUMS                   # macOS: shasum -a 256 -c --ignore-missing SHA256SUMS
```

macOS and Windows code signing (Developer ID and notarisation, Authenticode) isn't done yet. Until then, a binary downloaded with a browser is quarantined on macOS: allow it in System Settings → Privacy & Security, or `xattr -dr com.apple.quarantine <folder>` (plugins the server installs aren't affected: it unpacks them itself). On Windows, SmartScreen may ask once ("More info" → "Run anyway").

## Files

- `release.sh`: the driver (image, builds, notices, bundles).
- `Containerfile`: the build image (gcc and the other architecture's cross gcc, zig + cargo-zigbuild, clang / lld + cargo-xwin, Node.js, cargo-about).
- `build.sh`: one build, inside the container or on a Mac. Programs are built with full link-time optimisation (smaller downloads, slower builds) and keep their symbols, for crash reports.
- `cargo-wrap.sh`: stands in for cargo (`$CARGO`), so trellis and the server build go through cargo-zigbuild or cargo-xwin.
- `bundle.sh`: the artefacts and `SHA256SUMS`.
- `image.sh`, `image/`, `smoke_image.py`: the container images from the bundles, and their test.
- `smoke.py`: runs the server bundles made for a platform on it (`release/smoke.py linux-x86_64 target/release-dist/dist`; Python 3.12+).
- `notes.md`: how a draft release's notes start.
- `config.toml`: the bundles' starting configuration.

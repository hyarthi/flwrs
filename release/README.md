# Release builds

How the release artefacts are built: the server and its plugins (*core*), and the CV source on its own (it carries ONNX Runtime, which ties it to particular toolchains and systems, so it has more flavours than the rest).

```sh
release/release.sh                         # every flavour this machine can build
release/release.sh core/linux/aarch64 cv/linux-bookworm/x86_64   # some of them
```

Linux, musl and Windows builds run in a container (`Containerfile`, with podman or docker), for both architectures, on an arm64 or x86_64 host; macOS builds run on a Mac. Output goes to `target/release-dist/`: `builds/` (one folder per build), `notices/`, and `dist/` (the artefacts and `SHA256SUMS`). Container volumes `flwrs-release-{src,target,cargo,cache}` keep sources, build folders and downloads between runs.

## Flavours

**Core** (the server, and every plugin except the CV plugins). The server is built in each **server flavour** (cargo features of `flwrs-app`; the plugins are the same for both):

| Server flavour | What it is |
|---|---|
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

Per core flavour and architecture (`.tar.gz`; `.zip` for Windows), with `<server>` = `single` or `cluster`:
- `flwrs-<server>-<version>-<flavour>-<arch>`: the server, a starting `config.toml` (a single server; the cluster ones also carry `cluster.example.toml`) and the base probe for its OS in `probes/` (`base.sh`, or `base.ps1` on Windows; see `docs/probes.md`), to copy into `[capabilities] probes_dir`.
- `flwrs-plugins-<version>-<flavour>-<arch>`: the plugin packages, to upload in the web UI (or the API).
- `flwrs-<server>-with-plugins-<version>-<flavour>-<arch>`: both; the packages in `plugins/` are installed at the first start (`[plugins] install_dir`), and newer ones on later starts.

`SERVER_FLAVOURS` (default `single cluster`) limits which server flavours a build makes, e.g. `SERVER_FLAVOURS=single` for a quicker test build (container builds: pass it in `release.sh`'s environment).

Across the core builds (when two or more were made): `flwrs-plugins-<version>-multi.zip`, every plugin as one multi-target package (manifest version 3) holding a program per platform build, which the server picks from by what its machine is ([plugin spec](../docs/plugin-spec.md#21-targets-a-build-per-machine)). For a fleet of mixed machines, or a cluster of them, one upload covers all. Targets, in order of preference: `linux-gnu-<arch>` (the `linux` build; needs glibc 2.28 or later), `linux-musl-<arch>` (the static `nix-musl` build: any Linux, so the fallback, e.g. on Alpine), `windows-<arch>`, `macos-aarch64`. Remote plugin definitions are in it once, as they are. `bundle.sh` makes it with `trellis retarget` and `trellis merge`, from a trellis `release.sh` builds for the machine it runs on (`target/release-host/`). The per-platform `flwrs-plugins-…` archives stay as they are.

Per CV flavour and architecture: `flwrs-cv-source-<version>-<flavour>-<arch>.zip`, the plugin package itself. The glibc Linux ones (`linux`, `linux-bookworm`, `nix-tract`) also carry the GStreamer helper `flwrs-cv-gst` beside the plugin. It links GStreamer dynamically (LGPL; nothing of GStreamer is shipped), against copies of its libraries the image extracts from Debian's packages into `/opt/gst/<arch>` (`build.sh` names them through `SYSTEM_DEPS_*`, so no pkg-config or headers for the target), and runs with whatever GStreamer 1.14+ the host has.

Every artefact carries the licences: flwrs' own, the Rust crates' (`cargo about`, `about.toml`), the web UI's npm packages (`web-licenses.mjs`), ONNX Runtime's in the CV source (`notices/onnxruntime/`, from its 1.31.0 release; update them with `ort`), DirectML's in the Windows CV source (`notices/directml/`, from the `Microsoft.AI.DirectML` 1.15.4 NuGet package, the `DirectML.dll` ORT's download carries; its licence allows shipping it inside an application, on Windows only), and C code cargo-about can't see: Lua (`notices/lua/`, compiled in by the build dependency `lua-src`; update with it) and, in the `nix-musl` builds, musl (`notices/musl/`, from zig's copy). The core bundles also carry `notices/trademarks/TRADEMARKS.txt`: the third-party marks the plugins' icons use (Kafka, NATS). The notices are generated at release time from the exact `Cargo.lock` being built (`--all-features`, so every flavour's crates are in), never committed; a dependency under a licence `about.toml` doesn't accept stops the release.

## Container images

With podman on the machine, `release.sh` also makes the server images, from the glibc Linux bundles with plugins (`image.sh`): for each server flavour, one image per architecture built (`linux/amd64`, `linux/arm64`) under a multi-arch manifest, saved as an OCI archive in `dist/`, `flwrs-<server>-<version>-image.oci.tar` (named `flwrs-<server>:<version>` inside; listed in `SHA256SUMS`). `--no-images` skips them. The image (`image/Containerfile`) is Debian bookworm-slim with the bundle in `/opt/flwrs`, its own config (`image/config.toml`: a single server writing to the `/data` volume, the bundle's plugins installed from `/opt/flwrs/plugins`), user 10001, ports 8080 / 7400 / 7402, and a health check on `/api/health/ready`. It has no `RUN` steps, so the other architecture's image needs no emulation. Nothing is pushed: to publish, `skopeo copy --all oci-archive:<archive> docker://<registry>/flwrs-<server>:<version>`. Using it: [docs/cluster.md](../docs/cluster.md#deploying), and the examples in [`deploy/`](../deploy/).

## Signing and verifying

`SHA256SUMS` lists every artefact's SHA-256 and is signed with [minisign](https://jedisct1.github.io/minisign/) (`SHA256SUMS.minisig`); the public key is `release/minisign.pub` (key ID `1A714A7647E9A639`):

```
U0w5pulHdkpxGrx3+oJ2KyG5Xm8z2zHRT9+gx4Sy3kfSq9dReAHIfm6M
```

The signature says the files are the ones the flwrs maintainers released; it isn't an OS code signature (macOS Gatekeeper and Windows SmartScreen still warn about downloaded binaries; see below).

To verify a download (minisign is packaged for most systems: `brew install minisign`, `apt install minisign`, `scoop install minisign`):

```sh
minisign -V -m SHA256SUMS -P U0w5pulHdkpxGrx3+oJ2KyG5Xm8z2zHRT9+gx4Sy3kfSq9dReAHIfm6M
sha256sum -c --ignore-missing SHA256SUMS                   # macOS: shasum -a 256 -c --ignore-missing SHA256SUMS
```

The maintainer's key, once: `minisign -G` (it asks for a password and writes the secret key under `~/.minisign/` and the public key into the current folder); commit the public key as `release/minisign.pub` and put it in this section and the README, and keep the secret key and its password safe and out of the repo (`FLWRS_MINISIGN_KEY` points elsewhere). `release.sh` checks the set-up before building, signs after bundling (asking for the password), and refuses a signature that doesn't verify against `release/minisign.pub`; `--no-sign` builds without signing (tests).

macOS and Windows code signing (Developer ID and notarisation, Authenticode) isn't done yet. Until then, a binary downloaded with a browser is quarantined on macOS: allow it in System Settings → Privacy & Security, or `xattr -dr com.apple.quarantine <folder>` (plugins the server installs aren't affected: it unpacks them itself). On Windows, SmartScreen may ask once ("More info" → "Run anyway").

## Files

- `release.sh`: the driver (image, builds, notices, bundles).
- `Containerfile`: the build image (gcc and the other architecture's cross gcc, zig + cargo-zigbuild, clang / lld + cargo-xwin, Node.js, cargo-about).
- `build.sh`: one build, inside the container or on a Mac.
- `cargo-wrap.sh`: stands in for cargo (`$CARGO`), so trellis and the server build go through cargo-zigbuild or cargo-xwin.
- `bundle.sh`: the artefacts and `SHA256SUMS` (the multi-target bundle with `$TRELLIS`).
- `image.sh`, `image/`: the container images (OCI archives) from the bundles.
- `minisign.pub`: the release signing key (public).
- `config.toml`: the bundles' starting configuration.

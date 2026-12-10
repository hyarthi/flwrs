# Release builds

How the release artefacts are built: the server and its plugins (*core*), and the CV source on its own (it carries ONNX Runtime, which ties it to particular toolchains and systems, so it has more flavours than the rest).

```sh
release/release.sh                         # every flavour this machine can build
release/release.sh core/linux/aarch64 cv/linux-bookworm/x86_64   # some of them
```

Linux, musl and Windows builds run in a container (`Containerfile`, with podman or docker), for both architectures, on an arm64 or x86_64 host; macOS builds run on a Mac. Output goes to `target/release-dist/`: `builds/` (one folder per build), `notices/`, and `dist/` (the artefacts and `SHA256SUMS`). Container volumes `flwrs-release-{src,target,cargo,cache}` keep sources, build folders and downloads between runs.

## Flavours

**Core** (the server, `full` features, and every plugin except the CV plugins):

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

Hardware: [`docs/system-requirements.md`](../docs/system-requirements.md). Each for `x86_64` and `aarch64`, except macOS (`aarch64` only: ONNX Runtime has no Intel Mac build). Not built: 32-bit ARM, the BSDs and illumos (build from source; ONNX Runtime has no builds for them, so the CV source there would be `tract` only).

The CV source's `compat` cargo feature links libstdc++ and libgcc statically and provides glibc 2.38's C23 `strto*` symbols from a C file (`plugins/cv_source/compat/`); it needs `ORT_CXX_STDLIB=` (empty) at build time, which `build.sh` sets.

## Artefacts

Per core flavour and architecture (`.tar.gz`; `.zip` for Windows):
- `flwrs-<version>-<flavour>-<arch>`: the server and a starting `config.toml`.
- `flwrs-plugins-<version>-<flavour>-<arch>`: the plugin packages, to upload in the web UI (or the API).
- `flwrs-full-<version>-<flavour>-<arch>`: both; the packages in `plugins/` are installed at the first start (`[plugins] install_dir`), and newer ones on later starts.

Per CV flavour and architecture: `flwrs-cv-source-<version>-<flavour>-<arch>.zip`, the plugin package itself. The glibc Linux ones (`linux`, `linux-bookworm`, `nix-tract`) also carry the GStreamer helper `flwrs-cv-gst` beside the plugin. It links GStreamer dynamically (LGPL; nothing of GStreamer is shipped), against copies of its libraries the image extracts from Debian's packages into `/opt/gst/<arch>` (`build.sh` names them through `SYSTEM_DEPS_*`, so no pkg-config or headers for the target), and runs with whatever GStreamer 1.14+ the host has.

Every artefact carries the licences: flwrs' own, the Rust crates' (`cargo about`, `about.toml`), the web UI's npm packages (`web-licenses.mjs`), ONNX Runtime's in the CV source (`notices/onnxruntime/`, from its 1.31.0 release; update them with `ort`), DirectML's in the Windows CV source (`notices/directml/`, from the `Microsoft.AI.DirectML` 1.15.4 NuGet package, the `DirectML.dll` ORT's download carries; its licence allows shipping it inside an application, on Windows only), and C code cargo-about can't see: Lua (`notices/lua/`, compiled in by the build dependency `lua-src`; update with it) and, in the `nix-musl` builds, musl (`notices/musl/`, from zig's copy). The notices are generated at release time from the exact `Cargo.lock` being built (`--all-features`, so every flavour's crates are in), never committed; a dependency under a licence `about.toml` doesn't accept stops the release.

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
- `bundle.sh`: the artefacts and `SHA256SUMS`.
- `minisign.pub`: the release signing key (public).
- `config.toml`: the bundles' starting configuration.

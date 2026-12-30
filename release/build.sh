#!/bin/sh
# Builds one release flavour for one architecture. Inside the release
# container (Linux, musl and Windows flavours), or on a Mac (macos).
#   build.sh <core|cv> <flavour> <x86_64|aarch64> <flwrs checkout> <out> <target>
# <out>/<what>-<flavour>-<arch>/ gets operator/ (core/nix-musl: the Kubernetes
# operator, for its image), bin/<server flavour>/ (core: the
# server, once per server flavour in SERVER_FLAVOURS) and packages/ (plugin
# packages; the same for every server flavour). <target> holds the cargo target folders, kept between
# builds (one per flavour and architecture: the plugins share it).
#
# Server flavours (cargo features of flwrs-app; `full` is `cluster` for now,
# so it isn't built on its own):
#   edge      one server on a small device: no database or broker stores, no
#             Swagger UI
#   single    one server: no cluster mode
#   cluster   cluster mode for data centres (docs/cluster.md)
# Core flavours (the server and every plugin but the CV source; no ONNX
# Runtime, so few flavours):
#   linux     glibc 2.28 (zig): Debian 10+, Ubuntu 20.04+, RHEL 8+, Raspberry Pi OS
#   nix-musl  static musl (zig): Alpine and any Linux
#   windows   MSVC (cargo-xwin)
#   macos     on a Mac
# CV flavours (the CV source alone; ONNX Runtime ties it to its toolchain):
#   linux           ONNX Runtime, glibc 2.38+ (Debian 13, Ubuntu 24.04+)
#   linux-bookworm  ONNX Runtime, the compat build: glibc 2.35+ (Debian 12, Ubuntu 22.04)
#   nix-tract       tract, glibc 2.28 (zig)
#   nix-musl        tract, static musl (zig)
# The glibc Linux CV flavours carry the GStreamer helper (flwrs-cv-gst),
# linked against the image's copies of GStreamer's libraries (/opt/gst).
#   windows         ONNX Runtime (DirectML), MSVC (cargo-xwin)
#   macos           ONNX Runtime (CoreML), on a Mac
set -eu
what=$1 flavour=$2 arch=$3 src=$4 out=$5 target=$6
SERVER_FLAVOURS=${SERVER_FLAVOURS:-edge single cluster}
here=$(cd "$(dirname "$0")" && pwd)

cv_flavor=
unset RELEASE_GLIBC || true
case "$what/$flavour" in
  core/linux)         triple=$arch-unknown-linux-gnu;  build=zigbuild; export RELEASE_GLIBC=2.28 ;;
  core/nix-musl)      triple=$arch-unknown-linux-musl; build=zigbuild ;;
  core/windows)       triple=$arch-pc-windows-msvc;    build=xwin ;;
  core/macos)         triple=$arch-apple-darwin;       build=cargo ;;
  cv/linux)           triple=$arch-unknown-linux-gnu;  build=cargo; cv_flavor=gstreamer ;;
  cv/linux-bookworm)  triple=$arch-unknown-linux-gnu;  build=cargo; cv_flavor=compat; export ORT_CXX_STDLIB= ;;
  cv/nix-tract)       triple=$arch-unknown-linux-gnu;  build=zigbuild; cv_flavor=tract-gstreamer; export RELEASE_GLIBC=2.28 ;;
  cv/nix-musl)        triple=$arch-unknown-linux-musl; build=zigbuild; cv_flavor=tract ;;
  cv/windows)         triple=$arch-pc-windows-msvc;    build=xwin ;;
  cv/macos)           triple=$arch-apple-darwin;       build=cargo ;;
  *) echo "unknown flavour: $what $flavour" >&2; exit 2 ;;
esac
case "$arch" in x86_64|aarch64) ;; *) echo "unknown architecture: $arch" >&2; exit 2 ;; esac

name=$what-$flavour-$arch
dest=$out/$name
tdir=$target/$name
rm -rf "$dest"
mkdir -p "$dest/packages" "$tdir"
export RELEASE_BUILD=$build RELEASE_REAL_CARGO=cargo
chmod +x "$here/cargo-wrap.sh" 2>/dev/null || true
export CARGO="$here/cargo-wrap.sh"
# The web UI is built once per target folder by app/build.rs (npm ci).
cd "$src"
log() { echo "== $name: $*"; date; }

# trellis for the build host (it then builds each plugin for the target).
log trellis
CARGO_TARGET_DIR="$target/host-trellis" cargo build --release -q -p flwrs-trellis
trellis="$target/host-trellis/release/flwrs-trellis"

# What's shipped is optimised as a whole program each (link-time optimisation):
# about a quarter smaller, for a longer build. Symbols stay, so that crash
# reports name functions. Linking the server takes more than 8 GB of memory:
# LTO=off for a test build on a smaller machine.
if [ "${LTO:-fat}" = fat ]; then
  export CARGO_PROFILE_RELEASE_LTO=fat CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1
fi

exe=
case "$triple" in *windows*) exe=.exe ;; esac

if [ "$what" = core ]; then
  case "$triple" in *windows*)
    # The C runtime linked in, so nothing needs the Visual C++ Redistributable.
    # (The CV source can't: ONNX Runtime's library uses the shared one.)
    # /DEBUG:NONE: no .pdb. Even a release build makes one there (strip doesn't
    # change that), which isn't shipped, and the linker warns about every C
    # runtime object whose own is missing.
    upper=$(echo "$triple" | tr 'a-z-' 'A-Z_')
    eval "export CARGO_TARGET_${upper}_RUSTFLAGS=\"-C target-feature=+crt-static -C link-arg=/DEBUG:NONE\"" ;;
  esac
  # The server flavours share their target folder: a later one recompiles
  # only what its features change.
  for server in $SERVER_FLAVOURS; do
    log "server ($server)"
    mkdir -p "$dest/bin/$server"
    CARGO_TARGET_DIR="$tdir" "$CARGO" build --release -p flwrs-app --target "$triple" \
      --no-default-features --features "$server"
    cp "$tdir/$triple/release/flwrs-app$exe" "$dest/bin/$server/"
  done
  # Only ever run from its image, so built once: static.
  if [ "$flavour" = nix-musl ]; then
    log operator
    mkdir -p "$dest/operator"
    CARGO_TARGET_DIR="$tdir" "$CARGO" build --release -p flwrs-operator --target "$triple"
    cp "$tdir/$triple/release/flwrs-operator" "$dest/operator/"
  fi
  for dir in plugins/*/; do
    p=$(basename "$dir")
    [ -f "$dir/manifest.json" ] && [ -f "$dir/Cargo.toml" ] || continue
    [ "$p" = cv_source ] && continue
    case " ${PLUGINS:-$p} " in *" $p "*) ;; *) continue ;; esac
    log "$p"
    CARGO_TARGET_DIR="$tdir" "$trellis" package "plugins/$p" --target "$triple" --out "$dest/packages"
    # Remote plugin definitions (no executable: the same on every platform).
    if grep -q '^\[flavors.remote\]' "$dir/trellis.toml" 2>/dev/null; then
      CARGO_TARGET_DIR="$tdir" "$trellis" package "plugins/$p" --flavor remote --out "$dest/packages"
    fi
  done
else
  log cv_source ${cv_flavor:-default}
  case "$triple" in *windows*)
    # ONNX Runtime links DirectML.lib and PathCch.lib; the Windows SDK xwin
    # unpacks has them only in lower and upper case, and Linux file names are
    # case-sensitive. Links with the spelling asked for, on the search path.
    libs="$tdir/winlibs"
    sdk=${XWIN_CACHE_DIR:-$HOME/.cache/cargo-xwin}/xwin/sdk/lib/um/$arch
    mkdir -p "$libs"
    ln -sf "$sdk/directml.lib" "$libs/DirectML.lib"
    ln -sf "$sdk/pathcch.lib" "$libs/PathCch.lib"
    upper=$(echo "$triple" | tr 'a-z-' 'A-Z_')
    eval "export CARGO_TARGET_${upper}_RUSTFLAGS=\"-L native=$libs -C link-arg=/DEBUG:NONE\"" ;;
  esac
  # ONNX Runtime's CoreML code asks for the system's version through a function
  # of the C compiler's runtime. Rust's standard library has one too, but
  # link-time optimisation drops it: no Rust code calls it.
  if [ "$flavour" = macos ]; then
    rt=$(cc --print-runtime-dir)/libclang_rt.osx.a
    [ -f "$rt" ] || { echo "no $rt" >&2; exit 1; }
    upper=$(echo "$triple" | tr 'a-z-' 'A-Z_')
    eval "export CARGO_TARGET_${upper}_RUSTFLAGS=\"-C link-arg=$rt\""
  fi
  case "$cv_flavor" in gstreamer|compat|tract-gstreamer)
    # The helper links these by name: no pkg-config for the target needed.
    case "$arch" in x86_64) gst=/opt/gst/amd64 ;; aarch64) gst=/opt/gst/arm64 ;; esac
    [ -f "$gst/libgstreamer-1.0.so" ] || { echo "no GStreamer libraries in $gst" >&2; exit 1; }
    for dep in GLIB_2_0:glib-2.0 GOBJECT_2_0:gobject-2.0 GIO_2_0:gio-2.0 GSTREAMER_1_0:gstreamer-1.0 \
               GSTREAMER_BASE_1_0:gstbase-1.0 GSTREAMER_APP_1_0:gstapp-1.0 GSTREAMER_VIDEO_1_0:gstvideo-1.0; do
      eval "export SYSTEM_DEPS_${dep%%:*}_NO_PKG_CONFIG=1 SYSTEM_DEPS_${dep%%:*}_LIB=${dep#*:} SYSTEM_DEPS_${dep%%:*}_SEARCH_NATIVE=$gst"
    done ;;
  esac
  set -- package plugins/cv_source --target "$triple" --out "$dest/packages"
  [ -n "$cv_flavor" ] && set -- "$@" --flavor "$cv_flavor"
  CARGO_TARGET_DIR="$tdir" "$trellis" "$@"
  # ONNX Runtime's Windows build loads DirectML.dll from beside the executable.
  case "$triple" in *windows*)
    dll="$tdir/$triple/release/DirectML.dll"
    [ -f "$dll" ] || { echo "DirectML.dll not found in $tdir/$triple/release" >&2; exit 1; }
    rm -rf "$tdir/dml" && mkdir -p "$tdir/dml/bin" && cp "$dll" "$tdir/dml/bin/"
    (cd "$tdir/dml" && zip -q -X "$dest"/packages/cv-source-*.zip bin/DirectML.dll) ;;
  esac
fi
log done
ls -l "$dest"/bin "$dest"/operator "$dest"/packages 2>/dev/null || true

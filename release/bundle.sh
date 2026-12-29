#!/bin/sh
# Turns the builds in <out>/builds/ into release artefacts in <out>/dist/:
#   core-<flavour>-<arch> (the server per server flavour, and plugin packages) →
#     flwrs-<server>-<version>-<flavour>-<arch>               the server alone
#     flwrs-plugins-<version>-<flavour>-<arch>                the plugin packages alone
#     flwrs-<server>-with-plugins-<version>-<flavour>-<arch>  the server with its
#                                                             plugins, installed at first start
#   <server> is a server flavour: edge, single, cluster (the edge and cluster
#   ones also carry edge.example.toml, cluster.example.toml).
#   every core build's plugin packages together (with $TRELLIS, and two or
#   more core builds) →
#     flwrs-plugins-<version>-multi.zip   one package per plugin with a target
#                                         per platform build (manifest v3)
#   cv-<flavour>-<arch> (the CV source) →
#     flwrs-cv-source-<version>-<flavour>-<arch>.zip  the plugin package
# .tar.gz, or .zip for Windows; SHA256SUMS over them all. Notices come from
# <out>/notices/ (release.sh writes them).
#   bundle.sh <flwrs checkout> <out>
set -eu
root=$1 out=$2
builds=$out/builds
dist=$out/dist
notices=$out/notices
here=$(cd "$(dirname "$0")" && pwd)
version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' "$root/Cargo.toml")
cv_version=$(sed -n 's/^ *"version": *"\(.*\)".*/\1/p' "$root/plugins/cv_source/manifest.json" | head -1)
[ -n "$version" ] && [ -n "$cv_version" ] || { echo "bundle: no version found" >&2; exit 1; }
rm -rf "$dist"
mkdir -p "$dist"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

# archive <name> <folder in $stage> <windows?>
archive() {
  if [ "$3" = yes ]; then
    (cd "$stage" && zip -qr -X "$dist/$1.zip" "$2")
  else
    tar -C "$stage" -czf "$dist/$1.tar.gz" "$2"
  fi
}

# notices_into <folder> <cv?>
notices_into() {
  mkdir -p "$1/licenses"
  cp "$root/LICENSE" "$1/LICENSE"
  [ -f "$notices/rust.html" ] && cp "$notices/rust.html" "$1/licenses/THIRD_PARTY_RUST.html"
  if [ "$2" = no ] && [ -f "$notices/web.txt" ]; then cp "$notices/web.txt" "$1/licenses/THIRD_PARTY_WEB_UI.txt"; fi
  # C code compiled in that cargo-about doesn't see (a build dependency's output).
  cp "$here/notices/lua/LICENSE.txt" "$1/licenses/LUA_LICENSE.txt"
  # musl, linked statically into the nix-musl builds.
  case "$flavour" in nix-musl) cp "$here/notices/musl/COPYRIGHT.txt" "$1/licenses/MUSL_COPYRIGHT.txt" ;; esac
  # Third-party marks the core plugins' icons use (Kafka, NATS).
  [ "$2" = no ] && cp "$here/notices/trademarks/TRADEMARKS.txt" "$1/licenses/TRADEMARKS.txt"
  if [ "$2" = yes ]; then
    cp "$here/notices/onnxruntime/LICENSE" "$1/licenses/ONNX_RUNTIME_LICENSE.txt"
    cp "$here/notices/onnxruntime/ThirdPartyNotices.txt" "$1/licenses/ONNX_RUNTIME_THIRD_PARTY.txt"
    if [ "$flavour" = windows ]; then
      cp "$here/notices/directml/LICENSE.txt" "$1/licenses/DIRECTML_LICENSE.txt"
      cp "$here/notices/directml/ThirdPartyNotices.txt" "$1/licenses/DIRECTML_THIRD_PARTY.txt"
    fi
  fi
  return 0
}

# extras_into <folder> <server flavour> <windows>: what a server bundle adds:
# the base probe for its OS (docs/probes.md), and the flavour's extras.
extras_into() {
  mkdir -p "$1/probes"
  if [ "$3" = yes ]; then
    cp "$root/docs/probes/base.ps1" "$1/probes/base.ps1"
  else
    cp "$root/docs/probes/base.sh" "$1/probes/base.sh"
  fi
  case "$2" in
    cluster) cp "$root/docs/config-examples/cluster.toml" "$1/cluster.example.toml" ;;
    edge) cp "$root/docs/config-examples/edge.toml" "$1/edge.example.toml" ;;
  esac
  return 0
}

for build in "$builds"/*/; do
  build=${build%/}
  name=$(basename "$build")
  what=${name%%-*}; rest=${name#*-}; arch=${rest##*-}; flavour=${rest%-*}
  windows=no
  case "$flavour" in windows) windows=yes ;; esac
  exe=; [ $windows = yes ] && exe=.exe
  case "$what" in
    core)
      servers=$(cd "$build/bin" 2>/dev/null && ls -d */ 2>/dev/null | tr -d /) || servers=
      [ -n "$servers" ] || { echo "bundle: $name has no server, skipped" >&2; continue; }
      # the plugins alone (the same for every server flavour)
      p=flwrs-plugins-$version-$flavour-$arch
      mkdir -p "$stage/$p"
      cp "$build"/packages/*.zip "$stage/$p/"
      notices_into "$stage/$p" no
      archive "$p" "$p" $windows
      for server in $servers; do
        bin=$build/bin/$server/flwrs-app$exe
        [ -f "$bin" ] || { echo "bundle: $name/$server has no server, skipped" >&2; continue; }
        # the server alone
        d=flwrs-$server-$version-$flavour-$arch
        mkdir -p "$stage/$d"
        cp "$bin" "$here/config.toml" "$stage/$d/"
        extras_into "$stage/$d" "$server" "$windows"
        notices_into "$stage/$d" no
        archive "$d" "$d" $windows
        # both: the packages installed at first start
        f=flwrs-$server-with-plugins-$version-$flavour-$arch
        mkdir -p "$stage/$f/plugins"
        cp "$bin" "$stage/$f/"
        cp "$build"/packages/*.zip "$stage/$f/plugins/"
        sed 's|^# install_dir = "plugins".*|install_dir = "plugins"   # these packages are installed (or upgraded) at start-up|' \
          "$here/config.toml" >"$stage/$f/config.toml"
        extras_into "$stage/$f" "$server" "$windows"
        notices_into "$stage/$f" no
        archive "$f" "$f" $windows
      done
      ;;
    cv)
      zip=$(ls "$build"/packages/cv-source-*.zip 2>/dev/null | head -1)
      [ -n "$zip" ] || { echo "bundle: $name has no package, skipped" >&2; continue; }
      c=flwrs-cv-source-$cv_version-$flavour-$arch
      cp "$zip" "$dist/$c.zip"
      # the notices go inside the package (unreferenced files are kept as they are)
      mkdir -p "$stage/$c"
      notices_into "$stage/$c" yes
      mv "$stage/$c/LICENSE" "$stage/$c/licenses/FLWRS_LICENSE.txt"
      (cd "$stage/$c" && zip -qr -X "$dist/$c.zip" licenses)
      ;;
  esac
done

# Multi-target plugin packages: each core build's package of a plugin
# retargeted (its programs into targets/<key>/), then merged. Targets in
# order of preference: glibc Linux before static musl (which runs anywhere
# but is the fallback), then Windows and macOS.
# target_of <flavour> <arch>: "<key> <requires JSON>"
target_of() {
  case "$1" in
    linux) echo "linux-gnu-$2"' {"libc":{"name":"glibc","min":"2.28"}}' ;;
    nix-musl) echo "linux-musl-$2 {}" ;;
    windows) echo "windows-$2 {}" ;;
    macos) echo "macos-$2 {}" ;;
    *) return 1 ;;
  esac
}
manifest_field() { unzip -p "$1" manifest.json | sed -n "s/^ *\"$2\": *\"\([^\"]*\)\".*/\1/p" | head -1; }
cores=
for f in linux nix-musl windows macos; do
  for a in x86_64 aarch64; do
    [ -d "$builds/core-$f-$a/packages" ] && cores="$cores $f/$a"
  done
done
if [ -n "${TRELLIS:-}" ] && [ "$(echo $cores | wc -w)" -ge 2 ]; then
  echo "== multi-target plugins:$cores"
  m=flwrs-plugins-$version-multi
  work=$stage/.multi
  mkdir -p "$stage/$m" "$work"
  musl=no order=
  for fa in $cores; do
    f=${fa%/*}; a=${fa#*/}
    [ "$f" = nix-musl ] && musl=yes
    set -- $(target_of "$f" "$a")
    key=$1 requires=$2
    order="$order${order:+,}$key"
    for zip in "$builds/core-$f-$a"/packages/*.zip; do
      id=$(manifest_field "$zip" id)
      if unzip -p "$zip" manifest.json | grep -q '"launch": *"remote"'; then
        # A remote plugin definition: the same on every platform.
        [ -f "$stage/$m/$(basename "$zip")" ] || cp "$zip" "$stage/$m/"
        continue
      fi
      mkdir -p "$work/$id"
      "$TRELLIS" retarget "$zip" --key "$key" --requires "$requires" --out "$work/$id" >/dev/null
    done
  done
  for d in "$work"/*/; do
    set -- "$d"*.zip
    if [ $# -ge 2 ]; then
      "$TRELLIS" merge "$@" --order "$order" --out "$stage/$m" >/dev/null 2>&1
    else
      cp "$1" "$stage/$m/"
    fi
  done
  rm -rf "$work"
  flavour=; [ $musl = yes ] && flavour=nix-musl
  notices_into "$stage/$m" no
  (cd "$stage" && zip -qr -X "$dist/$m.zip" "$m")
fi

cd "$dist"
if command -v sha256sum >/dev/null 2>&1; then sum="sha256sum"; else sum="shasum -a 256"; fi
ls | grep -v SHA256SUMS | sort | xargs $sum >SHA256SUMS
ls -l "$dist"

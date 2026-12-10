#!/bin/sh
# Turns the builds in <out>/builds/ into release artefacts in <out>/dist/:
#   core-<flavour>-<arch> (the server and plugin packages) →
#     flwrs-<version>-<flavour>-<arch>          the server alone
#     flwrs-plugins-<version>-<flavour>-<arch>  the plugin packages alone
#     flwrs-full-<version>-<flavour>-<arch>     the server with its plugins,
#                                               installed at first start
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

for build in "$builds"/*/; do
  build=${build%/}
  name=$(basename "$build")
  what=${name%%-*}; rest=${name#*-}; arch=${rest##*-}; flavour=${rest%-*}
  windows=no
  case "$flavour" in windows) windows=yes ;; esac
  exe=; [ $windows = yes ] && exe=.exe
  case "$what" in
    core)
      [ -f "$build/bin/flwrs-app$exe" ] || { echo "bundle: $name has no server, skipped" >&2; continue; }
      # the server alone
      d=flwrs-$version-$flavour-$arch
      mkdir -p "$stage/$d"
      cp "$build/bin/flwrs-app$exe" "$here/config.toml" "$stage/$d/"
      notices_into "$stage/$d" no
      archive "$d" "$d" $windows
      # the plugins alone
      p=flwrs-plugins-$version-$flavour-$arch
      mkdir -p "$stage/$p"
      cp "$build"/packages/*.zip "$stage/$p/"
      notices_into "$stage/$p" no
      archive "$p" "$p" $windows
      # both: the packages installed at first start
      f=flwrs-full-$version-$flavour-$arch
      mkdir -p "$stage/$f/plugins"
      cp "$build/bin/flwrs-app$exe" "$stage/$f/"
      cp "$build"/packages/*.zip "$stage/$f/plugins/"
      sed 's|^# install_dir = "plugins".*|install_dir = "plugins"   # these packages are installed (or upgraded) at start-up|' \
        "$here/config.toml" >"$stage/$f/config.toml"
      notices_into "$stage/$f" no
      archive "$f" "$f" $windows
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

cd "$dist"
if command -v sha256sum >/dev/null 2>&1; then sum="sha256sum"; else sum="shasum -a 256"; fi
ls | grep -v SHA256SUMS | sort | xargs $sum >SHA256SUMS
ls -l "$dist"

#!/bin/sh
# Builds release flavours and bundles them (see README.md).
#   release/release.sh [--out <dir>] [--no-sign] [--no-images] [<what>/<flavour>/<arch> ...]
# With no builds named: every flavour this host can build (all the container
# ones, plus macos on a Mac). <what> is core or cv; e.g. core/linux/aarch64,
# cv/linux-bookworm/x86_64. Containers run with podman (or docker), with
# volumes flwrs-release-{src,target,cargo,cache} kept between runs.
# SHA256SUMS is signed with minisign (the key in $FLWRS_MINISIGN_KEY, default
# ~/.minisign/minisign.key; it must match release/minisign.pub); --no-sign
# skips it (test builds). SERVER_FLAVOURS (default "single cluster") picks
# the server flavours core builds make. With podman, the glibc Linux bundles
# also become server images (image.sh, OCI archives in dist/); --no-images
# skips them.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
out=$root/target/release-dist
sign=1
images=1
key=${FLWRS_MINISIGN_KEY:-$HOME/.minisign/minisign.key}
pub=$here/minisign.pub
while [ $# -gt 0 ]; do
  case "$1" in
    --out) out=$2; shift 2 ;;
    --no-sign) sign=; shift ;;
    --no-images) images=; shift ;;
    -h|--help) sed -n '2,14p' "$0"; exit 0 ;;
    *) break ;;
  esac
done

container_builds="
core/linux/x86_64 core/linux/aarch64
core/nix-musl/x86_64 core/nix-musl/aarch64
core/windows/x86_64 core/windows/aarch64
cv/linux/x86_64 cv/linux/aarch64
cv/linux-bookworm/x86_64 cv/linux-bookworm/aarch64
cv/nix-tract/x86_64 cv/nix-tract/aarch64
cv/nix-musl/x86_64 cv/nix-musl/aarch64
cv/windows/x86_64 cv/windows/aarch64"
mac_builds="core/macos/aarch64 cv/macos/aarch64"
if [ $# -gt 0 ]; then
  builds=$*
else
  builds=$container_builds
  [ "$(uname -s)" = Darwin ] && [ "$(uname -m)" = arm64 ] && builds="$builds $mac_builds"
fi

# Check the signing set-up first, not after an hour of building.
if [ -n "$sign" ]; then
  command -v minisign >/dev/null 2>&1 || { echo "minisign isn't installed (or pass --no-sign)" >&2; exit 1; }
  [ -f "$key" ] || { echo "no minisign key at $key (minisign -G; or pass --no-sign)" >&2; exit 1; }
  [ -f "$pub" ] || { echo "no $pub: commit the public key that goes with $key" >&2; exit 1; }
fi

engine=podman
command -v podman >/dev/null 2>&1 || engine=docker
image=flwrs-release
mkdir -p "$out/builds"

need_image=
for b in $builds; do
  case "$b" in */macos/*) ;; *) need_image=1 ;; esac
done
if [ -n "$need_image" ]; then
  echo "== image $image"
  $engine build -q -t "$image" -f "$here/Containerfile" "$here" >/dev/null
  # Exactly git's view of the source (tracked, and untracked but not ignored).
  git -C "$root" ls-files -z --cached --others --exclude-standard >"$out/sources.list"
fi

for b in $builds; do
  what=${b%%/*}; rest=${b#*/}; flavour=${rest%/*}; arch=${rest#*/}
  case "$flavour" in
    macos)
      [ "$(uname -s)" = Darwin ] || { echo "$b: build it on a Mac" >&2; exit 1; }
      sh "$here/build.sh" "$what" macos "$arch" "$root" "$out/builds" "$root/target/release-build" ;;
    *)
      jobs=$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)
      $engine run --rm \
        -v "$root:/flwrs:ro" -v "$out:/out" \
        -v flwrs-release-src:/src -v flwrs-release-target:/target \
        -v flwrs-release-cargo:/usr/local/cargo/registry -v flwrs-release-cache:/root/.cache \
        -e CARGO_BUILD_JOBS="$jobs" -e SERVER_FLAVOURS="${SERVER_FLAVOURS:-single cluster}" \
        "$image" sh -c "rsync -a --delete --from0 --files-from=/out/sources.list /flwrs/ /src/ \
          && sh /src/release/build.sh $what $flavour $arch /src /out/builds /target" ;;
  esac
done

# Third-party notices: the Rust crates (cargo-about) and the web UI's npm
# packages, from the synced sources.
if [ -n "$need_image" ]; then
  echo "== notices"
  mkdir -p "$out/notices"
  $engine run --rm -v flwrs-release-src:/src -v "$out:/out" \
    -v flwrs-release-cargo:/usr/local/cargo/registry "$image" sh -c \
    "cd /src && cargo about generate -c release/about.toml --workspace --all-features release/about.hbs -o /out/notices/rust.html \
     && (cd app/web && npm ci --silent >/dev/null) && node release/web-licenses.mjs app/web >/out/notices/web.txt"
fi

# trellis for this machine: the multi-target plugin bundle (bundle.sh).
echo "== trellis (host)"
cargo build --release -q -p flwrs-trellis --manifest-path "$root/Cargo.toml" --target-dir "$root/target/release-host"
TRELLIS="$root/target/release-host/release/flwrs-trellis" sh "$here/bundle.sh" "$root" "$out"
[ -n "$images" ] && sh "$here/image.sh" "$root" "$out"

if [ -n "$sign" ]; then
  echo "== signing SHA256SUMS"
  version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' "$root/Cargo.toml")
  minisign -S -s "$key" -m "$out/dist/SHA256SUMS" -t "flwrs $version release checksums"
  # The signature must check out against the published key.
  minisign -V -p "$pub" -m "$out/dist/SHA256SUMS" >/dev/null || {
    echo "the signature doesn't match $pub: wrong key?" >&2; exit 1; }
fi

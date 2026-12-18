#!/bin/sh
# Builds the server images from the release artefacts in <out>/dist/: for
# each server flavour (single, cluster) whose glibc Linux bundles with
# plugins are there (flwrs-<server>-with-plugins-<version>-linux-<arch>.tar.gz),
# one image per architecture under a multi-arch manifest, saved as an OCI
# archive: <out>/dist/flwrs-<server>-<version>-image.oci.tar (named
# flwrs-<server>:<version> inside; load it with `podman load` or
# `skopeo copy oci-archive:… docker://…`). SHA256SUMS is written again.
# Needs podman. Nothing is pushed to a registry.
#   image.sh <flwrs checkout> <out>
set -eu
root=$1 out=$2
dist=$out/dist
here=$(cd "$(dirname "$0")" && pwd)
version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' "$root/Cargo.toml")
command -v podman >/dev/null 2>&1 || { echo "image: podman isn't installed, no images" >&2; exit 0; }
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

made=
for server in single cluster; do
  bundles=$(ls "$dist"/flwrs-$server-with-plugins-$version-linux-*.tar.gz 2>/dev/null) || continue
  [ -n "$bundles" ] || continue
  name=flwrs-$server:$version
  echo "== image $name"
  podman manifest rm "$name" >/dev/null 2>&1 || true
  podman manifest create "$name" >/dev/null
  for tgz in $bundles; do
    arch=${tgz%.tar.gz}; arch=${arch##*-}
    case "$arch" in x86_64) platform=linux/amd64 ;; aarch64) platform=linux/arm64 ;; *) continue ;; esac
    ctx=$stage/$server-$arch
    mkdir -p "$ctx/data"
    tar -C "$ctx" -xzf "$tgz"
    mv "$ctx/flwrs-$server-with-plugins-$version-linux-$arch" "$ctx/bundle"
    # The image has its own config (/etc/flwrs/config.toml).
    rm -f "$ctx/bundle/config.toml"
    cp "$here/image/Containerfile" "$here/image/config.toml" "$ctx/"
    podman build -q --platform "$platform" --format docker \
      --build-arg VERSION="$version" --build-arg FLAVOUR="$server" \
      --manifest "$name" "$ctx" >/dev/null
    echo "   $platform"
  done
  archive=$dist/flwrs-$server-$version-image.oci.tar
  rm -f "$archive"
  podman manifest push -q --all "$name" "oci-archive:$archive:$name"
  made=1
done
[ -n "$made" ] || { echo "image: no glibc Linux bundles with plugins in $dist, no images" >&2; exit 0; }

cd "$dist"
if command -v sha256sum >/dev/null 2>&1; then sum="sha256sum"; else sum="shasum -a 256"; fi
ls | grep -v SHA256SUMS | sort | xargs $sum >SHA256SUMS

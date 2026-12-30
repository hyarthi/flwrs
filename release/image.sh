#!/bin/sh
# Builds the server images from release artefacts, for one architecture:
#   image.sh <folder with the artefacts> <x86_64|aarch64> [<server> ...]
#     flwrs:<version>-single, flwrs:<version>-cluster   Debian, from the glibc bundles
#     flwrs:<version>-edge                              Alpine, from the static musl bundle
#     flwrs-operator:<version>                          Alpine, the Kubernetes operator (<server>: operator)
# from flwrs-<server>-<version>-<linux|nix-musl>-<arch>.tar.gz, without
# plugins. They stay in this machine's podman or docker (RELEASE_ENGINE picks
# one). With PUSH_TO=<repository> (docker with buildx, logged in) each is also
# pushed there (the operator's to <repository>-operator), by its digest alone, which goes to <folder>/digests/<server>-<arch>:
# the publishing workflow then gives the tags, once every image was tested.
set -eu
dist=$(cd "$1" && pwd) arch=$2
shift 2
[ $# -gt 0 ] || set -- edge single cluster operator
here=$(cd "$(dirname "$0")" && pwd)/image
engine=${RELEASE_ENGINE:-}
if [ -z "$engine" ]; then
  engine=podman
  command -v podman >/dev/null 2>&1 || engine=docker
fi
case "$arch" in
  x86_64) platform=linux/amd64 ;;
  aarch64) platform=linux/arm64 ;;
  *) echo "image: unknown architecture: $arch" >&2; exit 2 ;;
esac
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
alpine=docker.io/library/alpine:3.25

for server in "$@"; do
  file=Containerfile suffix= tag=-$server
  case "$server" in
    operator) flavour=nix-musl base=$alpine file=operator.Containerfile suffix=-operator tag= ;;
    edge) flavour=nix-musl base=$alpine ;;
    single|cluster) flavour=linux base=docker.io/library/debian:trixie-slim ;;
    *) echo "image: unknown server flavour: $server" >&2; exit 2 ;;
  esac
  # A version starts with a digit: not the bundles with plugins.
  tgz=$(ls "$dist"/flwrs-"$server"-[0-9]*-"$flavour-$arch".tar.gz)
  [ "$(echo "$tgz" | wc -l)" -eq 1 ] || { echo "image: more than one version in $dist" >&2; exit 1; }
  name=$(basename "$tgz" .tar.gz)
  version=${name#"flwrs-$server-"}; version=${version%"-$flavour-$arch"}
  ctx=$stage/$server
  mkdir -p "$ctx/data"
  tar -C "$ctx" -xzf "$tgz"
  mv "$ctx/$name" "$ctx/bundle"
  cp "$here/$file" "$ctx/Containerfile"
  certs=
  if [ "$server" != operator ]; then
    certs="--build-arg CERTS=$alpine"
    # The image has its own config (/etc/flwrs/config.toml).
    rm -f "$ctx/bundle/config.toml"
    mkdir "$ctx/bundle/plugins"
    cp "$here/healthcheck.sh" "$ctx/bundle/"
    cp "$here/config.toml" "$ctx/"
  fi
  with_args() {
    "$@" --platform "$platform" -f "$ctx/Containerfile" \
      --build-arg BASE="$base" --build-arg VERSION="$version" --build-arg FLAVOUR="$server" $certs
  }
  echo "== flwrs$suffix:$version$tag ($platform)"
  case "$engine" in
    podman) with_args podman build -q --pull=newer --format docker -t "localhost/flwrs$suffix:$version$tag" "$ctx" ;;
    *) with_args docker buildx build -q --pull --load --provenance=false -t "flwrs$suffix:$version$tag" "$ctx" ;;
  esac
  if [ -n "${PUSH_TO:-}" ]; then
    mkdir -p "$dist/digests"
    with_args docker buildx build -q --provenance=false \
      --output "type=image,name=$PUSH_TO$suffix,push-by-digest=true,name-canonical=true,push=true" \
      --metadata-file "$ctx/pushed.json" "$ctx"
    sed -n 's/^ *"containerimage.digest": *"\(sha256:[0-9a-f]*\)".*/\1/p' "$ctx/pushed.json" >"$dist/digests/$server-$arch"
    [ -s "$dist/digests/$server-$arch" ] || { echo "image: no digest for $server" >&2; exit 1; }
  fi
done

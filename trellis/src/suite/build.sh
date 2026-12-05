#!/bin/sh
# Builds the server and every plugin package from a flwrs checkout.
#   build.sh <flwrs checkout> <out folder> <target folder>
# Inside the build container (/flwrs, /out, /target) or natively. The server
# is the edge flavour; each build has its own target folder, since feature
# sets differ.
set -eu
src=$1 out=$2 target=$3
features=${BENCH_SERVER_FEATURES:-edge}
plugins=${BENCH_PLUGINS:-"accumulator cv_source http_push_sink http_sink http_source mqtt_sink mqtt_source script_transform ticker ws_push_sink ws_sink ws_source"}
cd "$src"
mkdir -p "$out/bin" "$out/packages"
echo "== server ($features)"; date
CARGO_TARGET_DIR="$target/server" cargo build --release -p flwrs-app \
  --no-default-features --features "$features"
cp "$target/server/release/flwrs-app" "$out/bin/"
# trellis once (it then builds each plugin, in release, in the plugin's own
# target folder).
echo "== trellis"; date
CARGO_TARGET_DIR="$target/trellis" cargo build -p flwrs-trellis
trellis="$target/trellis/debug/flwrs-trellis"
for p in $plugins; do
  echo "== $p"; date
  CARGO_TARGET_DIR="$target/$p" "$trellis" package "plugins/$p" --out "$out/packages"
done
echo "== done"; date

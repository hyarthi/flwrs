#!/usr/bin/env bash
# Compiles and lints the crates with feature sets a workspace build doesn't
# cover: each feature on its own, and the server's build flavours.
#
#   ci/features.sh [server|libraries|kit|plugins …]    (default: all)
#
# Builds go to target/matrix (the `matrix` profile); warnings are errors.
set -euo pipefail
cd "$(dirname "$0")/.."

failed=()
# `lint <crate> [<features>]`: without its default features, plus these.
lint() {
    local crate=$1 features=${2:-}
    echo "== $crate: ${features:-no features}"
    cargo clippy --quiet --locked --profile matrix -p "$crate" --all-targets --no-default-features \
        ${features:+--features "$features"} -- -D warnings || failed+=("$crate [$features]")
}

# The features a crate's manifest declares, but `default`.
features_of() {
    cargo metadata --format-version 1 --no-deps --locked | python3 -c '
import json, sys
crate = next(p for p in json.load(sys.stdin)["packages"] if p["name"] == sys.argv[1])
print("\n".join(sorted(f for f in crate["features"] if f != "default")))' "$1"
}

each() {
    lint "$1"
    for f in $(features_of "$1"); do lint "$1" "$f"; done
}

for group in ${@:-server libraries kit plugins}; do
    case $group in
    server) each flwrs-app; lint flwrs-app "otel,telemetry-file" ;;
    libraries) each flwrs-core; each flwrs-types; each flwrs-plugin ;;
    kit) each flwrs-plugin-kit ;;
    plugins)
        each flwrs-codec
        lint flwrs-http-source
        for p in source sink transform; do lint "flwrs-serial-$p"; lint "flwrs-serial-$p" tls; done
        # The vision source needs a runtime: the release's sets.
        lint flwrs-cv-source tract,lua
        lint flwrs-cv-source tract,ort,lua
        ;;
    *) echo "unknown group '$group'" >&2; exit 2 ;;
    esac
done
if [ ${#failed[@]} -gt 0 ]; then
    printf 'failed: %s\n' "${failed[@]}" >&2
    exit 1
fi

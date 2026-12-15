#!/bin/sh
# Stands in for cargo (as $CARGO) so that trellis and the server build go
# through cargo-zigbuild or cargo-xwin without knowing about them:
#   RELEASE_BUILD=zigbuild|xwin|cargo   how `cargo build` runs
#   RELEASE_GLIBC=2.28                  (zigbuild) the glibc a gnu target links against
# Everything but `build` goes to cargo as it is.
set -eu
real=${RELEASE_REAL_CARGO:-cargo}
if [ "${1:-}" != build ]; then
  exec "$real" "$@"
fi
shift
case "${RELEASE_BUILD:-cargo}" in
  cargo) exec "$real" build "$@" ;;
  xwin)
    # (aarch64: the image's clang shim, release/clang-shim.sh, lets ring build;
    # only the MQTT plugins still bring it, through rumqttc.)
    exec "$real" xwin build "$@" ;;
  zigbuild)
    # The image's cross gcc settings (for the plain cargo builds) would win
    # over zig's and link against the image's own glibc.
    for t in x86_64 aarch64; do
      T=$(echo "$t" | tr a-z A-Z)
      unset "CARGO_TARGET_${T}_UNKNOWN_LINUX_GNU_LINKER" "CC_${t}_unknown_linux_gnu" \
        "CXX_${t}_unknown_linux_gnu" "AR_${t}_unknown_linux_gnu"
    done
    # zig takes the glibc version as a suffix of a gnu target; the output
    # folder stays target/<triple>/.
    if [ -n "${RELEASE_GLIBC:-}" ]; then
      n=$#
      i=0
      prev=
      for a in "$@"; do
        i=$((i + 1))
        if [ "$prev" = --target ] && [ "${a%-gnu}" != "$a" ]; then
          a="$a.$RELEASE_GLIBC"
        fi
        set -- "$@" "$a"
        prev=$a
      done
      shift "$n"
    fi
    exec "$real" zigbuild "$@" ;;
  *) echo "cargo-wrap: unknown RELEASE_BUILD ${RELEASE_BUILD}" >&2; exit 2 ;;
esac

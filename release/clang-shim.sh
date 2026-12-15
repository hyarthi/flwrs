#!/bin/sh
# /usr/local/bin/clang in the release image. cargo-xwin links its clang-cl to
# the first clang on PATH, and hands C builds clang-cl's flags (/imsvc <dir>);
# ring (still in the MQTT plugins, through rumqttc) compiles aarch64 Windows
# code with plain clang, which doesn't take
# them. As clang-cl this runs clang in cl mode; as clang it turns /imsvc into
# -isystem. Everything else goes to clang as it is.
real=/usr/bin/clang
case "$(basename "$0")" in
  clang-cl*) exec "$real" --driver-mode=cl "$@" ;;
esac
for a in "$@"; do
  shift
  if [ "$a" = /imsvc ]; then set -- "$@" -isystem; else set -- "$@" "$a"; fi
done
exec "$real" "$@"

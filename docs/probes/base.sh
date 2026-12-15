#!/bin/sh
# flwrs base probe for Linux, the BSDs and macOS (POSIX sh).
# Reports libraries (pkg-config), accelerators (CUDA, ROCm) and devices
# (cameras, serial ports, GPU render nodes) in the probe format, version 1
# (docs/probes.md). Every check is optional: what's missing is left out.
# Edit LIBRARIES to look for others.

LIBRARIES="gstreamer-1.0 gstreamer-app-1.0 gstreamer-video-1.0 libcamera
opencv4 libva libv4l2 libusb-1.0 libudev openssl onnxruntime openblas
libavcodec"

# A JSON string: backslashes and quotes escaped, control characters dropped.
str() {
    printf '"%s"' "$(printf '%s' "$1" | tr -d '\000-\037' | sed 's/\\/\\\\/g; s/"/\\"/g')"
}

# Members of a JSON object or array, comma-separated.
libs=""
devs=""
accs=""
warnings=""
add() { # add <var> <json member>
    eval "cur=\$$1"
    if [ -z "$cur" ]; then eval "$1=\$2"; else eval "$1=\"\$cur,\$2\""; fi
}

# Libraries.
if command -v pkg-config >/dev/null 2>&1; then
    for lib in $LIBRARIES; do
        v=$(pkg-config --modversion "$lib" 2>/dev/null) && [ -n "$v" ] &&
            add libs "$(str "$lib"):$(str "$v")"
    done
else
    add warnings "$(str "pkg-config isn't installed: no libraries reported")"
fi

# Accelerators.
if command -v nvidia-smi >/dev/null 2>&1; then
    v=$(nvidia-smi 2>/dev/null | sed -n 's/.*CUDA Version: *\([0-9.]*\).*/\1/p' | head -n 1)
    [ -n "$v" ] && add accs "$(str cuda):$(str "$v")"
    n=$(nvidia-smi -L 2>/dev/null | grep -c '^GPU')
    [ "${n:-0}" -gt 0 ] && add accs "$(str nvidia-gpu):$(str "$n")"
fi
if [ -r /opt/rocm/.info/version ]; then
    v=$(sed -n '1s/[^0-9.].*//p' /opt/rocm/.info/version)
    [ -n "$v" ] && add accs "$(str rocm):$(str "$v")"
fi

# Devices.
device() { # device <class> <name> [label]
    if [ -n "$3" ]; then
        add devs "{\"class\":$(str "$1"),\"name\":$(str "$2"),\"label\":$(str "$3")}"
    else
        add devs "{\"class\":$(str "$1"),\"name\":$(str "$2")}"
    fi
}
for dev in /dev/video*; do
    [ -c "$dev" ] || continue
    sys=/sys/class/video4linux/${dev#/dev/}
    # A camera's first node captures; the others carry metadata.
    if [ -r "$sys/index" ] && [ "$(cat "$sys/index")" != 0 ]; then continue; fi
    label=""
    [ -r "$sys/name" ] && label=$(cat "$sys/name")
    device camera "$dev" "$label"
done
for dev in /dev/ttyUSB* /dev/ttyACM* /dev/ttyAMA* /dev/ttyS[0-9]* /dev/cu.usb* /dev/cuaU*; do
    [ -c "$dev" ] || continue
    case "$dev" in
    /dev/ttyS*)
        # Fixed UARTs are always listed; only those with a port behind them.
        t=/sys/class/tty/${dev#/dev/}/device/driver
        [ -e "$t" ] || continue
        case "$(readlink "$t")" in *serial8250*) continue ;; esac
        ;;
    esac
    device serial "$dev"
done
for dev in /dev/dri/renderD*; do
    [ -c "$dev" ] && device gpu "$dev"
done

printf '{"version":1,"capabilities":{"libraries":{%s},"accelerators":{%s},"devices":[%s]},"warnings":[%s]}\n' \
    "$libs" "$accs" "$devs" "$warnings"

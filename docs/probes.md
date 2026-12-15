# Probes

A **probe** is a small program that tells a flwrs server what its machine offers beyond what the server finds out itself: libraries, accelerators, devices, labels. Plugin packages with a build per kind of machine ([targets](plugin-spec.md#21-targets-a-build-per-machine)) are matched against the result, so a probe is how a machine says "this one has CUDA 12.4" or "GStreamer 1.22 is installed".

The server detects on its own: the OS, the architecture, the C library and its version (Linux), the CPU's features and its cores. Everything else comes from the configuration (`[capabilities]`, see [configuration](configuration.md#capabilities)) and from probes. `GET /api/server/capabilities` shows the result, where each part came from, and each probe's last run; so does the web UI's server page (its Capabilities tab, which also lists, uploads and deletes uploaded probes; `GET /api/server/capabilities/settings` says whether uploads are on).

## Where probes come from

| Source | Set up by | Runs |
|---|---|---|
| A folder, `[capabilities] probes_dir` | The operator | At start, and whenever probes run |
| A plugin package's `probes` ([spec](plugin-spec.md#22-probes)) | The plugin's author | At the package's upload (before its target is chosen), then with the others while it's installed |
| Uploads, `PUT /api/probes/{name}` (`[capabilities] allow_probe_upload`, off by default) | An admin, through the API | Kept in the main database, so every server sharing it runs them |

Probes run again when plugins or uploaded probes change (in a cluster, on any instance: the change feed tells the others), on `POST /api/server/capabilities/probe`, every `[capabilities] probe_every` if set, and a plugin's own probe every `interval_s` if it asks.

What's known first wins: the server's own findings, then the configuration, then probes in the order above (a folder's by file name). A later probe reporting another value for something already known is listed as a **clash** and ignored. A probe that fails, times out or prints something that isn't a report adds nothing; its error is shown with the capabilities.

## Writing a probe

A probe is any program, or a script:

- `.sh`: run with `sh` (not on Windows). Write POSIX shell: on many Linux systems `sh` is dash, not bash.
- `.ps1`: run with PowerShell (on Windows only, `powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File …`). Target Windows PowerShell 5.1, which every Windows has.
- Anything else is started as a program.

It runs:

- with a **clean environment**: only `PATH` (and on Windows `SystemRoot`, `windir`, `PATHEXT`) are kept, plus `FLWRS_PROBE_FORMAT=1`, the report version the server reads;
- in an **empty working folder** of its own, removed afterwards;
- as the **server's user**, so it sees what plugins will see;
- within `[capabilities] probe_timeout` (10 s by default), after which it's stopped.

It prints **one JSON object** on standard output, at most 1 MiB, and exits 0. Standard error is shown only when it fails.

```json
{
  "version": 1,
  "capabilities": {
    "libraries":    { "gstreamer-1.0": "1.22.0", "libcamera": "0.3.0" },
    "accelerators": { "cuda": "12.4", "nvidia-gpu": 2 },
    "devices": [
      { "class": "camera", "name": "/dev/video0", "label": "HD Pro Webcam C920" },
      { "class": "serial", "name": "/dev/ttyUSB0" }
    ],
    "labels": { "gpu-model": "rtx-4090" }
  },
  "warnings": ["no NPU driver loaded"]
}
```

| Key | Meaning |
|---|---|
| `version` | `1`. A report of another version is refused, so a probe may print the version `FLWRS_PROBE_FORMAT` names. |
| `capabilities.libraries` | Name → version. Targets require a minimum (`"gstreamer-1.0": "1.20"`) or any (`"*"`). Use the names `pkg-config` knows where there's one. |
| `capabilities.accelerators` | The same, for accelerators: a runtime and its version (`cuda`, `rocm`, `openvino`, …), or a count. |
| `capabilities.devices` | Devices nodes may use: `class` (`camera`, `serial`, `gpu`, …, the classes plugins claim devices by), `name` (as a node's settings name it: `/dev/video0`, `COM3`), an optional `label` for people. |
| `capabilities.labels` | Key → value, matched exactly by targets' `labels`. |
| `warnings` | Notes shown with the probe's run. |

All sections are optional. Names are 1 to 128 of `A-Z a-z 0-9 . _ + - /`; values are 1 to 256 characters (in `libraries` and `accelerators`, numbers are read as text and `true` as `*`). Versions compare as dotted numbers, missing parts being 0, and a suffix is ignored (`2.35+deb12` meets `2.35`). A section the server doesn't know is kept and shown, but matches nothing. Up to 1 024 entries per section and 4 096 devices.

Report **facts about the machine**, not decisions: what's installed and what's attached. A probe that a plugin brings applies to every plugin, so a plugin's probe shouldn't report that "this plugin works here"; it should report the library or driver the plugin needs, which its targets then require.

Keep probes **fast and harmless**: they run at every start and install. Don't open devices exclusively (a camera in use by a node must stay usable), don't change anything, and prefer reading `/sys`, `pkg-config`, a tool's `--version`, or a registry key over starting heavy programs.

## The base probes

Two ready-made probes report the common cases; copy them into `[capabilities] probes_dir` and edit them as needed:

- [`probes/base.sh`](probes/base.sh) (Linux, the BSDs, macOS): libraries known to `pkg-config` from a list at its top (GStreamer, libcamera, OpenCV, VA-API, libusb, OpenSSL, ONNX Runtime, …), CUDA (`nvidia-smi`: `cuda` and `nvidia-gpu`, the GPU count) and ROCm (`rocm`), cameras (`/dev/video*`, only each camera's capture node, labelled from `/sys`), serial ports (`/dev/ttyUSB*`, `ttyACM*`, `ttyAMA*`, UARTs with a port behind them, macOS `cu.usb*`, FreeBSD `cuaU*`) and GPU render nodes (`/dev/dri/renderD*`, class `gpu`).
- [`probes/base.ps1`](probes/base.ps1) (Windows): CUDA (`nvidia-smi`), cameras (by their names in Windows' device list) and serial ports (`COM…`, labelled with the device behind them).

```sh
mkdir -p /etc/flwrs/probes && cp docs/probes/base.sh /etc/flwrs/probes/
# config.toml: [capabilities] probes_dir = "/etc/flwrs/probes"
curl -s -X POST -H "Authorization: Bearer $KEY" http://localhost:8080/api/server/capabilities/probe
```

To try a probe by hand, run it the way the server does: `env -i PATH="$PATH" FLWRS_PROBE_FORMAT=1 sh base.sh`.

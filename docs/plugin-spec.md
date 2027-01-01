# flwrs plugin specification

How a flwrs plugin is packaged, described and started: the **package** (a ZIP), its **manifest**, the **node settings** a plugin takes (its launch-args schema), and the **launch contract** (what a local plugin gets when the server starts it). It applies to plugins in any language.

What a plugin says to the hub once it runs (framing, messages, lifecycle, delivery) is the [plugin protocol](protocol.md). The two documents together are the whole contract; the Rust SDK ([`flwrs-plugin`](https://crates.io/crates/flwrs-plugin)) is one implementation of it.

The key words MUST, MUST NOT, SHOULD and MAY are used as in RFC 2119.

## 1. Packages

A plugin is installed as a ZIP with `manifest.json` at its root, the executable it names, and the files the manifest and the launch-args schema reference. Anything else (libraries, models, assets) is optional.

```
script-transform-0.1.0-linux-x86_64.zip
├── manifest.json
├── bin/flwrs-script-transform
├── schema/launch_args.json     JSON Schema of a node's settings
├── schema/out.json             payload schema(s), by plugin type
├── types/script.d.lua          definitions for a code field's editor (optional)
├── templates/script.lua        a template an editor fills an empty field with (optional)
├── ui/script.svg               icon (optional)
└── README.md                   help text (optional)
```

The server refuses a package that has:

- an absolute path, a `..` component, a Windows drive letter or a backslash in an entry name;
- a symbolic link, or anything but regular files and folders;
- two entries with the same path;
- a top-level entry named **`config`** (the name of a node's folder for the files the server provides, [section 5.3](#53-the-node-folder));
- more entries, more unpacked bytes or a higher compression ratio than the server allows (by default 10 000 entries, 1 GiB, 200:1 for entries over 1 MiB);
- a manifest that fails the rules below, or a referenced file that's missing.

The programs (the executable, the configurator's, the probes', and each target's) are made executable when the package is unpacked; other permissions aren't kept. `flwrs-trellis package` builds a package and runs these checks.

A package built for one platform names it in `platforms`. A package with a build per platform (manifest version 3, [section 2.1](#21-targets-a-build-per-machine)) keeps each build in a folder of its own, and the files every build shares at the root:

```
script-transform-0.1.0-multi.zip
├── manifest.json
├── schema/…, ui/…, README.md                 shared
├── probes/gpu.sh                             a probe (optional)
└── targets/
    ├── linux-x86_64-gnu/bin/flwrs-script-transform
    ├── linux-aarch64-musl/bin/flwrs-script-transform
    └── windows-x86_64/bin/flwrs-script-transform.exe
```

## 2. The manifest

`manifest.json`, version 3 (the current one; it adds `targets` and `probes` to version 2, [section 2.1](#21-targets-a-build-per-machine)):

```json
{
  "manifest_version": 3,
  "id": "script-transform",
  "name": "Script",
  "version": "0.1.0",
  "type": "TRANSFORM",
  "description": "Runs a Lua function on each event.",
  "executable": "bin/flwrs-script-transform",
  "platforms": ["linux-x86_64"],
  "launch_args_schema": "schema/launch_args.json",
  "launch_args_style": "flags",
  "payload_schemas": {
    "in":  { "from_launch_args": "/schemas/in" },
    "out": { "from_launch_args": "/schemas/out", "default": "schema/out.json" }
  },
  "runtime_defaults": { "init_timeout_ms": 20000 },
  "ui": { "icon": "ui/script.svg", "categories": ["Transform", "Scripting"], "color": "#4f7cff", "docs": "README.md" }
}
```

| Field | Required | Meaning |
|---|---|---|
| `manifest_version` | yes | `3`. Version 2 is still read: the same, without `targets` and `probes` ([section 2.1](#21-targets-a-build-per-machine)). Version 1 manifests are still read: they have no `ui`, no per-node payload schemas, and their launch-args schema's annotations ([section 3](#3-node-settings-the-launch-args-schema)) are ignored. |
| `id` | yes | `^[a-z0-9][a-z0-9_-]{0,63}$`. Unique on a server. |
| `name`, `version` | yes | A display name, and a semantic version (`1.2.3`, optionally `-pre` / `+build`). The plugin MUST report this version in `Initialize`. |
| `type` | yes | `SOURCE`, `SINK` or `TRANSFORM`. |
| `description` | no | Free text. |
| `launch` | no | `remote`: a **remote plugin definition** ([section 4.2](#42-remote-plugin-definitions)), a plugin that runs elsewhere and that the server only describes. Absent: the package has an executable, and its nodes may be local or remote. Version 2 only. |
| `executable` | yes, unless `launch` is `remote` or every target names its own | A path in the package: a native binary, or a script with a shebang. On Windows it needs its extension (`bin/plugin.exe`; `cargo trellis package` adds it for Windows targets). In a package with `targets`, a path inside each target's folder. A remote plugin definition has none. |
| `platforms` | no | `<os>-<arch>` (`linux-x86_64`, `linux-aarch64`, `macos-aarch64`, `windows-x86_64`, …): the platforms the package runs on. The upload fails on another platform. Omit it for packages that run anywhere. Not with `targets`, whose `requires` say where each build runs (a version 3 package with probes but one build names its platform here). |
| `targets` | no | Version 3: a build of the programs per kind of machine, in order of preference ([section 2.1](#21-targets-a-build-per-machine)). |
| `probes` | no | Version 3: programs in the package that report what the machine offers, for choosing a target ([section 2.2](#22-probes)). |
| `launch_args_schema` | no | A JSON Schema (draft 2020-12) of a node's settings. External `$ref`s aren't resolved. |
| `launch_args_style` | no | `flags` (default; a node's settings are a JSON object) or `positional` (a list of strings, passed as they are; no annotations). |
| `payload_schemas` | by type | `in` for a SINK, `out` for a SOURCE, both for a TRANSFORM. Each is either a path to a `SchemaDefinition` in proto3 JSON (`{"fields": [{"key": "url", "type": "STRING"}]}`), or `{"from_launch_args": "<JSON pointer>", "default": "<path>"?}`: the node's own schema, from its settings ([section 3.5](#35-per-node-payload-schemas)). The plugin MUST declare exactly the schemas in effect in `Initialize`. |
| `runtime_defaults` | no | Defaults for the node's runtime settings (timeouts, restarts, queue, delivery, `is_critical_path`, the flow limits `credit_window` / `credit_bytes` / `max_unacked_bytes`, `requests`: what a node usually needs, `{"cpu": 0.5, "memory_bytes": 268435456}`, which a cluster sets aside for it on an instance); same keys as a node's `config.runtime`, but for `queue.store` and `allow_lossy_moves` (the server's and the scene's choices). `is_critical_path` says whether a node of this plugin is critical unless the user changes it (default `false`). When a critical node fails for good, the scene goes to `FAILED`. Any other failed node is marked `FAILED` and taken offline: producers stop routing to it, what's queued for it is kept, the scene runs on, and the next reload relaunches it. |
| `threads` | no | How the plugin takes a **core count**: `{"via": "arg" \| "env", "name", "value"?}`, e.g. `{"via": "arg", "name": "threads"}` (the Rust SDK's `--threads`), `{"via": "env", "name": "GOMAXPROCS"}`, or `{"via": "env", "name": "JAVA_TOOL_OPTIONS", "value": "-XX:ActiveProcessorCount={n}"}` (`value` is a template, default `{n}`). See [section 5.5](#55-the-thread-count). A name a launch arg also uses, a bootstrap argument, or an `FLWRS_*` variable is refused. |
| `configurator` | no | `{"executable", "fields"}`: a program in the package that sets some of a node's settings from its others, e.g. an out schema derived from an OpenAPI document ([section 3.6](#36-configured-settings-the-configurator)). A remote plugin definition gives only `fields` (its nodes' endpoints run it, [section 4.1](#41-configuring-a-remote-node)). Version 2 and later. |
| `state` | no | Whether its nodes keep state, and where: on the server, in a store of the plugin's own, or in the node's folder ([section 2.3](#23-state)). Version 2 and later. |
| `slots` | no | `true`: with state on the server, its nodes split it by slots (capability `SLOTS`), so they can be in a scene that several servers of a cluster run at once ([section 2.3](#23-state)). Default `false`. Version 2 and later. |
| `partitioning` | no | A source's: where its nodes run in a scene that several servers of a cluster run at once, when the node doesn't say (`config.partition.run`): `"one_host"` (the default: on one server only; a camera, a timer, a change stream), `"every_host"` (on each: each gets its own share of the input, as an HTTP server behind a load balancer or a shared MQTT subscription does), or `"filtered"` (on each, every one seeing the same input, and each emitting only the events of its slots, by the node's key: [protocol, section 24](protocol.md#24-slots-capability-slots); a node without a key runs on one server). Version 2 and later. |
| `shares_input` | no | A source's, with `partitioning` `"one_host"` or absent: which nodes can share their input when they're run on several servers after all (`config.partition.run`, a cool scene's replicas): `{"setting": "/mode", "values": ["core", "jetstream"], "or_unset": true}`. `setting` is a JSON pointer into the node's settings, `values` those that match (written as in `state.values`), `or_unset` whether a node that leaves the setting out matches (default `false`). `"every_host"` says it of every node. Version 2 and later. |
| `filter_keys` | no | With `"partitioning": "filtered"`: the kinds of key the plugin can filter by, `"fields"` (dot paths, `SlotClaim.key`) and `"template"` (`SlotClaim.key_template`, rendered as [protocol, section 7.2](protocol.md#72-metadata) says; the Rust SDK's `key-template` feature). Default `["fields"]`. A node keyed another way (a template the plugin can't render, a Lua key) runs on one server. |
| `ui` | no | How a UI presents the plugin: `icon` (an `.svg` or `.png` in the package), `categories` (free tags, 1 to 64 characters, no duplicates), `color` (`#RRGGBB`), `docs` (a Markdown file in the package). |
| `x-…` | no | Top-level fields starting with `x-` are ignored, with a warning at upload. Any other unknown field is an error. |

### 2.1 Targets: a build per machine

A plugin compiled for each platform (or for a library, an accelerator, a CPU feature) can ship every build in one package. Each **target** is a folder of programs and what a machine needs to run them; the server runs the **first** target its machine meets, so list the fastest or most specific first and the most portable last:

```json
{
  "manifest_version": 3,
  "id": "detector",
  "executable": "bin/detector",
  "configurator": { "executable": "bin/detector-config", "fields": ["out_schema"] },
  "targets": [
    { "key": "linux-x86_64-cuda", "dir": "targets/linux-x86_64-cuda",
      "requires": { "os": "linux", "arch": "x86_64", "libc": { "name": "glibc", "min": "2.35" },
                    "accelerators": { "cuda": "12" } } },
    { "key": "linux-x86_64", "dir": "targets/linux-x86_64",
      "requires": { "os": "linux", "arch": "x86_64", "cpu_features": ["avx2"] } },
    { "key": "windows-x86_64", "dir": "targets/windows-x86_64",
      "requires": { "os": "windows", "arch": "x86_64" },
      "executable": "bin/detector.exe", "configurator": "bin/detector-config.exe" }
  ]
}
```

| Field | Required | Meaning |
|---|---|---|
| `key` | yes | `^[a-z0-9][a-z0-9_.-]{0,63}$`, unique in the package. |
| `dir` | yes | The target's folder, below the package root. Folders of two targets mustn't contain each other, and none may be `config`. |
| `requires` | no | What a machine needs (below); every key given must hold. Empty: any machine. |
| `executable` | no | The target's executable, relative to `dir`, when it isn't the manifest's `executable` (e.g. a Windows build's `.exe`). |
| `configurator` | no | Its configurator's executable, relative to `dir`, when it isn't the manifest's `configurator.executable`. Only with a manifest `configurator`. |

`requires`:

| Key | Meaning |
|---|---|
| `os`, `arch` | As Rust names them: `linux`, `macos`, `windows`, `freebsd`, …; `x86_64`, `aarch64`, `arm`, `riscv64`, … |
| `libc` | `{"name": "glibc" \| "musl", "min": "2.35"?}`: the machine's C library (Linux), and the oldest version that works. |
| `cpu_features` | Features the CPU must have, as Rust names them: x86_64 `sse4.2`, `popcnt`, `avx`, `avx2`, `fma`, `f16c`, `bmi2`, `avx512f`, `avx512vnni`, …; aarch64 `neon`, `dotprod`, `i8mm`, `bf16`, `sve`, `sve2`, …. |
| `libraries` | Name → oldest version (`"gstreamer-1.0": "1.20"`), or `"*"` for any. Found by probes or declared by the operator. |
| `accelerators` | The same, for accelerators (`"cuda": "12"`, `"rocm": "*"`). |
| `labels` | Key → value the machine must carry (`[capabilities] labels`, `[cluster] labels`, probes). |

Versions compare as dotted numbers, missing parts being 0 (`12` meets `12.0`); a suffix (`2.35+deb12`, `1.22.0-rc1`) is ignored. What a machine offers is the server's **capabilities**: what it finds itself (OS, architecture, libc, CPU features, cores), what its configuration declares, and what probes report ([probes](probes.md); `GET /api/server/capabilities` shows them).

- **Choosing:** the server picks the target when it starts a node, the configurator, or a pre-flight check, so a machine whose capabilities change (a library installed, a probe re-run) picks again at the next start. All programs of a node run from the same target.
- **Installing:** the server refuses a package with no target it meets, after running the package's own probes ([section 2.2](#22-probes)). In a cluster, other servers may meet a target this one doesn't, so it's a warning there.
- **Adding targets:** uploading (or upgrading to) the version already installed, both with targets, adds the upload's targets the installed package lacks, after the installed ones: so per-target packages built on different machines can be uploaded one after another. Everything else must be the same (the manifest apart from `targets`, and every file outside the targets' folders), and a target both have must be identical, or the upload is refused; a rebuilt target needs a new version. Nothing a running node uses changes, so nodes keep running. The first upload must still have a target the server meets (single servers).
- **The node folder** links the package's top-level entries as for any package ([section 5.3](#53-the-node-folder)), `targets/` among them: a program finds its target's files by its own path, and the shared files by relative path from the node folder as usual.
- **Building:** `flwrs-trellis package --all-targets` builds one package with every target listed in `trellis.toml`, `flwrs-trellis retarget` turns a package built for one platform into a single-target one, and `flwrs-trellis merge` puts per-target packages built on different machines together ([trellis](../trellis/README.md#several-targets-in-one-package)).

### 2.2 Probes

A plugin that needs something the server doesn't detect itself (a library, a driver, a device) can bring a **probe**: a program in the package that prints what it finds, in the format of [probes](probes.md).

```json
"probes": [
  { "executable": "probes/cuda.sh", "os": "linux" },
  { "executable": "probes/cameras.ps1", "os": "windows", "interval_s": 60 }
]
```

| Field | Required | Meaning |
|---|---|---|
| `executable` | yes | A path from the package root. `.sh` files run through `sh`, `.ps1` files through PowerShell, anything else as a program. |
| `os`, `arch` | no | Run it only there. |
| `interval_s` | no | Run it again this often (≥ 1 s), e.g. for devices that come and go. Else at install and whenever the server's probes run. |

A package's probes run when it's uploaded, before its target is chosen, and then with the server's own probes for as long as the plugin is installed. What they report counts for every plugin, so a probe should report facts about the machine, not decisions about its own plugin. A probe that fails adds nothing (its error is shown with the capabilities); it doesn't stop the install, unless no target fits without it.

### 2.3 State

A plugin whose nodes keep state (counters, windows, read positions, which records were seen) says so, and says where a node keeps it, so the server knows what moving the node to another server of a cluster ([cluster.md](cluster.md)) would lose:

```json
"state": {
  "setting": "/state/backend",
  "values": { "server": "server", "postgres": "durable", "mysql": "durable", "sqlite": "local" },
  "default": "server",
  "lossless_drain": false
}
```

| Field | Meaning |
|---|---|
| `setting` | A JSON pointer into a node's settings: the setting that chooses where its state lives. Absent: every node keeps it as `default` says. Must start with `/`. |
| `values` | The setting's values (strings as they are, booleans and numbers written out: `"true"`, `"3"`) and where each keeps the state. Needs `setting`. |
| `default` | For a node whose setting is unset or has a value not listed: `server`, `durable`, `shared` or `local` (the default). |
| `when` | Only nodes with these settings keep state, e.g. `{"setting": "/mode", "values": ["kv", "object"]}` (the same form as `shares_input`). Absent: every node. |
| `lossless_drain` | Whether a node, once drained (nothing queued for it, nothing in flight), holds nothing a move would lose, even with `local` state (e.g. state that only lasts while events pass through). Default `false`. |

Where the state lives:

- `server`: the hub keeps it, in the server's state store ([protocol, section 22](protocol.md#22-state-capability-state)). The plugin offers `STATE`, and the hub enables it for this node. It follows the node anywhere in a cluster. Each read and commit is a round trip through the hub, so it costs more under load than a store of the plugin's own.
- `durable`: a store the plugin talks to itself, outside the node's machine (a database, Redis). It follows the node, provided every server can reach the store. The plugin must refuse writes of an earlier owner of the node there, by the ownership epoch it gets with each connection (`InitializeResponse.fence`, [protocol, section 23](protocol.md#23-fencing-a-plugins-own-store)).
- `shared`: such a store, which any number of the node's instances may use at once (Redis): they all see the same state, every write is atomic, and none needs fencing. Nodes with it may be in any scene that several servers run.
- `local`: the node's folder ([section 5.3](#53-the-node-folder)). Kept across restarts, but lost when the node moves to another server.

**Scenes several servers run at once.** A partitioned scene of a cluster may run on several servers at once, each handling the events of its share of the scene's slots ([cluster.md](cluster.md)). A node keeping state may be in such a scene only with its state on the server and `"slots": true` in its manifest: the plugin offers `SLOTS` ([protocol, section 24](protocol.md#24-slots-capability-slots)) and names each state request's slot, so each server keeps its slots' share and a slot's state moves with it. Other state, or `server` state without `slots`, is a problem in the scene's check. The hub refuses a plugin of such a node that doesn't offer `SLOTS`, and that of a source that is to filter its input.

**Sources that remember their place** (a change stream's position, a cursor) need the same, state on the server and `"slots": true`, and run on one server at a time there: the host of slot 0 in a partitioned scene, a single replica in a cool one. Their state requests name no slot, which means slot 0, so the server they ran on before can't write over their place.

Changing where a node keeps its state starts it over: the state isn't carried from one place to the other. The server warns about it: a node save that changes it (to another kind, or to another value of `setting` with `durable` or `shared` state, e.g. PostgreSQL → MySQL) answers with a warning (`warnings` in the node), and a draft's check lists each node whose state the draft would move.

## 3. Node settings: the launch-args schema

A node's settings (`config.launch_args` in the scene API) are a JSON object checked against `launch_args_schema`. From manifest version 2 on, the schema's **top-level properties** also say how each setting reaches the plugin, and a few keywords mark secrets, code and presentation.

```json
{
  "type": "object",
  "additionalProperties": false,
  "required": ["schemas", "script"],
  "properties": {
    "schemas": { "type": "object", "properties": { "in": { "type": "object" }, "out": { "type": "object" } } },
    "script": {
      "type": "string", "contentMediaType": "text/x-lua",
      "x-flwrs-launch": { "via": "file" },
      "x-flwrs-code": { "language": "lua", "params": ["payload", "meta"], "definitions": "types/script.d.lua",
                        "signature": "fun(payload: In, meta: Meta): Out|nil" }
    },
    "model": { "type": "string", "x-flwrs-launch": { "via": "file", "source": "upload" } },
    "api_key": { "type": "string", "writeOnly": true, "x-flwrs-launch": { "via": "env", "alias": "SCRIPT_API_KEY" } },
    "timeout_ms": { "type": "integer", "minimum": 1, "default": 100, "x-flwrs-group": "Limits", "x-flwrs-advanced": true }
  }
}
```

### 3.1 Delivery: `x-flwrs-launch`

On a top-level property only: `{"via": "arg" | "env" | "file" | "none", "alias"?, "file_name"?, "source"?: "upload"}`.

| `via` | The plugin gets | Default for |
|---|---|---|
| `arg` | `--<name> <value>`; `true` → `--<name>`; `false` and `null` → nothing. | strings, numbers, booleans |
| `env` | An environment variable. | (never a default) |
| `file` | `--<name> <absolute path>` of a file in the node's `config/` folder ([section 5.3](#53-the-node-folder)). | objects and arrays |
| `none` | Nothing: a setting only the plugin's configurator (and editors) read, e.g. a form the configurator turns into the settings the plugin does take. Any type; no `alias`, `file_name` or `source`. | (never a default) |

- **Names.** `alias` replaces the default name: `--<property with _ as ->` for arguments and files, `<PROPERTY_IN_UPPER_SNAKE>` for environment variables. Flags may use letters, digits and `-`, and can't be a bootstrap argument (`id`, `host`, `port`, `log-level`, `token`). Environment variable names must match `^[A-Z_][A-Z0-9_]*$` and can't start with `FLWRS_`, `LD_` or `DYLD_` or be one that changes how programs run (`PATH`, `HOME`, `PYTHONPATH`, `NODE_OPTIONS`, `JAVA_TOOL_OPTIONS`, …). No two settings may use the same flag, variable or file name.
- **Values.** Strings are passed as they are, numbers and booleans as their JSON text. Objects and arrays MUST be delivered as files (`"via": "file"`), as JSON, or not at all (`"none"`).
- **Files.** A string is written as its UTF-8 bytes, anything else as JSON. The file is named `file_name`, else the property name plus an extension from `contentMediaType` (`text/x-lua` → `.lua`, `application/json` → `.json`, `application/yaml` → `.yaml`, `application/x-pem-file` → `.pem`, `text/plain` → `.txt`, …), else `.json` for objects and arrays, else no extension. File names: letters, digits, `.`, `_` and `-`, 1 to 100 characters, not starting with `.`.
- **Uploads.** With `"source": "upload"` (a string property, `"via": "file"`), the value is the name of a file uploaded to the node through the scene API; the plugin gets the path of that file in `config/`. On an array of strings (`"type": "array", "items": {"type": "string"}`), the value is a list of such names: each file is linked into `config/` under its name, and the plugin gets the flag once per file, in the list's order (`--model config/a.onnx --model config/b.onnx`; nothing for an empty list). Names are unique within `config/`: the same name twice, in one list or in two fields, is refused.
- Properties the schema doesn't declare (if it allows them) are delivered by the defaults.

**Limits**, checked when a node is saved and the same on every platform, so a scene runs anywhere: the whole command line (as Windows quotes it) under 30 000 characters, and each environment variable's value under 30 000. Long values belong in files.

### 3.2 Secrets: `writeOnly`

`"writeOnly": true` on a top-level property marks a secret. It MUST be delivered by `env` or `file` (command lines are visible to other users of the machine). The server never returns a secret's value: the API lists which secrets a node has set, an update that leaves one out keeps it, and `null` clears it. Scene exports leave secrets out unless asked for them.

### 3.3 Code: `x-flwrs-code`

On a string property: `{"language": "lua", "params": [names], "definitions"?: "<file in the package>", "signature"?: "<text>"}`. The value is code the plugin runs, as the body of a function with `params`. The server checks its syntax when the node is saved (a server built without Lua accepts it with a warning). `definitions` is a LuaCATS `---@meta` file for an editor (completion, signature help), and `signature` the function's type in the same notation; `In` and `Out` there stand for the node's payload schemas.

It may also sit on a property of a `$defs` entry (`#/$defs/<name>/properties/<key>`, nested properties too), for code inside a structured setting such as a graph's node settings: editors treat it the same way wherever the definition is used, and the package check reads its `definitions` file. The server doesn't check such code when a node is saved (it can't tell where in the launch args the definition is used); the plugin, or its configurator, reports the errors.

### 3.4 Presentation hints

On any property, all optional: `x-flwrs-group` (a section name), `x-flwrs-order` (an integer), `x-flwrs-advanced` (collapsed by default), `x-flwrs-widget` (`duration`, `cron`, `file-path` or `code`), `x-flwrs-platforms`, `x-flwrs-requires`, `x-flwrs-template` and `x-flwrs-graph` (below). Standard keywords (`title`, `description`, `default`, `enum`, `minimum`, `format`, …) are used as they are. An unknown `x-flwrs-*` keyword is a warning at upload, and ignored.

**Platforms:** `x-flwrs-platforms: ["macos", "linux-aarch64"]` on any property, nested ones included, lists the platforms the setting applies to: an OS, or `<os>-<arch>`, in the manifest's notation. An editor hides the setting on other platforms for local nodes (a value already set stays visible, so it can be cleared), and never for remote nodes, which run elsewhere. The server doesn't refuse a value set on another platform, since scenes move between servers: its scene check warns about it, and the plugin decides what it means. A server that doesn't know the keyword warns about it at upload, and ignores it.

**What a value needs:** `x-flwrs-requires` on any property, nested ones included, says what the machine a local node runs on needs for some of the setting's values: an accelerator, a library, a label. Its parts are in the shape of a target's `requires` ([section 2.1](#21-targets-a-build-per-machine)):

```json
"device": {
  "enum": ["cpu", "gpu", "npu"],
  "x-flwrs-requires": {
    "values": {
      "gpu": {"accelerators": {"ort-gpu": "*"}},
      "npu": [{"accelerators": {"ort-npu": "*"}}, {"labels": {"npu": "yes"}}]
    },
    "fallback": "allow_fallback"
  }
}
```

| Key | Meaning |
|---|---|
| `values` | Value → what it needs: a `requires` object, or a non-empty list of them of which any one will do. A value that isn't a string is matched by its JSON text (`"7"`, `"true"`). |
| `set` | What any value needs (the setting is used at all). |
| `fallback` | Whether the plugin still runs without it (a slower path, a warning of its own): `true`, `false` (the default), or the name of a boolean property beside it that says so (unset: that property's `default`; without one, the plugin decides, e.g. from a setting it inherits, so it counts as falling back). |

At least one of `values` and `set`; each `requires` object must ask for something. An unset property counts with its `default`. The server uses it for local nodes only (a remote node's machine is its own): its editor shows the values no machine meets as unavailable, with the reason (no machine: this server, or in a cluster no live instance); its scene check lists a node whose value needs what no machine has as a problem, or with fallback a warning; and in a cluster a value without fallback places the scene on an instance that has what it needs, one with fallback makes such an instance preferred. What a machine has comes from its [capabilities](probes.md): what the server finds, what its configuration declares, and probes, a plugin's own included ([section 2.2](#22-probes)), which is how a plugin reports what only it knows how to find (the vision source's probe lists the devices ONNX Runtime offers as `ort-gpu`, `ort-npu` and `ort-<provider>`).

**Templates:** `x-flwrs-template: "<file in the package>"` on a property names a file that an editor puts in the field while it's empty: a starting point the user edits, such as a sample API document, a script, or the payload schemas a script expects. For a property whose value may be a string the file is that text (UTF-8); for any other (an object, a list, a number) it's the value as JSON, and a package whose JSON template doesn't parse is refused. Give the fields that work together templates that fit each other (a script and the schemas it reads and writes). It's only a suggestion: the server never applies it (a node that leaves the field out gets the schema's `default`, or nothing), and the plugin never sees it unless the user saves it as the field's value. Write it so it works as it is, if it's saved unchanged. The server serves only the files the schema names this way (`GET /api/plugins/by-id/{id}/templates/{path}`), as text. A server that doesn't know the keyword warns about it at upload, and ignores it.

**Graphs:** `x-flwrs-graph: {"catalog": "<file in the package>"}` on a top-level object property says its value is a graph of typed nodes, and an editor shows it on a canvas instead of as a form. The value keeps one shape, `{"nodes": {"<id>": {"type": "<node type>", …}}, "links": [{"from": "<node>.<port>", "to": "<node>.<port>"}], "groups": […]}`, and stays a normal launch arg (delivered, exported, diffed and checked as any other). The catalog is JSON, checked at upload against the launch-args schema; unknown keys and broken references refuse the package:

```json
{
  "format": 1,
  "port_types": { "frame": { "title": "Frame" }, "regions": { "title": "Regions" }, "boxes": { "title": "Boxes" } },
  "files_field": "files",
  "connects": [{ "from": "regions", "to": "frame", "badge": "for each" }],
  "node_types": {
    "model": {
      "title": "Model",
      "category": "Models",
      "settings": "#/$defs/model",
      "max": 8,
      "defaults": {},
      "inputs": [{ "name": "frame", "type": "frame", "when": { "pointer": "/embedding", "present": false } }],
      "outputs": [{ "type_from": { "pointer": "/decode/type", "map": { "yolo": "boxes" } } }],
      "file_settings": ["model"],
      "proposal": { "field": "model_info", "file_setting": "model", "at": "/proposal" },
      "link_badges": [{ "label": "every {value} frames", "when": { "pointer": "/sampling/every_n", "present": true } }]
    },
    "crop": {
      "title": "Crop",
      "settings": "#/$defs/crop",
      "inputs": [{ "name": "objects", "type": "boxes" }],
      "choices": [{ "pointers": ["/center_keypoint", "/conditions/*/keypoint"], "field": "graph_info", "input": "objects", "at": "/keypoints" }]
    }
  },
  "groups": { "node_types": ["model"], "families": ["execution"], "settings": "#/$defs/group" }
}
```

- `settings` is a reference `#/$defs/<name>` into the launch-args schema (there's no second copy), whose `type` property is the constant node type id.
- A port has a fixed `type`, or `type_from` (a value in the node's settings, by JSON pointer, mapped to a port type). `name` defaults to the type's id. `when` shows a port only under a condition: `pointer` with exactly one of `present`, `equals`, `not_equals`, and optionally the `default` meant when the setting is left out.
- A port always connects to its own type; `connects` adds links between different types, with an optional `badge` for such a link. An input takes one link, and graphs have no cycles.
- `file_settings` are the node's settings naming one of the node's uploaded files. `files_field` is the top-level list upload setting they must be in; an editor adds a picked file to it.
- `proposal` says where settings for a picked file come from: the configured `field` holds an object by file name, each entry its proposal at the pointer `at`. An editor asks with the configurator's describe mode (§3.6) and fills only settings that are empty.
- `choices` offers the values some settings can take, from what the configurator found out about the graph: the configured `field` holds an object by graph node id; the node linked to the `input` port gives its entry, and the list of strings at the pointer `at` in it are the values. `pointers` are the settings offered them, JSON pointers into the node, where a `*` segment stands for every item of a list. An editor offers those values only (with a value already set kept, and marked when it isn't among them); while there's no entry (nothing linked, or not configured since the link was made) the setting is entered by hand. The plugin still checks every value itself.
- `max` limits a type per graph; `defaults` start a new node; `link_badges` label the links into a node while their condition holds.
- `live_setting` (optional) names the top-level setting that turns the plugin's live channels (`LIVE_FEED`, `docs/protocol.md`) on. While a running node announces none and no boolean in that setting is `true`, an editor says to turn it on there.
- **Live stats on the canvas:** an editor shows a running node's first JSON live channel on its graph when the items have this shape: `{"interval_s": <seconds>, "nodes": {"<graph node id>": {"fps": …, "latency_ms": {"mean": …, "p95": …}, "errors": …, "runs": …, …}}, "<section>": {…}}`. Every number in a node's entry is listed for it (one level of `{mean, p95}`-style nesting flattened; `null` = no value); `fps`, `latency_ms` and `errors` make its short line, and `runs` or `fps` above 0 marks the links into it active (or out of it, into a node without an entry). A node without an entry is shown as not measured, never as zero. Every other top-level object is a summary section. Its first image channel is the preview.

The server serves only the catalogs the schema names (`GET /api/plugins/by-id/{id}/graph-catalogs/{path}`), as text. Where the nodes sit on the canvas is layout, stored beside the node and not in its settings. A server that doesn't know the keyword warns about it at upload, and ignores it.

**Listen addresses:** `x-flwrs-listen: true` on a top-level string property says its value is an address the plugin listens on, as `host:port` (its `default` is what the plugin binds when a node leaves it out). The server's scene check then warns when two local nodes would bind the same address (the same port, on the same address or a wildcard one: `0.0.0.0`, `::`; port 0 never clashes), within a scene or with the server's other enabled scenes. Only one of them could start listening. A server that doesn't know the keyword warns about it at upload, and ignores it.

**Reserved resources:** `x-flwrs-resource` on a top-level property says the setting names a resource its node uses exclusively while it runs: a device, a file or folder, or a remote location. The server resolves it for each node and keeps a **reservation** per node; no two nodes may hold overlapping resources. The scene check reports a **problem** (enabling is refused) for an overlap within a scene or with the server's other enabled scenes, and the server reserves a scene's resources, all at once, before it starts its nodes: a scene that would overlap another running node doesn't start (state `FAILED`), and an update of a running scene that would doesn't apply (the scene keeps its previous graph). What a node holds is in its status (`NodeReport.reservations`). In a cluster ([cluster.md](cluster-placement.md)) devices and paths are each instance's: scenes holding the same one run on different instances. Locations are reserved across the cluster.

```json
"dir":    { "type": "string", "x-flwrs-resource": { "type": "path" } },
"bucket": { "type": "string", "x-flwrs-resource": { "type": "location" } },
"input": {
  "$ref": "#/$defs/input",
  "x-flwrs-resource": { "type": "device", "class": "camera", "field": "device", "when": { "type": "camera" }, "default": "default" }
}
```

- `type` (required): `device`, `path` or `location`.
  - `device`: needs a `class` (the sort of device: `camera`, `serial`); devices are the same when class and name are equal. Devices are **compared by the string each node names**, exactly: the server doesn't know that `0`, `/dev/video0` and a camera's name may be one device, so name a shared device the same way everywhere.
  - `path`: a file or folder on the node's machine. A relative path is in the node's folder ([section 5.3](#53-the-node-folder)), so it's never shared; an absolute one is normalised (`.` and `..` resolved, symbolic links resolved where the path exists, letter case ignored on Windows and macOS). Two paths overlap when one is the other or contains it: no node may read a folder another writes into.
  - `location`: a remote place, as a URL with a host: `s3://bucket/prefix`, `gcs://…`, `azure://…`, `sftp://host:22/dir`, `ftp://…`. Compared by scheme (`ftps` as `ftp`), host (any case), port and path segments; a user name, query or fragment isn't part of it. Two locations overlap when one is the other or contains it. Services built for many clients (a database, a key-value server, a broker) aren't reserved.
- `field`: for an object setting, the key holding the value. Left out, the property's own value is it.
- `when` (needs `field`): values the object's other keys must have for it to reserve anything. Here, an `input` of another `type` (a folder of images) reserves no camera.
- `default`: what a node reserves when it names nothing. Without one, it reserves nothing. An object setting left out entirely reserves nothing either way.
- The value may also be a list of strings: each is reserved.

`x-flwrs-device: {"kind": …, "field"?, "when"?, "default"?}` is the older form of `{"type": "device", "class": <kind>, …}`, and means the same.

Remote nodes reserve only locations: their devices and paths are on their own machine, which the server can't see. A plugin that learns a resource only while it runs (a folder a name template resolves to) reserves it over the hub with the `RESERVATIONS` capability ([protocol, section 20](protocol.md#20-reservations-capability-reservations)). A configurator can supply one too: mark a configured field ([section 3.6](#36-configured-settings-the-configurator)) with `x-flwrs-resource`, and what the configurator sets there is reserved like any other setting. A server that doesn't know the keywords warns about them at upload, and ignores them.

### 3.5 Per-node payload schemas

`payload_schemas.in` / `out` may be `{"from_launch_args": "/schemas/in", "default": "schema/in.json"?}`: the JSON pointer leads (through `properties`) to an `object` property of the launch-args schema, and a node's value there is its `SchemaDefinition`. The server checks it, compiles edge mappings against it, and expects it in `Initialize`; without one, `default` applies, and without a default the node is invalid. The plugin MUST read the schema from its settings and declare it.

### 3.6 Configured settings: the configurator

Some settings follow from others: an HTTP source's out schema from the OpenAPI document it serves, a gRPC source's from its `.proto` files. A plugin can derive them with a **configurator**, a second program in its package that the server runs when a node's settings change, so the server knows the result (to check mappings and the plugin's `Initialize`) before the plugin ever runs:

```json
"configurator": { "executable": "bin/my-plugin-config", "fields": ["out_schema"] }
```

- `fields` are top-level properties of the launch-args schema, typed and validated like any other setting. They can't be secrets (`writeOnly`), and the plugin must use the `flags` style. With per-node payload schemas ([section 3.5](#35-per-node-payload-schemas)), point `from_launch_args` at a configured field.
- On a local node, the configured fields belong to the configurator: a request that sends another value for one is refused (sending the stored value back is fine). A remote node's configurator runs at an endpoint on the remote side, if the node names one ([section 4.1](#41-configuring-a-remote-node)); otherwise its configured fields are set by hand.

**When it runs.** When a local node is saved and its other settings (or the plugin's version) changed; when an upload its settings name is replaced (a failure refuses the upload); for every local node when the plugin is upgraded (a failure refuses the upgrade); and on request (`POST /api/scenes/by-id/{id}/nodes/by-id/{node_id}/configure`, e.g. after importing a scene configured by another version). While an upload its settings name is missing (a new node can't have uploads yet), it waits: the node is saved without its configured settings, and the server's check lists the node until the file is uploaded.

**How it runs** (contract version 1):

1. The server makes a fresh temporary folder, the configurator's working directory, and deletes it afterwards. It holds `config/`, laid out as the node's folder would have it ([section 5.3](#53-the-node-folder)): the setting files and uploads, as copies.
2. It writes `request.json` there:
   ```json
   { "contract": 1, "plugin": { "id": "http-source", "version": "1.2.0" }, "node_id": "01J…",
     "launch_args": { "listen": "0.0.0.0:8080", "openapi": "…" }, "fields": ["out_schema"] }
   ```
   `launch_args` are the node's settings without secrets and without the configured fields.
3. It runs the configurator with exactly `--request request.json --response response.json`, in that folder. The environment holds only the variables the plugin would get from its settings (secrets delivered by `env` included), the `PATH` (and `SystemRoot` on Windows), and `TMPDIR` / `TEMP` / `TMP` pointing into the folder.
4. The configurator writes `response.json` and exits with status 0:
   ```json
   { "values": { "out_schema": { "fields": [ … ] } },
     "files": { "descriptor": "out/api.pb" },
     "warnings": ["paths./legacy: no requestBody schema; its body is passed as bytes"],
     "errors": [] }
   ```
   - `values`: the configured fields' values. Only fields from `fields`, and not those delivered as uploaded files.
   - `files`: for configured fields that are uploads (`"source": "upload"`): a path inside the folder to a file it wrote, or for a list field a list of paths (file names unique). The server stores each file as one of the node's uploads, under its file name, and sets the field to that name (a list field to the list of names).
   - `warnings` are kept with the node and shown by the scene's check (as warnings: they don't stop a scene), for as long as the node has the settings that run produced; a later run replaces them. Any `errors` (or a non-zero exit, or no `response.json`) refuse the change, and the user sees the `errors` (or the program's last lines of stderr).
5. The server checks the result: only the requested fields, files inside the folder, regular, and within `[scenes] max_upload_bytes`, and the node's settings with the configured values in place against the launch-args schema and the delivery rules. A configurator that takes longer than `[plugins] configure_timeout_ms` (30 s) is stopped, and `response.json` may hold at most `[plugins] configure_max_response_bytes` (1 MiB).

A configurator must be deterministic for the same input and must not depend on the network: it runs whenever the server needs the result, possibly on another day. It's code from the package, like the plugin, run by the server with the same trust. `flwrs-trellis configure` runs one the way the server does, and `*.configure.toml` test files check it ([trellis](../trellis/README.md)).

#### Pre-flight checks

A configurator can also answer a narrower question, read-only: **can this node run on this machine right now?** (the camera exists, the GPU is there, the binary's libraries load). A plugin opts in:

```json
"configurator": { "executable": "bin/my-plugin-config", "fields": ["out_schema"], "preflight": true }
```

Only plugins declaring `preflight` are ever run in this mode, so an existing configurator never sees its arguments. A remote plugin definition can't declare it, and remote nodes are skipped: they run elsewhere, so this machine says nothing about them.

**When it runs.** For every local node before a scene is **enabled** (in parallel, without holding up other changes to the server's scenes); for a draft's added and changed nodes **before it's committed** to an enabled scene; by the director before a scene **starts**, and on a **reload** for the nodes added or changed; and on request, starting nothing (`POST /api/scenes/by-id/{id}/preflight`, `…/nodes/by-id/{node_id}/preflight`, `?draft=true` for the scene's draft).

**How it runs** is the contract above, with these differences (contract version 2):

- The arguments are `--mode preflight --request request.json --response response.json`.
- `request.json` has `"contract": 2` and `"mode": "preflight"`, and `launch_args` are the node's whole settings, **with** the configured fields (still without secrets, which arrive as they do for the plugin). `config/` holds their files.
- The environment also has the server's cloud variables (`AWS_*`, `AZURE_*`, `GOOGLE_*`, `GCE_METADATA_*`, `IDENTITY_ENDPOINT`, `IDENTITY_HEADER`), which the plugin will run with too: a check of a bucket signs in as the plugin will.
- `request.json` also has `releasing`: a list of `{"node_id", "launch_args"}` for the nodes of the **same plugin** in the **same scene** that are running now and that this change will stop (changed or removed nodes), secrets left out. It's empty for a scene that isn't running. Nodes that keep running aren't listed, and neither are other scenes' nodes, so a real clash with one of them still shows.
- `response.json` is:
  ```json
  { "problems": [ { "message": "no camera at /dev/video0", "retryable": true } ],
    "warnings": ["the GPU driver is older than recommended"] }
  ```
  No problems means the node can run. `retryable` (default `false`) says the problem may go away by itself, like a device still starting up. A check that finds problems may exit non-zero, as long as it writes them.
- The run is read-only: a response with `values` or `files` in it is refused, as is any other unknown key. It must not change anything outside its temporary folder.

**Resources held by `releasing` nodes.** The old version of a node may hold what the new one needs, such as a camera opened exclusively. Whatever a node in `releasing` holds **will be free when the new version starts** (the old process has fully stopped first), so the configurator MUST NOT report it as busy. It should check what it can without taking it (the device still exists, it supports the settings), and it MUST NEVER try to open it exclusively: that could disturb the running version. A configurator that ignores `releasing` still works, but may report its own running version as busy.

A program that can't start, crashes, or writes no valid answer is a **permanent** problem carrying the end of its stderr (e.g. `GLIBC_2.38 not found`). One that exceeds `[plugins] configure_timeout_ms` is stopped, and that's a **retryable** problem.

**What the server does with the answer.**

- **Enabling a scene:** a permanent problem refuses it (`409`, the problems in `details`, as for the scene's check). Retryable problems don't: the scene goes to `WAITING`, with the problems in its status, and the nodes still failing are checked again with exponential backoff until they pass (the scene starts) or a limit is reached (`FAILED`).
- **Submitting a draft to an enabled scene:** the checks run first, and live and the running scene aren't touched until they pass. If they pass, the draft is committed and the scene reloads. A permanent problem commits nothing: the submit answers `409`, and the draft is kept, marked `FAILED` with the problems. Retryable problems only: the submit answers `202`, the draft is marked `WAITING`, and the server retries; on a pass it commits, if the draft is unchanged and live hasn't moved on (otherwise the draft is marked `FAILED`, saying why). At the limit the draft is marked `FAILED`. Editing, rebasing, undoing or discarding the draft, submitting it again, or disabling or deleting the scene ends the wait and kills a check in progress. A wait doesn't survive a server restart: the draft is then `FAILED`, and live never changed. A submit that disables the scene, or a submit to a disabled scene, commits without a check (it runs at enable).
- **Changes that bypass drafts** (direct node and edge edits, `graph/batch`, plugin upgrades) are committed first and reach the director afterwards. While a **running** scene waits for such a reload it keeps its previous graph: unchanged nodes aren't touched, and a changed node keeps its old settings until the check passes. If the check fails or reaches the limit, the scene **keeps running its previous graph** and stays `RUNNING`, with the failed update and its problems in its status (`failed_update`), until a later reload succeeds. A scene that isn't running goes to `FAILED`.

The limits are `[director] preflight_retry` (`max_attempts` 10, `max_wait` `5m`, `initial_delay` `1s`, `max_delay` `30s`; whichever comes first), and a scene can override each in its `defaults.preflight_retry`.

**What pre-flight can't prove.** For an exclusive resource held by the running version, a check can only say that the device exists and fits the settings: it can't take the lock while the old process has it. So a change can pass and the new version still fail after the switch-over, for example because the old process didn't fully exit or didn't release the device. The server stops the old process completely before launching the new one, and then doesn't try to recover: there's **no rollback**, and it doesn't kill or chase whatever holds the device beyond the normal shutdown. A node started by a reload that never reaches `Running` gets up to its `max_restarts`, or 5 restarts if it sets none (as does a critical node at any start), and then fails; `max_restarts: 0` fails it on the first failed launch and `-1` means try forever. If it's critical (`is_critical_path`), the **scene** goes to `FAILED`, naming the node and its last error, and the change stays committed. A person takes over: fix the cause, then disable and enable the scene, or submit a fix. If it isn't critical, only the node goes offline.

**In a draft.** A local node's settings that its configurator refuses are still saved to a scene's draft, so unfinished work isn't lost. The configured fields are then left out (values from earlier settings would look valid), and the scene's check lists the configurator's errors as problems, which block enabling and submitting to an enabled scene. A save to the live graph is refused as before, and so is a value of the node's own for a configured field. A disabled scene may take such a node from its draft; a plugin upgrade then skips it (its configurator already refused these settings, none of its configured fields are set): it isn't run or checked again, takes the new version with its settings unchanged, and the check keeps reporting it. A node that was configured and that the new version's configurator refuses still refuses the upgrade.

**Describe.** A configurator may declare `"describe": true` next to `fields`: a read-only mode for editors, asking what its configured fields would say about the node's uploaded files while the other settings may still be incomplete (a model picked for a node that has no decoder yet). It runs as above with `--mode describe`, `"contract": 3`, `"mode": "describe"`, and only the node's upload settings in `launch_args`. It answers `{"values": {"<configured field>": …}}`, or `{"errors": […]}`; other fields and returned files are refused, and nothing is stored. Only plugins declaring it are run this way (`POST /api/scenes/by-id/{id}/nodes/by-id/{node_id}/describe`), and a remote plugin definition can't declare it.

**Machines.** A configurator may declare `"machines": true` next to `fields`: then every request (each mode) also has `machines`, the machines the node may run on, with the capabilities the server knows of it ([section 2.1](#21-targets-a-build-per-machine)): what it detects, what its configuration declares, what probes found.

```json
"machines": [
  { "instance": "flwrs-0", "count": 3, "instances": ["flwrs-0", "flwrs-2", "flwrs-3"], "here": true,
    "capabilities": { "os": "linux", "arch": "x86_64", "cores": 16, "accelerators": { "ort-gpu": "1" },
                      "devices": [{ "class": "camera", "name": "/dev/video0" }] } },
  { "instance": "flwrs-1", "capabilities": { "os": "linux", "arch": "aarch64", "cores": 4 } }
]
```

To configure and describe, they're where scenes run: the server itself, or in a cluster the live instances the node could run on (`instance`: the id): those that fit one of the plugin's targets and have the labels the scene's `placement` groups require. The list is empty when no instance does (the scene's check says why). For a pre-flight check, only the machine the check runs on. `here` marks the machine the configurator runs on; in a cluster that one may not be in the list.

Machines with the same capabilities, labels aside, are told once: `count` says how many there are (left out: 1), `instances` lists their ids, `here` is set if one of them is the machine the configurator runs on (`instance` is then its id, else the first one's), and `labels` holds only the labels they all share. **Configured values must not depend on them**: they're stored and the node may run elsewhere (a cluster moves scenes), so the same settings must configure the same way anywhere. Use them for warnings (a core count no machine has; a device this machine lacks that another declares, where the scene will go) and for pre-flight problems. A configurator that doesn't declare `machines` never gets them, so an older one that refuses unknown request fields keeps working; a remote node's endpoint never gets them, and a remote plugin definition can't declare them.

**Saying where a problem is.** A configurator's error, warning or pre-flight message may start with `[at <JSON pointer>] `, the place in the launch args it's about (`[at /graph/nodes/det] the input isn't linked`). An editor marks that place and leaves the tag out; to everything else it's part of the text. For a graph setting, the pointers it understands are `/<setting>/nodes/<id>` and `/<setting>/links/<index>`.

## 4. Remote plugins

A node with `launch = "remote"` runs a plugin someone else starts, possibly on another machine. It gets no node folder, and its launch args are never delivered; a remote node MAY carry launch args only for its per-node payload schemas, which the hub then expects. Its plugin's configurator ([section 3.6](#36-configured-settings-the-configurator)) can't run on the server for it (the package may be built for the remote machine's platform): either the remote side offers it as an endpoint ([section 4.1](#41-configuring-a-remote-node)), or the remote node sets the configured fields itself, so its out schema is fixed up front.

### 4.1 Configuring a remote node

A remote node whose plugin has a configurator can name an **endpoint** on the remote side that runs it: the same contract ([section 3.6](#36-configured-settings-the-configurator)), as a JSON `POST`. In the node's `config`:

```json
"configurator": {
  "url": "https://plugins.example.com/configure",
  "auth": { "type": "bearer", "token": "…" },
  "ca": "remote-ca.pem",
  "send_secrets": false
}
```

- `url`: `https://…`, or `http://…` **on a trusted network only** (settings and credentials then cross the network unencrypted; the server's check warns about it). The server must allow it: `[plugins] remote_configurator_urls` lists URL prefixes (a prefix matches itself and what follows it after a `/` or `?`); empty, the default, turns remote configurators off.
- `auth`: `{"type": "basic", "username", "password"}`, `{"type": "bearer", "token"}`, or `{"type": "mtls", "cert", "key"}` (the node's uploaded PEM files: a client certificate and its key). Passwords, tokens and the key are secrets: never shown by the API, kept when an update leaves them out, and left out of exports unless secrets are included.
- `ca`: the node's uploaded PEM file with the CA(s) of the endpoint's certificate (default: the bundled Mozilla roots).
- `send_secrets`: also send the node's secret settings (default: they're left out).

**The request** is the contract's `request.json`, plus `files`: the files `config/` would hold (setting files and uploads), by name, base64-encoded:

```json
{ "contract": 1, "plugin": { "id": "http-source", "version": "1.2.0" }, "node_id": "01J…",
  "launch_args": { "openapi": "…" }, "fields": ["out_schema"],
  "files": { "openapi.json": "eyJvcGVuYXBpIjo…" } }
```

**The answer** is `200` (any 2xx) with the contract's `response.json`, except that a returned file is a URL the server downloads (with the same credentials and TLS settings), `{"name", "url"}`, or a list of them for a list field:

```json
{ "values": { "out_schema": { "fields": [ … ] } },
  "files": { "descriptor": { "name": "api.pb", "url": "https://plugins.example.com/files/api.pb" } },
  "warnings": [], "errors": [] }
```

Any other status, `errors`, or a file that can't be downloaded refuses the change; the user sees the errors (or the status and the start of the body). The server sends nothing else to the endpoint and follows no redirects; the request has `[plugins] configure_timeout_ms` to finish, the answer may hold at most `configure_max_response_bytes`, each file `[scenes] max_upload_bytes`, and every URL (the endpoint's and the files') must be within `remote_configurator_urls`.

**When it runs:** as for a local node: when the node's settings, its endpoint (`url`, `send_secrets`) or the plugin's version change (a changed password or token alone doesn't), when a file its settings name is replaced, on a plugin upgrade, and on `POST …/configure`. While a file it needs is missing (a named upload, or the endpoint's CA, certificate or key: a new node has no uploads yet), it waits, and the server's check lists the node. An endpoint that can't be reached refuses the change like any other failure: it likely means the remote node can't be reached either. The plugin is started with the bootstrap arguments of [section 5.1](#51-the-command-line) pointing at the hub's reachable address, and authenticates with the node's pre-shared token or a client certificate ([protocol section 14](protocol.md#14-security)).

### 4.2 Remote plugin definitions

A plugin that only ever runs elsewhere doesn't need its program on the server: a **remote plugin definition** describes it, so its nodes can be placed, wired, mapped and checked, and the hub can check its `Initialize`. It's a package whose manifest says `"launch": "remote"` and has no `executable`, `platforms`, `targets`, `probes`, `threads` or configurator program (a `configurator` gives only its `fields`); everything else (type, payload schemas, the launch-args schema, `runtime_defaults`, `ui`) is as for any package, with the files it references. Nothing in it runs on the server, and nothing is deployed to the remote side.

- Its nodes must be remote (`launch = "remote"`): a local one is refused when saved and listed by the server's check.
- It's registered like a package (`POST /api/plugins` with a ZIP, which needs `[plugins] allow_upload` as any upload does; `flwrs-trellis package` builds one without a build step) or from JSON, the manifest and its files without a ZIP (`POST /api/plugins/remote`, which the web UI's remote plugin wizard uses). Upgrades and deletes are as for packages; `GET /api/plugins/by-id/{id}/export` gives a registered definition back as a package ZIP, to install on another server.
- `flwrs-trellis audit`, `test` and `bench` check the plugin that will connect: `[remote]` in `trellis.toml` gives the commands that make it start or connect to trellis's hub, and its configurator endpoint ([trellis](../trellis/README.md#remote-plugins)).

## 5. Launching a local plugin

### 5.1 The command line

```
<install folder>/<executable> --id <instance id> --host <hub host> --port <hub port> --log-level <trace|debug|info|warn|error> [the node's arg and file settings, by name]
```

- The executable is started directly (no shell), by its absolute path: in a package with targets, the chosen target's ([section 2.1](#21-targets-a-build-per-machine)).
- The bootstrap arguments come first, then the node's settings delivered as arguments, ordered by name.
- The server passes one host and one port. Operators starting a remote plugin may pass lists in both (comma-separated; [protocol, section 3](protocol.md#3-processes-and-connections)), which the SDK's plugins take.
- A plugin MUST accept the bootstrap arguments in this long form and SHOULD ignore their order. It MUST NOT expect other arguments from the server than these and its own settings.

### 5.2 The environment

- `FLWRS_TOKEN`: a fresh random token for this launch, which the plugin sends in `Initialize`.
- `FLWRS_SPREAD`: set (to the server's instance id) when the node runs on several servers of a cluster at once (a partitioned scene's hosts, a cool scene's replicas), each handling a share of the scene's work. A plugin that gets its input from a service all of them reach (a broker's subscription) uses it to share that input among them instead of each getting all of it, e.g. an MQTT shared subscription.
- The node's settings delivered by `env`.
- Otherwise the server's own environment. Child processes a plugin starts inherit all of it, secrets included: a plugin that starts other programs SHOULD give them only what they need.
- Standard input is closed. Standard output and standard error go to the server log (one entry per line, cut at 8 KiB).

### 5.3 The node folder

The working directory is the node's own folder, `<nodes dir>/<scene id>/<node id>/` on the server:

```
<node folder>/
├── bin/, schema/, …      a link to each top-level entry of the package
├── config/               the server's: the node's file settings and uploads (read-only)
└── …                     the plugin's own files
```

- **Package files** are reachable by relative path through the links (symbolic links on Unix; on Windows, junctions for folders and hard links or copies for files). Links to a newer version replace them when the plugin is upgraded.
- **`config/`** holds exactly the node's `file` settings and links to its uploads, brought up to date before each launch and never changed while the plugin runs. It's read-only by permission; a plugin MUST NOT change it.
- **Everything else is the plugin's**: state, caches, downloads. It's kept across restarts, reloads, disabling and enabling the scene, and plugin upgrades, and deleted with the node or its scene (or on request, while the scene is disabled). A plugin SHOULD keep its state here rather than in its install folder, which is shared by every node and replaced on upgrade.
- The folder can hold secrets (`config/`), so only the server's user can enter it on Unix.

### 5.4 Stopping

To stop a local plugin the hub sends `Shutdown` and waits for the process to exit (10 s by default). Then it asks the OS to stop the process and everything it started (SIGTERM to its process group on Unix, Ctrl-Break to its console group on Windows), waits again (2 s by default), and kills it. A plugin SHOULD exit on `Shutdown`, and SHOULD treat SIGTERM or Ctrl-Break as a last request to stop. An exit the hub didn't ask for makes it relaunch the plugin after a delay.

### 5.5 The thread count

A node can say how many threads its plugin may use: `runtime.threads` in its config, else its share of a scene **core budget** (a `resources` group's `limits.cpu`, split among the members that set no value of their own), else the manifest's `runtime_defaults.threads`, else the server's `[director] plugin_threads`. The number `n` means threads: `1` single-threaded, `2` two, and so on; `0` or nothing means the plugin decides (typically one thread per core). It lets a device or server keep cores reserved for other work.

The server delivers it only to a plugin whose manifest declares `threads`, the way it declares: as `--<name> <value>` after the bootstrap arguments (`arg`), or as the environment variable `<name>=<value>` (`env`), with `{n}` in `value` replaced by the number. Without the declaration, or for `0`, nothing is passed (the server's check warns about a node that sets a count its plugin wouldn't get). A plugin SHOULD honour it, but MAY treat it as a hint: what a "thread" is depends on the runtime (e.g., the Rust SDK maps `n` to tokio's main thread plus `n - 1` workers, and `1` to a single-threaded runtime; Go's `GOMAXPROCS` caps the threads running Go code; the JVM's `-XX:ActiveProcessorCount` sizes its pools).

A plugin that does little per event SHOULD ask for one thread (`"runtime_defaults": {"threads": 1}`): handing an event from thread to thread costs more than small work does, and a scene may run dozens of processes. Nodes can still set their own count. A plugin whose events don't depend on each other can use the count to work on that many at once (the Rust SDK's `Transform::handler`), which pays off from about 0.1 ms of computing per event; its answers may then go out as they're ready, but outputs SHOULD keep the order of their inputs.

## 6. Guidance

These aren't requirements, but plugins that follow them are easier to run.

- **Read settings at start.** Read `file` settings and uploads when the plugin starts; they don't change while it runs (a change restarts the plugin).
- **Report bad settings early.** Settings the schema can't express (a regex that doesn't compile, a URL that doesn't resolve) are best checked at start: log the problem and exit with a non-zero status, which the server shows as a failed launch.
- **Describe the settings well.** The launch-args schema is all a UI has to build a form: give properties a `title` and `description`, `default`s, `enum`s and ranges, and group them with `x-flwrs-group`.
- **Keep secrets out of logs** and out of child processes' environments.
- **Handle blobs.** Offer `BLOB_REF` ([protocol, section 25](protocol.md#25-blobs-capability-blob_ref)): scenes may send events too large for a node's queue as blobs, and a plugin without the capability can't take them (they're dead-lettered). The Rust SDK does it for its plugins. Declare `BLOB_REF` fields where the plugin takes or makes large binary values (files, images, documents), so they travel by reference.
- **Support tracing.** A server may record events' traces ([protocol, sections 7.4](protocol.md#74-distributed-tracing) and [26](protocol.md#26-distributed-tracing-capability-tracing)). In a source, pass a caller's `traceparent` on in the event's frame header. In a sink, add a `traceparent` made from the frame header's `span` to what you send out (an HTTP header, a message property), with a setting for the place where the target's format has none. Both take a few lines and no capability. With `TRACING`, also send spans for the plugin's key steps: a request, a query, a batch written, a script run. Name them by what's done, never with values in the name, and keep payloads, secrets and full URLs out of their attributes. The Rust SDK's `plugin::trace` does the bookkeeping.
- **Test with trellis.** `flwrs-trellis audit` checks the protocol, `test` the plugin's behaviour, and `bench` its performance. They run the plugin the way the server does: in a node folder, with the settings delivered as described here (`[uploads]` in `trellis.toml` for uploaded files).

## 7. Versions

This document describes manifest versions 2 and 3 (3 = 2 plus `targets` and `probes`; a package that needs neither should stay at 2, so older servers can install it). A server reads every manifest version up to the newest it knows, and refuses newer ones outright rather than half-understanding them. Additions that older servers can safely ignore (presentation hints, `x-` fields) don't need a new manifest version.

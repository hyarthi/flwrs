# Scenes

A **scene** is a workflow: a directed graph whose **nodes** are plugin instances and whose **edges** hand events from one node to the next. This page covers building and running scenes: nodes and their settings, defaults and groups, drafts, tunnels between scenes, error handling, and moving scenes between servers. What happens to events on the way is in [Event delivery](delivery.md), what edges do to them in [Mappings](mappings.md).

Everything here can be done in the web UI. The REST requests are listed in the [API overview](api.md#scenes).

- [How a scene runs](#how-a-scene-runs)
- [Node settings](#node-settings)
- [Scene settings](#scene-settings): defaults, hop limit
- [Groups](#groups)
- [Reservations](#reservations)
- [Drafts and batches](#drafts-and-batches)
- [Tunnels between scenes](#tunnels-between-scenes)
- [Catching errors](#catching-errors)
- [Injecting test events](#injecting-test-events)
- [Moving scenes between servers](#moving-scenes-between-servers)

## How a scene runs

- **New scenes are disabled.** Enabling one hands it to the director, the part of the server that launches its plugins and routes events between them. Enabled scenes start again when the server starts.
- **Cycles are allowed.** The [hop limit](#hop-limit) stops events from circling forever.
- **A running scene can be changed.** Only nodes whose plugin or settings changed restart. Added nodes start, removed ones stop, and edges, mappings and the hop limit change without restarting anything. The plugin of a changed remote node isn't told to shut down: the hub drops its connection, and it reconnects to the updated node.
- **A scene is checked before it runs.** `GET /api/scenes/by-id/{id}/check` lists problems (which block enabling) and warnings, and the web UI shows them on the canvas. Plugins that can check this machine first (files, devices, models) do so in a **pre-flight** check.
- **Every scene has a `revision`**, which counts the committed changes to its live graph (settings, nodes, edges, uploads).

At most one edge goes from one node to another in each direction. A sink can't send, and a source can't receive.

## Node settings

A node's config has the plugin's own settings (`launch_args`) and how the server runs it. All of it is optional:

```json
{
  "launch": "local",
  "launch_args": { "http_timeout_seconds": 10 },
  "runtime": { "init_timeout_ms": 10000, "restart_delay_ms": 5000, "queue": { "when_full": "drop_oldest" } }
}
```

### Launching

- **`launch`:** `local` (the hub starts the plugin) or `remote` (the plugin runs elsewhere and connects to the hub).
- **`remote_id`** (remote nodes): the id the remote plugin is started with (`--id`). Defaults to the node id, but unlike the node id it stays the same when the scene is exported and imported elsewhere. Several nodes may share one; their credentials tell them apart.
- **`auth`** (remote nodes): `token` (a pre-shared secret of at least 16 characters, in `token`) or `mtls` (a client certificate on the TLS listener: one that chains to `[hub.tls] client_ca` and names the `remote_id` in its SAN or CN, or the one pinned in `tls.client_cert_sha256`). Default: the scene's `remote_auth`, else `token`. **`require_tls`** (token nodes): only accept the plugin over the TLS listener; default: the scene's, else true when the hub has a TLS listener. A remote plugin built on the Rust SDK takes its TLS settings from `FLWRS_TLS_CA`, `FLWRS_TLS_SERVER_NAME`, `FLWRS_TLS_CERT` and `FLWRS_TLS_KEY`.
- **`token`:** never returned by the API (`has_token` instead). Omitting it on update keeps the stored one.
- **`launch_args`:** the node's settings, checked against the plugin's launch-args schema and delivery rules ([plugin spec](plugin-spec.md#3-node-settings-the-launch-args-schema)); for code settings, the code's syntax too. **Secrets** (the schema's `writeOnly` properties) are never returned: responses list them in `launch_args_secrets` (`{"/api_key": true}`: set or not), an update that leaves one out keeps it, and `null` clears it. Settings that name an uploaded file need it uploaded (`…/uploads/{name}`) before the scene can be enabled. Local nodes; a remote node only carries them for its payload schemas, when its plugin takes those from its settings.

### Clusters

- **`partition`** (partitioned scenes, cluster mode): `key` (dot paths into the node's output: the slot its new traces go to) and `run` (`every_host`, the default, or `one_host`: only on the host of slot 0); [partitioned scenes](hot-and-cool-scenes.md#partitioned-scenes).
- **`replicas`, `delivery`** (cool scenes, cluster mode): how many replicas of the node run (`{"min": 3}`; with a `max` above it, scaled by the backlog in its queue against `target_backlog` per replica: [autoscaling](hot-and-cool-scenes.md#autoscaling); default: the scene's `defaults.replicas`, else one) and how they share its queue: `{"type": "shared"}` (the default: each takes the next event), `{"type": "keyed", "partitions": 64, "key": ["device"]}` (a key's events to one replica, in order) or `{"type": "broadcast"}` (every replica gets every event); [cool scenes](hot-and-cool-scenes.md#cool-scenes).

### Running

`runtime` holds everything about running the node:

| Setting | What it does |
|---|---|
| `is_critical_path` | A critical node that fails stops the scene; any other goes offline while the scene runs on. Default: the plugin's `runtime_defaults`, else off. |
| `init_timeout_ms`, `restart_delay_ms`, … | Timeouts and restarts. `max_restarts` is how many failed launches to retry before the node fails: 0 = fail on the first, -1 = try forever. Unset: 5 until a critical or just-updated node first runs, otherwise no limit. |
| `queue` | The node's [event queue](delivery.md#queues). A node on a cycle can't use `"when_full": "block"`, because blocking can deadlock there. |
| `delivery` | Redelivery: `max_attempts` (5) and `retry_delay_ms` (1 000). See [Delivery](delivery.md#acknowledgements-and-redelivery). |
| `dedup` | Drops [duplicates](delivery.md#duplicates) by a key. |
| `threads` | The cores a local plugin may use (1 = single-threaded, 0 = the plugin decides), passed as its manifest's `threads` says ([plugin specification](plugin-spec.md#55-the-thread-count)). Default: the node's [group](#groups) share, the plugin's `runtime_defaults.threads`, then `[director] plugin_threads`. Most of flwrs' plugins ask for one thread. For the codec, validate and crypto plugins it's also how many events the node works on at once: raise it when an event takes 0.1 ms of computing or more, such as a large document. |
| `credit_window`, `credit_bytes` | A producer's credit, in events and, for plugins counting bytes, in event bytes ([protocol, section 8](protocol.md#8-flow-control)). Default: the plugin's `runtime_defaults`, else `[hub]`. Changing them reconnects the plugin, without a restart. |
| `max_unacked_bytes` | Event bytes a consumer may have unacknowledged; lowers what the plugin asks for. |
| `requests` | Clusters: `cpu` cores and `memory_bytes` set aside for the node on an instance. Default: the plugin's `runtime_defaults` ([placement rules](cluster-placement.md#placement-rules)). |
| `allow_lossy_moves` | Clusters: automatic rebalancing may move the scene even though a move loses what this node keeps in its folder. Default: the scene's, else off ([clusters](cluster-failover.md#what-a-move-would-lose-scene-by-scene)). |

Unknown keys are refused.

### Uploaded files

Settings that name a file (a model, a certificate, an API document) take one uploaded to the node, up to `[scenes] max_upload_bytes`. A running node restarts when its file is replaced. A file that a setting names can't be deleted, and one that a secret setting names can't be downloaded.

### Remote nodes

A remote node's plugin runs on another machine and connects to the hub: over TLS with a token, with a client certificate, or over plain TCP with a token. The server needs a listener it can reach ([`[hub]`](configuration.md#hub), [`[hub.tls]`](configuration.md#hubtls); a sample config is [`remote-plugins.toml`](config-examples/remote-plugins.toml)), and the node's `remote_id` and token go on the plugin's command line and into `FLWRS_TOKEN`. A plugin the server has no package for is described by a **remote plugin definition**, which the web UI has a wizard for ([plugin specification](plugin-spec.md#4-remote-plugins)).

## Scene settings

### Defaults

A scene's `defaults` apply to every node that doesn't set its own:

| Default | What it sets |
|---|---|
| `durable` | [Durable queues](delivery.md#durable-queues). |
| `queue_store`, `spill_queue_store`, `durable_queue_store`, `cool_queue_store` | The [store](storage.md#choosing-stores) queues use, for all of them or per kind. |
| `remote_auth` (`token` or `mtls`), `require_tls` | How [remote nodes](#remote-nodes) sign in. |
| `preflight_retry` | How long to retry a pre-flight check that may still pass. |
| `blob_fallback` | Events too large for a node's queue travel as blobs. Default: [`[blobs] fallback`](configuration.md#blobs). |
| `trace_sample_rate` | The share of events [traced](operations.md#traces). |
| `mode`, `partitioning`, `replicas`, `tags`, `drain_timeout`, `allow_lossy_moves` | Clusters: [hot and cool scenes](hot-and-cool-scenes.md), [placement rules](cluster-placement.md#placement-rules). |

### Hop limit

Every handover of an event between nodes counts as a hop, and an event is dropped (and counted) once it exceeds the limit. That stops events from circling forever in a cycle. The limit is `[director] max_hops` (32) unless the scene sets its own `max_hops` (1 to 10 000), for complex scenes with long chains or deliberate loops:

```json
{ "name": "enrichment pipeline", "max_hops": 200, "defaults": { "durable": true } }
```

## Groups

Groups name sets of a scene's nodes with a shared policy. A node lists the ones it's in, in its config (`"groups": ["vision"]`); that alone never restarts it. A scene accepts **`resources`** groups, a shared core budget:

```json
{ "name": "cameras", "groups": [
  { "id": "edge", "family": "resources", "policy": { "limits": { "cpu": 8 } } },
  { "id": "vision", "family": "resources", "policy": { "limits": { "cpu": 4 } } }
] }
```

- Budgets of one scene nest or share no members. Saving a scene's settings without `groups` keeps them.
- A member's own `runtime.threads` counts against every budget it's in (more than a budget holds is a `check` problem). Members without one split what's left of their innermost budget equally, at least 1 each, within the budgets around it; what can't be divided evenly stays unused. A node whose share changes restarts with it.
- A node's core count is its own value, else its group share, else the plugin manifest's default, else `[director] plugin_threads`. `GET …/check` shows the result and its source per node.
- The budget is advisory: it sets how many threads each plugin is told to use, and pins nothing to a CPU. It applies to local nodes whose plugin takes a core count; other members get a warning and don't count.
- **`placement`** groups say which machines may run the scene (labels, taints, other scenes to stay near or away from). They matter in a cluster: see [placement rules](cluster-placement.md#placement-rules).
- **`execution`** groups are refused in a scene, because each node is a process of its own. They apply inside a plugin's own graph, as in the [vision source](../plugins/cv_source/README.md). A `.flwr` file that has them still imports, with a problem that keeps the scene from being enabled.

## Reservations

A plugin can mark a setting as naming something its node uses exclusively: a device, a file or folder, or a remote location such as a bucket prefix (`x-flwrs-resource`, see the [plugin specification](plugin-spec.md#3-node-settings-the-launch-args-schema); the vision source's camera and the serial ports do). The server keeps a reservation per node: overlapping ones (the same device, a folder and a file in it, a bucket and a prefix of it), in a scene or across enabled scenes, are a `check` problem, and the server takes a scene's reservations before starting its nodes, so a clashing scene doesn't start and a clashing update doesn't apply. Plugins can also reserve while they run (the [`RESERVATIONS` capability](protocol.md#20-reservations-capability-reservations)). Devices are compared by the string each node names, so two names for one camera aren't recognised as the same; remote nodes reserve only remote locations.

## Drafts and batches

Each change through the ordinary requests is committed, and a running scene reloaded, at once. To restructure a scene without its intermediate states running, edit a **draft** and submit it, or send a **batch**.

### Drafts

The web UI always edits a draft. There's one per scene, shared by every client (`/api/scenes/by-id/{id}/draft…`):

- `POST …/draft` starts one from the live graph (any draft edit does too); `GET` shows it, `DELETE` discards it. Every node and edge in it carries its state against live: `unchanged`, `added`, `changed` (with the `parts` that differ: `name`, `plugin`, `config.<key>`, `uploads`), or `removed` (kept as a shadow, until `…/restore`). Node and edge ids are the live ones.
- Its graph is edited with the same requests as live, under `…/draft`: `PUT …/draft/settings`, `…/draft/nodes…`, `…/draft/edges…`, `…/draft/nodes/by-id/{node_id}/uploads/{name}`. A draft takes an **incomplete node** (one that doesn't validate against its plugin yet; its configurator runs once it does); structural errors (an unknown plugin, an unreadable config, a broken graph rule) are refused as live.
- `GET …/draft/diff` lists what would change; `GET …/draft/check` is the scene check on the draft.
- `POST …/draft/submit` (`{"base_revision": n, "disable": false}`, both optional) commits it in one transaction: one revision, one reload (only changed nodes restart), and the draft goes. An enabled scene takes a draft only without problems, unless `disable` disables it in the same step.
- If live changed since the draft started (direct edits, a batch), submit asks for a **rebase** first: `POST …/draft/rebase` merges per node, edge and the settings what changed on one side only, and marks what both sides changed as a **conflict**; `POST …/draft/resolve` (`{"target": "node", "id": "…", "keep": "draft" | "live"}`) settles each before submitting.

### Batches

`POST /api/scenes/by-id/{id}/graph/batch` takes a list of operations (`op`: `update_scene`, `create_node`, `update_node`, `delete_node`, `create_edge`, `update_edge`, `delete_edge`), each checked as its own endpoint checks it, in order. Created nodes and edges can take a `key`, and later operations name them `"$<key>"`. Everything is then written in one transaction, with one revision and one reload; nothing is written if an operation fails (its index is in the error: `ops[2] (create_edge): …`). `base_revision` makes it refuse (409) if the scene changed meanwhile.

```json
{ "base_revision": 7, "ops": [
  { "op": "create_node", "key": "parse", "plugin_id": "script-transform", "config": { "launch_args": { "script": "return payload" } } },
  { "op": "delete_edge", "id": "01J…" },
  { "op": "create_edge", "source_node_id": "01J…", "target_node_id": "$parse" }
] }
```

## Tunnels between scenes

Two node types are built into the server (listed with the plugins, under *Flow*): a **tunnel sink** publishes the events it receives under a **broadcast id**, and every **tunnel source** with that id, in any scene (its own included), emits them through its own edges. So one scene's events can feed others without a network hop in between.

- A broadcast id has **one sink** on the server: saving a second is refused (an import that brings one is a `check` problem). Sources may be many.
- The sink declares the events' **payload schema**; its sources carry a copy the server keeps up to date (a change to the sink's schema reloads the running scenes with its sources).
- The sink's **transport**: `push` (the default) or `log`. With push, a source receives events **while its scene runs**, into its own queue (memory, spill or durable, as configured), which never holds the sink back: when it's full, events are dropped by its `when_full` policy (`drop_newest` by default; `block` isn't used). A sink with no running source drops its events (counted as `unsubscribed`). With a log, the sink appends its events to a log in a store (kept for `retention`, up to `max_bytes`), and each source reads it from its own place, kept in the store: what came while it was stopped included (`start_from`: `latest` or `earliest`, for its first run).
- In a cluster, a tunnel's ends may run on different instances: see [docs/cluster.md](cluster-placement.md#tunnels-across-instances).
- Events keep their trace across the tunnel, and the hop count goes on (the receiving scene's hop limit applies).

## Catching errors

The **error catch** (built in, under *Flow*) turns failures in its scene into events, to route like any others: to a debug sink, an alert, a retry branch.

- **Kinds** (`kinds`): `dead_letter` (an event given up on), `mapping_error` (an edge's mapping failed), `plugin_error` (a plugin reported an error) by default; `dropped` (a full queue, the hop limit) `duplicate` (not queued: its key was seen, `runtime.dedup`) and `node_failed` (a node failed or restarted) when asked for.
- **Whose** (`nodes`, `groups`): every node of the scene by default, or the named nodes and the members of the named groups. Several catch nodes per scene are fine; failures at catch nodes themselves aren't caught.
- **The event**: what happened, where (node, plugin, edge, target) and when, the failed event's ids, hop count and attempts, and its payload as JSON text (`include_payload`, cut at `max_payload_bytes`). It continues the failed event's trace.
- It never slows the failing nodes down: its queue drops when full (`drop_newest` by default), and it catches only while its scene runs.

## Injecting test events

An event can be sent into a running scene as if a node had emitted it: once, or on a repeat, from the node window's *Inject* tab or with `POST …/nodes/by-id/{node_id}/inject`. The payload is a set of values or a Lua script that makes one, and a node can keep presets. Sources and transforms take injected events; to test a sink, inject into the node in front of it.

## Moving scenes between servers

A scene can be exported from one flwrs server and imported into another, ready to run there with the same configuration:

```sh
curl -o line3.flwr http://source:8080/api/scenes/by-id/<id>/export          # tokens left out
curl -o line3.flwr "http://source:8080/api/scenes/by-id/<id>/export?include_secrets=true"
curl -o line3.far "http://source:8080/api/scenes/by-id/<id>/export?format=far"   # with the nodes' files
curl -F file=@line3.flwr http://destination:8080/api/scenes/import
```

- **The file** (`.flwr`, `application/vnd.flwrs.scene`) holds the scene's name, hop limit and defaults, every node (type, plugin id and version, config, the list of its uploaded files) and every edge (with its mapping). Format: the ASCII magic `FLWR`, a u32 little-endian length, the format version (`1.0.0`), then a protobuf `SceneFile` ([`app/schema/scene_file.proto`](../app/schema/scene_file.proto)).
- **Secrets:** remote nodes' tokens and the plugins' secret settings are left out unless you export with `include_secrets=true`. Treat such a file like a password. Without them, the imported nodes need them set again (the import warns which) before the scene can be enabled.
- **Uploaded files:** `?format=far` exports a `.far` archive: a ZIP of the scene file and the nodes' uploaded files (a secret setting's file only with secrets). The import also takes a ZIP, tar or tar.gz with one `.flwr` at its root: files are matched by content (SHA-256) wherever they are in it. Uploads the import doesn't carry are reported, and the scene can't be enabled until they're uploaded. Limits: `[scenes] max_import_bytes` (the file, and what an archive unpacks to) and `max_import_entries`.
- **Ids:** an import always creates a new scene with new node and edge ids, so the same file can be imported twice. Remote nodes keep their `remote_id` (the export fills it in from the node id if it was never set), so remote plugins don't need to be restarted with new ids.
- **Mappings travel with the scene** (as JSON, Lua code included), and the destination checks them against **its** plugins and build: a mapping that names a field the destination's plugin version doesn't have, Lua code with a syntax error, or any Lua on a server built without Lua support is reported as a problem (blocking enabling), not an import error. Only an invalid mapping shape (e.g. a malformed path) makes the file itself invalid.
- **Imports always arrive disabled.** The file's own structure is checked strictly (422 with every problem). Plugins the destination doesn't have, or has with another type, don't block the import: they're reported as `problems` (in the import response and by `…/check`), and enabling is refused until they're fixed, e.g. by uploading the plugin. A different plugin version is only a warning.

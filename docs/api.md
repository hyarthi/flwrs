# API overview

Everything the web UI does goes through the REST API, so scripts can do it too. This page lists what's there. The exact requests and answers are in the OpenAPI document that every server serves at `/api-docs/openapi.json`, and in Swagger UI where it's turned on ([`[http] swagger_ui`](configuration.md#http)).

- [Calling it](#calling-it)
- [Scenes](#scenes)
- [Plugins](#plugins)
- [Status and live updates](#status-and-live-updates)

## Calling it

With a [secret key](running.md#access-keys-and-tokens), send it as a bearer token. Without one, only this machine gets in.

```sh
curl -H "Authorization: Bearer $(cat flwrs.key)" http://localhost:8080/api/scenes
```

- **Errors** are JSON: `{"error": "…", "details": ["…"]}`. An invalid request gets a **422** with every problem listed in `details`, not only the first.
- **Lists are paged** with `offset`, `limit` (at most 200) and `q`, a search.
- **In a cluster,** any instance answers for all of them ([clusters](cluster-operations.md#any-instance-answers)).

A complete example, from an empty server to a running scene, is in the [quickstart](../README.md#quickstart).

## Scenes

| Request | Purpose |
|---|---|
| `GET/POST /api/scenes`, `GET/PUT/DELETE /api/scenes/by-id/{id}` | List, create, get, update (`name`, `max_hops`, `defaults`, `groups`), delete scenes (deleting removes nodes, edges and queued events). |
| `POST /api/scenes/by-id/{id}/enable`, `…/disable` | Run or stop the workflow. Enabling requires every node's plugin to be installed, and a clean pre-flight. |
| `POST /api/scenes/by-id/{id}/preflight`, `…/nodes/by-id/{node_id}/preflight` | Run the nodes' **pre-flight checks** without starting anything (`?draft=true` for the draft): plugins with a configurator can check this machine (files, devices, models) before a node starts. Per node: checked or skipped, `problems` (each `retryable` or not) and `warnings`. |
| `GET/POST /api/scenes/by-id/{id}/nodes`, `GET/PUT/DELETE …/nodes/by-id/{node_id}` | Manage nodes. A node runs a registered plugin; its `type` is the plugin's type. |
| `GET/POST /api/scenes/by-id/{id}/edges`, `GET/PUT/DELETE …/edges/by-id/{edge_id}` | Manage edges. A SINK can't send and a SOURCE can't receive; at most one edge per direction between two nodes. |
| `GET /api/scenes/by-id/{id}/export`, `POST /api/scenes/import` | Move a scene to another server as a `.flwr` file or a `.far` archive with its nodes' files ([moving scenes](scenes.md#moving-scenes-between-servers)). |
| `PUT/GET/DELETE …/nodes/by-id/{node_id}/uploads/{name}`, `GET …/uploads`, `GET …/uploads/{name}/content` | Files uploaded to a node, for settings that name one (a model, a certificate, a spec). Raw body, up to `[scenes] max_upload_bytes`. A running node restarts with the new file; a file a setting names can't be deleted, and one a secret setting names can't be downloaded. |
| `DELETE …/nodes/by-id/{node_id}/workdir` | Empty a node's folder (the plugin's state and caches), while the scene is disabled. |
| `GET /api/scenes/by-id/{id}/check` | Whether the scene can run here: `launchable`, `problems` (block enabling), `warnings`; and by node id, the core count each local node effectively gets (`threads`) and the devices it claims (`devices`). |
| `GET /api/scenes/by-id/{id}/status` | What the scene is doing right now ([status](operations.md#status)). |
| `GET /api/scenes/stream` | The scenes list, live (Server-Sent Events; the web UI's list): `scenes` (every scene with its node and edge counts and its check, sent first and after each change to scenes or plugins), `status` (each running scene's state and event counters, every `[scenes] stream_interval_ms`, 1 s by default). |
| `…/scenes/by-id/{id}/draft…` | The scene's **draft**: edit the graph apart from the live one, then submit it at once ([drafts](scenes.md#drafts)). |
| `POST /api/scenes/by-id/{id}/graph/batch` | Several changes to the live graph in one step, all or nothing ([batches](scenes.md#batches)). |
| `GET /api/scenes/by-id/{id}/stream`, `…/nodes/by-id/{node_id}/logs/stream`, `PATCH …/layout`, `POST …/mapping/test` | What the web UI's scene view uses: the scene, its draft, its check and its status, live (Server-Sent Events); a node's recent logs, live; node and edge positions on the canvas (layout only, never a change to the scene); an edge mapping tried on a sample event. |
| `GET …/nodes/by-id/{node_id}/live`, `…/live/{channel}/stream` | A running node's **live channels** (plugins with `LIVE_FEED`): the list, and one channel as a stream, JSON as Server-Sent Events, images as `multipart/x-mixed-replace` for an `<img>`. Watching a channel is what makes the plugin produce it. Kept in memory only. |
| `POST …/nodes/by-id/{node_id}/configure`, `…/describe` | Run a node's configurator again on its saved settings; ask it about uploaded files without storing anything (what an editor prefills for a picked file). |
| `DELETE /api/scenes/by-id/{id}/spool`, `…/nodes/by-id/{node_id}/spool` | Start the queues of the scene's nodes over, or one node's: the lever for corrupted, overflowing or lagging spool files. Every queued event goes, including those handed to a plugin and not acknowledged yet (they aren't delivered again), and spool files are deleted (running queues start fresh ones). For a disabled scene, that's what its durable queues kept. Also brings back a durable queue whose file couldn't be opened. Returns `purged_events`. |
| `GET /api/tunnels` | **Scene tunnels**: every broadcast id with its tunnel sink and sources, and their scenes ([tunnels](scenes.md#tunnels-between-scenes)). |

To keep scenes as files in a repository, and have a script or the Kubernetes operator put them on the server, use [managed scenes](managed-scenes.md).

## Plugins

| Request | Purpose |
|---|---|
| `POST /api/plugins` with multipart field `file` | Upload and register a package. Responds 201; 409 if the id exists; 422 with a list of every problem if the package is invalid. |
| `GET /api/plugins`, `GET /api/plugins/by-id/{id}` | List or get registered plugins (with `node_defaults`: what a node gets for each run-time setting it leaves out). |
| `GET /api/plugins/by-id/{id}/launch-args-schema` | The plugin's launch-args JSON Schema. |
| `GET …/by-id/{id}/ui/{icon\|docs}`, `…/definitions/{path}`, `…/templates/{path}`, `…/graph-catalogs/{path}` | Files the package names for editors: its icon and docs (its README), a code field's definitions (completion), a field's template, a graph setting's catalog (node types and ports). Only those files, sandboxed. |
| `POST /api/plugins/remote`, `GET/PUT …/by-id/{id}/definition`, `GET …/by-id/{id}/export` | **Remote plugin definitions**: a plugin that runs elsewhere, described here (type, payload schemas, settings) so its nodes can be placed, wired and checked; the web UI has a wizard for them. Need the admin token or loopback, not `allow_upload` (they run nothing here). |
| `PUT /api/plugins/by-id/{id}` with multipart `file` | Upgrade. The id and type must stay the same; refused (409) if any scene node's `launch_args` would become invalid. |
| `DELETE /api/plugins/by-id/{id}` | Deregister and remove the files. Refused (409) while scene nodes use the plugin. |

Installing, upgrading and deleting plugins must be [allowed](running.md#installing-plugins).

## Status and live updates

`GET /api/scenes/by-id/{id}/status` and `GET /api/status` are described in [Operations](operations.md#status), the health probes [there](operations.md#health-probes) too. Paths ending in `/stream` send Server-Sent Events.

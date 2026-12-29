# Managed scenes

A scene can be kept outside flwrs, as data in a repository, by something that puts it on the server and keeps it as the data says: its **manager**. On Kubernetes that's the [operator](../operator/README.md) with its `Scene` resources; elsewhere a script or a CI job does with the API below.

A managed scene is changed by its manager alone. In the web UI and the rest of the API it can be looked at, its status, stats, logs and events read, its nodes moved about on the canvas, events injected and queues purged; everything else is refused (409, naming the manager). Drafts too: change the data instead.

## Putting a scene

`PUT /api/scenes/managed/{manager}` with the whole scene. `{manager}` is the manager's own name for it (percent-encoded, at most 400 bytes), say `git:flows/orders`; the scene is found by it, not by an id.

```json
{
  "scene": { "name": "Orders", "max_hops": null, "defaults": { "durable": true }, "groups": [] },
  "enabled": true,
  "nodes": {
    "tick": { "plugin_id": "ticker", "config": { "launch_args": { "interval": "1s" } } },
    "log": { "plugin_id": "debug-sink", "position": { "x": 300, "y": 0 } }
  },
  "edges": [{ "from": "tick", "to": "log", "mapping": null }]
}
```

- `scene`, a node's `config` and an edge's `mapping` are what they are in the rest of the API.
- **Nodes go by keys** you choose (letters, digits, `-`, `_`, `.`). A node keeps its id, and with it its queue and state, while it keeps its key; renaming a key makes a new node.
- **It can be asked again and again.** The server compares: what's the same isn't touched, and a scene that's the same altogether isn't reloaded (`"changed": false`). What isn't in the request goes.
- **All or nothing:** a request with a mistake changes nothing (422; the details name the node or edge).
- **Secrets** go into the config with the rest, each time: one left out is unset.
- If the scene can't be enabled, it's put in place all the same and `not_enabled` says why, for instance because a plugin's file is missing. Ask again later.
- `position` is optional. Without it, a node is wherever people put it.

The answer has the `scene` (with its `id`), `changed`, `nodes` (key → node id) and `not_enabled`.

**Files** a node's settings name are uploaded apart, as bytes: `PUT /api/scenes/managed/{manager}/nodes/{key}/uploads/{name}`. Put the scene, then its files, then the scene again to have it enabled. `GET …/uploads` lists them with their SHA-256, to skip those that are there.

`GET /api/scenes/managed/{manager}` answers the scene, `DELETE` deletes it.

## Letting go

`POST /api/scenes/by-id/{id}/release` (**Release…** in the web UI) takes the scene from its manager: it stays as it is, keeps running, and can be changed like any other.

A manager that sends the `scene_id` it got in an earlier answer is then refused (409) instead of making the scene a second time, until the released scene is deleted.

An exported or copied scene isn't managed.

# Debug sink

Keeps every event it receives, so you can look through them, search them and watch them arrive: in the web UI's **Events** panel of a scene, the node's **Events** tab, or through the REST API (`GET /api/scenes/by-id/{id}/nodes/by-id/{node_id}/events` and `…/events/stream`).

Connect it anywhere: an edge **without a mapping** delivers events as they are. On an edge with a mapping, the mapping's output keeps only the fields the node's **Payload schema** declares (empty by default).

## How events are kept

Events go into SQLite files in the node's folder (`events/`), one per **file period** (`1h` by default, aligned to UTC). Old files are removed whole: beyond **most files** (48), beyond **most bytes** (256 MiB, all files together), or when their period ended longer ago than **oldest** (unset). The file being written is never removed.

Each entry keeps the event's metadata (event id, trace id, origin node, hops, create time), when it arrived, its delivery attempt, its size and its payload. Payloads larger than **largest payload kept** (1 MiB) are kept without their contents.

**Blobs.** A payload field may hold a blob reference (`BLOB_REF`): bytes in the server's blob store, which deletes them once the event is acknowledged. With **keep blobs' contents** (`keep_blobs`, on by default) the sink reads each blob before it acknowledges the event and keeps its contents with the reference; the payload's JSON then shows the reference's own form with the contents beside it:

```json
{ "blob": { "id": "…", "size": 10, "content_type": "text/plain" }, "text": "hello blob" }
```

`text` for contents that are UTF-8, else `base64`. A blob that can't be read now (the hub's connection) fails the event, retryably; one the hub no longer has is kept as `"error": "…"` beside the reference. The blobs count toward the largest payload kept: when they and the rest are larger, nothing is read and the payload is kept without its contents. Off: only the reference (`{"blob": {…}}`) is kept. The setting comes to the plugin in the `KEEP_BLOBS` environment variable (`true` / `false`).

With **text search** on (the default), payloads are indexed as JSON text, so the events can be searched for any part of their contents (three characters or more use the index; shorter text is scanned).

Entries are numbered in the order they arrived; the numbers go on across restarts. When every file is gone (removed by hand), the log starts over under a new log id. The log is diagnostics, kept in the node's folder on purpose: when its scene moves to another server of a cluster, the log there starts over (a new log id) and the old one stays behind.

**Log each event** also writes a line per event to the node's log.

## Reading the log

The server reads the log over the plugin's hub connection (the `EVENT_LOG` capability, `docs/protocol.md`), so history is available while the node runs. Pages are newest or oldest first, filtered by time, event id, trace id, origin node and text; a stream follows new entries as they arrive.

Each event is acknowledged once it's written. A write failure (a full disk) is answered with a retryable NACK.

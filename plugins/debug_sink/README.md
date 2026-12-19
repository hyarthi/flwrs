# Debug sink

Keeps every event it receives, so you can look through them, search them and watch them arrive: in the web UI's **Events** panel of a scene, the node's **Events** tab, or through the REST API (`GET /api/scenes/by-id/{id}/nodes/by-id/{node_id}/events` and `…/events/stream`).

Connect it anywhere: an edge **without a mapping** delivers events as they are. On an edge with a mapping, the mapping's output keeps only the fields the node's **Payload schema** declares (empty by default).

## How events are kept

Events go into SQLite files in the node's folder (`events/`), one per **file period** (`1h` by default, aligned to UTC). Old files are removed whole: beyond **most files** (48), beyond **most bytes** (256 MiB, all files together), or when their period ended longer ago than **oldest** (unset). The file being written is never removed.

Each entry keeps the event's metadata (event id, trace id, origin node, hops, create time), when it arrived, its delivery attempt, its size and its payload. Payloads larger than **largest payload kept** (1 MiB) are kept without their contents.

With **text search** on (the default), payloads are indexed as JSON text, so the events can be searched for any part of their contents (three characters or more use the index; shorter text is scanned).

Entries are numbered in the order they arrived; the numbers go on across restarts. When every file is gone (removed by hand), the log starts over under a new log id. The log is diagnostics, kept in the node's folder on purpose: when its scene moves to another server of a cluster, the log there starts over (a new log id) and the old one stays behind.

**Log each event** also writes a line per event to the node's log.

## Reading the log

The server reads the log over the plugin's hub connection (the `EVENT_LOG` capability, `docs/protocol.md`), so history is available while the node runs. Pages are newest or oldest first, filtered by time, event id, trace id, origin node and text; a stream follows new entries as they arrive.

Each event is acknowledged once it's written. A write failure (a full disk) is answered with a retryable NACK.

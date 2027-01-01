# Event delivery

What happens to an event between the node that sends it and the node that receives it: where it waits, what happens when a queue is full, when it's delivered again, and what survives a crash.

| You want | Use | Costs |
|---|---|---|
| Lowest latency, and losing events on a restart is fine | Memory queues (the default) | Nothing |
| To ride out bursts larger than memory | [Spill to disk](#spill-to-disk) | Disk writes while it spills |
| Events to survive a restart or power loss | [Durable queues](#durable-queues) | A commit per batch of events |
| Fresh data over complete data | `"when_full": "drop_oldest"` | The oldest events, when the queue is full |

**In short:** delivery is at-least-once for plugins that acknowledge events (the Rust SDK's do). A consumer may see an event twice, never silently lose one, as long as the server runs; with a durable queue, across restarts too.

- [Queues](#queues)
- [Spill to disk](#spill-to-disk)
- [Acknowledgements and redelivery](#acknowledgements-and-redelivery)
- [Durable queues](#durable-queues)
- [Duplicates](#duplicates)
- [Event size](#event-size)
- [Starting a queue over](#starting-a-queue-over)

## Queues

Every node that receives events has an inbound queue, set up in its [`runtime.queue`](scenes.md#running). By default it holds up to 1 024 events or 64 MiB in memory.

When it's full, `when_full` decides:

- **`block`** (the default): the producer waits, up to `block_timeout_ms`, and slows down with it.
- **`drop_newest`**: the incoming event is dropped.
- **`drop_oldest`**: as many of the oldest queued events as needed are evicted to fit it. `max_evictions` caps how many one incoming event may evict: if fitting it would take more, nothing is evicted and the incoming event is dropped instead, so one unexpectedly large event can't empty the queue (no limit by default).

All queues share a hub-wide budget (`[hub] max_inflight_bytes`, 512 MiB). When it's used up, a `drop_oldest` queue evicts its own oldest events to make room, never another queue's.

## Spill to disk

A spilling queue (`"queue": {"spill": {"enabled": true}}`, or `[director] spill_default = true` for all) keeps its first events in memory and puts the rest in its [store](storage.md), by default a SQLite file per queue under `[director] spool_dir`. The order is kept exactly.

- **Limits:** `memory_max_events` / `memory_max_bytes` (256 / 8 MiB) in memory, `disk_max_events` / `disk_max_bytes` (1 000 000 / 1 GiB) in the store. A free-space guard (`[director] spill_min_free_bytes`, 1 GiB) keeps a burst from filling the disk.
- **Memory stays flat:** of the events on disk, memory holds only an index of the oldest `index_max_events` (65 536, 16 bytes each), topped up from the file as it runs low.
- **It isn't durable:** the file is deleted when the node or its scene stops.
- **It's for bursts:** on SD cards and cheap flash, a permanently slow consumer wears the storage out.

## Acknowledgements and redelivery

For a plugin that offers `ACKS` (the Rust SDK does), the hub keeps every event it delivered until the plugin acknowledges it, at most the plugin's window at a time.

- **It delivers an event again**, with the same `event_id` and a higher attempt number, after a disconnect, a crash, or a refusal that asks for a retry (a NACK, after `retry_delay_ms`).
- **It gives up** after `max_attempts` deliveries: the event is dead-lettered, that is dropped, logged and counted. An [error catch](scenes.md#catching-errors) can turn it into an event.
- **Plugins without `ACKS`** get each event at most once.

A changed node keeps its queue across a reload, unless its queue kind changes (spill or durable switched on or off).

## Durable queues

With `"queue": {"durable": true}` (or the scene's `defaults.durable`), every event is committed to the node's queue store before its producer is told it's taken, and stays there until the consumer acknowledges it. So it survives a server restart or a power loss.

- **Limits** are the spill ones (`spill.*`): memory is a cache of the oldest events, and the disk limits make the queue full.
- **When its scene is disabled**, the queue's file stays, and its events are delivered when the scene runs again (or [dropped](#starting-a-queue-over)).
- **Files of deleted scenes** and removed nodes are deleted, also at start-up.

Durable queues can also live in a database or a message broker instead of a file: see [Storage](storage.md).

## Duplicates

With `runtime.dedup` (off by default), a node drops events whose **idempotency key** it was given before. The key is read from the event as the node receives it (after the edge's mapping): `key` (dot paths, e.g. `["order.id"]`), a `template` or a `lua` script. `window` (`1h`; 1 s to 30 days) says how long a key is remembered from when it was first seen, `max_keys` (100 000) how many. A repeat isn't queued: its producer is answered as if it was, the node counts it as `deduplicated`, and an error catch can turn it into an event (kind `duplicate`). Changing the setting doesn't restart the node; purging the node's queue forgets its keys.

- **What it catches:** a client sending a request again after a lost answer, a source reading a record twice, an upstream node that ran again and sent the same content.
- **What it doesn't:** repeats after the window, or once more than `max_keys` newer keys came; events without the key (every field missing or null, an empty text, `nil`), which always go through. **Two different events with the same key count as one: the second is lost**, so pick a key that names the event, not the thing it's about.
- **A key counts once its event is queued** (for a durable queue: stored), so a push that failed doesn't swallow the retry. It says nothing about delivery: an event the plugin gets again because its ack was lost has been queued once.
- **Where keys are kept:** in memory, forgotten when the scene stops, the server restarts or the scene moves. With `store: true` also in the node's queue store (for a memory queue, or one on a message broker, in the store its spill queue would use: a database or file store). Keys are written in batches just after their events, so a crash in between can let a repeat through; so can a store that doesn't answer (logged, and events keep flowing). Where several instances feed the node, see [duplicates across instances](cluster-failover.md#duplicates-across-instances).

To drop repeats as a step of the scene instead, use the [dedupe](../plugins/dedupe/README.md) preset.

## Event size

An event larger than a node's own limits is still accepted on its own (into an empty queue, or onto an empty disk), since it only uses the shared budget for a while. Only an event larger than the hub-wide limit (`max_inflight_bytes`) is dropped, with a WARN.

Larger events can travel as **blobs**: with the scene's `defaults.blob_fallback` (or `[blobs] fallback`), an event too large for its queue is kept in the blob store, and only a reference is queued ([configuration](configuration.md#blobs)).

## Starting a queue over

`DELETE /api/scenes/by-id/{id}/spool`, or `…/nodes/by-id/{node_id}/spool` for one node, empties the queues: the way out of corrupted, overflowing or lagging spool files. Every queued event goes, including those handed to a plugin and not acknowledged yet, and spool files are deleted (running queues start fresh ones). It also brings back a durable queue whose file couldn't be opened. The answer says how many events went (`purged_events`).

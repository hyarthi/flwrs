# Failover and moves

What happens in a [cluster](cluster.md) when a scene goes from one instance
to another: how long it's down, what it keeps, and what it can lose. This
is about hot scenes; for the others see
[partitioned](hot-and-cool-scenes.md#when-slots-move) and
[cool scenes](hot-and-cool-scenes.md#when-an-instance-dies).

## How long a scene is down

When an instance stops gracefully (SIGTERM,
a restart, a drain), each of its scenes is released as soon as it has
stopped, and its next instance starts it at once: the gap is the stop and
the start. When an instance dies (killed, crashed, cut off), its scenes
wait for its leases to run out on the database's clock: `lease_ttl`
(15 s), then up to `check_every` (5 s) until the assigner sees it gone and
places them elsewhere (if the dead instance was the assigner, another takes
that role meanwhile), then their start: about 20 s plus the plugins' start
by default. A shorter `lease_ttl` (3 s at least) narrows the window, at the
price of more database writes and an instance more easily taken for dead
when the database is slow. An instance that froze in the middle of a
database write can hold the others up for another `lease_ttl`, or a few
([locks of a stalled instance](cluster-how-it-works.md#how-instances-work-together)).

## What a move would lose, scene by scene

Each scene's check (in
cluster mode) says what moving it would lose, and the Cluster page shows it
beside each placement (searchable: `lossless`, `drainable`, `lossy`,
`pinned`):

- **lossless:** nothing (durable queues, state kept on the server or in a
  database, remote nodes);
- **drainable:** the events in memory or spill queues, and state a plugin
  declares gone once drained (`lossless_drain`): a drain-move delivers
  them before the scene moves;
- **lossy:** state nodes keep in their folders (`state.backend` `local`).
  One exception isn't listed: the NATS source's KV and object store
  watches on `local` lose their place on a move (they start over by their
  `start`), but count as lossless, so rebalancing may move them. Keep their
  place on the server or in a database where that matters.

Automatic rebalancing will move a scene only when it loses nothing a drain
can't save, or when every node that would lose its state allows it:
`allow_lossy_moves` in the node's `runtime`, else the scene's `defaults`,
else no. A scene that isn't allowed is **pinned**: its check says which
nodes pin it. Failover (an instance gone) and drains move every scene
regardless.

## Drain-moves

When a scene leaves an instance that's still alive (the
instance is drained or stopped gracefully, or the scene no longer fits
there), it isn't simply stopped. Its ingest stops first: its sources stop
(remote ones reconnect and follow the scene), tunnel sources stop taking
what their sinks publish, repeating inject presets stop, and injects are
refused (409). Its transforms and sinks run on until its memory and spill
queues are empty. Then it stops, and its next instance starts it. A plugin
that declares `lossless_drain` empties what it holds as it stops. So a
drain-move loses only what local plugin state holds. While it waits, the
scene's status carries `drain` (when ingest stopped, when the move goes
on regardless, the events left), and the scene's Stats tab says so. A
scene with only durable queues (or none) doesn't wait.

The wait is bounded: by the scene's `defaults.drain_timeout` (`30s`, `5m`;
1 s to 1 day), else `[cluster] drain_timeout`. At a graceful stop, it also
ends a little before that stop gives up on its scenes. Past it, the move
goes on and what's left in those queues is lost (a WARN says how much).
A move made by [rebalancing](cluster-placement.md#rebalancing) that may not lose events is
given up there instead: the scene keeps running where it was. It also
ends at once if the instance loses the scene's lease (another
instance may run it by then), or if the scene is disabled or deleted. The
gap while ingest is stopped is the price: telemetry counts drain-moves
(`flwrs.cluster.scenes.drain_moves`), those that ran out of time
(`.drain_timeouts`) and the time ingest was stopped (`.drain_gap`, ms
summed). Failover after an instance died can't drain: what its memory and
spill queues held is lost.

Remote plugins follow a moving scene: the instance it leaves closes
their connections without telling them to stop, and they reconnect, to
be redirected or passed through to its next instance.

## What a move keeps and loses

The new instance starts the scene as a
restart would:

- **Durable queues** are kept: the new instance takes them over from the
  shared queue store, and what wasn't acked is delivered again (at least
  once).
- **Memory and spill queues** start empty: a drain-move delivers their
  events first (within its time limit); after a failover what they held is
  lost. Use durable queues where an event must not be.
- **Plugin state** moves with the node when the node keeps it on the
  server or in a database: the stateful plugins (the script transform, the
  accumulator and its presets, kv, the file source, the SQL source, the
  MySQL change stream's position, the NATS source's KV and object store
  watches) take `state.backend` `server` or
  `database` for that (kv: its `backend`, Redis too), and each commit is
  fenced by the scene's lease, so an instance that lost the scene can't
  write over its successor's state ([where a node keeps its
  state](plugins.md#where-a-node-keeps-its-state)). With `local` (the
  default) it's in the node folder and stays behind: on the new instance
  the node starts over (a source may send again what it had sent, or,
  started from "now", skip what happened in between); the scene check
  warns about such nodes in cluster mode. PostgreSQL's change stream needs
  nothing: its replication slot is its checkpoint.
- **Node folders** are each instance's own, and some plugins keep things
  there (or in memory) on purpose, as diagnostics or buffers rather than
  state, so they don't move: the debug sink's event log (the new instance
  starts a new log), the push sinks' replay rings (subscribers resuming
  after a move get a gap marker), the vision source's tracks (objects are
  tracked again from the first frame), the file sink's batch spool (flushed
  when the node stops gracefully, as a drain or a planned move does; only
  a crash leaves an unflushed batch behind, sent once that instance runs
  the node again).
- **Plugins** start fresh: events inside a plugin that weren't acked are
  redelivered from durable queues; counters and live feeds start over.
- **Devices and local paths** are a machine's own: a scene that needs one
  only one instance declares (a camera, a serial port) has nowhere to go
  while that instance is down.
- Sources' outside clients reconnect: an HTTP client's request in flight
  fails and is retried by the client, MQTT brokers redeliver to persistent
  sessions, remote plugins reconnect to wherever the scene runs then.

## How a scene changes hands

- **Moving.** When a scene must move (its instance died, left or no longer
  fits, or it was disabled), its old instance stops it and only then
  releases its lease; the new one starts it once it gets the lease. If the
  old instance died, that's when its lease expires (`lease_ttl`). So two
  instances never run a scene at once, unless one keeps running it past
  its lease (an instance cut off from the database stops its scenes when
  its leases lapse).
- **Queues after a move.** Memory and spill queues start empty on the new
  instance, as after a restart. A durable queue's events are in the shared
  queue store, and the new instance takes them over: what wasn't acked is
  delivered again (at least once, as after a restart). An instance that
  lost a scene's lease without noticing yet (stalled, or cut off from the
  cluster database but not from the queue store) can't touch the queues
  meanwhile: each scene's queues are **fenced** by its lease's epoch (the
  queue store's `slot_fences`, per slot; an ordinary scene has one). The instance taking a scene over raises
  the fence to its own lease's epoch before it opens any queue, and every
  write to a queue (adding events, deleting delivered ones, dropping it)
  first checks, in its own transaction, that the fence is still the one
  the queue was opened under. The old instance's writes are then refused
  (logged as warnings, `fenced`): its producers are told their events
  weren't taken, and it stops the scene as soon as it sees its lease is
  gone. (On MySQL / MariaDB a fenced queue's emptied table isn't truncated,
  since a truncate commits on its own.)
- **Stopping an instance.** A graceful stop (SIGTERM, Ctrl+C) stops its
  scenes, releasing each lease as its scene stops, so the others take them
  over at once; a killed instance's scenes wait for their leases to expire.

## Duplicates across instances

A node's dedup by an idempotency key ([`runtime.dedup`](delivery.md#duplicates))
remembers keys on the instance that queues the event:

- **Hot scenes on one instance** need nothing more, but the keys are in
  memory and a move forgets them. With `store: true` the next owner reads
  them back.
- **Scenes on several hosts, and cool scenes:** several instances put
  events in a node's queue, each knowing only its own keys. With
  `store: true` each also looks a key it doesn't know up in the store (a
  query per event). Without it, a repeat that arrives through another
  instance goes through.

Keys are written just after their events (within about 50 ms). A repeat
that reaches another instance before that, or an owner taking over from
one that died before writing, may go through: dedup makes repeats rare,
it doesn't make delivery exactly once.

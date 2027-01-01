# Hot and cool scenes

In a [cluster](cluster.md), every scene is either **hot** or **cool**. That decides how its nodes are spread over the instances (the cluster's servers), and what happens when one of them goes away. On a single server there's no difference: a cool scene runs as a hot one there, and its check says so in a warning.

- **A hot scene** (the default) runs whole: all its nodes on one instance. If that instance goes away, the scene starts on another. A hot scene can also be [partitioned](#partitioned-scenes): several instances run it, each handling its share of the events.
- **A cool scene** runs node by node. Each node has one or more **replicas** on different instances, and the replicas of a node share one queue, kept in a database or a message broker. If an instance goes away, the other replicas carry on.

The web UI marks hot scenes with an orange flame and cool ones with a blue snowflake.

## Which one to use

**Start with a hot scene.** It's the fastest, nearly everything works in it, and it behaves as on a single server. Change it when you have a reason to:

| You need | Use |
|---|---|
| The shortest delay between steps, events in order | Hot |
| Something tied to one machine: a camera, a serial port, a local folder | Hot |
| Nodes that remember things: counters, windows, read positions | Hot, with [their state on the server](plugins.md#where-a-node-keeps-its-state) so that it survives a move |
| More events than one instance can handle, and they split by a key (a device, a customer) | Hot, [partitioned](#partitioned-scenes) |
| One slow or heavy step that needs more machines than the rest | Cool, with more replicas for that node |
| Load that comes and goes | Cool, with [autoscaling](#autoscaling) |
| Work that goes on without a break when an instance dies | Cool, with two or more replicas per node |

**What a cool scene costs:** every step writes its events to the database or broker, and the next one reads them from there. That's worth it when a step does real work, such as calling a service or running a model. A chain of many small, quick steps is better off hot.

**Some examples:**

- **A camera that watches a gate:** hot. The camera is on one machine, and an alarm should be quick.
- **Averages per machine over the last minute, from 50 000 machines:** hot, partitioned by the machine's id.
- **Webhooks, each checked, enriched by a slow service and stored:** cool, with more replicas for the slow step.

### Side by side

| | Hot | Hot, partitioned | Cool |
|---|---|---|---|
| **Where it runs** | One instance | Several instances, each all nodes for its share of the keys | Each node on as many instances as it has replicas |
| **Between nodes** | Memory (or [spill and durable queues](delivery.md#queues), if set) | As hot; an event for another instance's share is sent there | A shared queue per node, in a database or broker |
| **An instance dies** | The scene starts elsewhere after [about 20 s](cluster-failover.md#how-long-a-scene-is-down). Events in memory and spill queues are lost, those in durable ones kept | The same, for that instance's share only | The other replicas go on. Nothing queued is lost: what the dead ones had taken is delivered again |
| **Order** | Kept | Kept per key | None with `shared` delivery, per key with `keyed`, kept with `broadcast` |
| **Nodes with state** | Any | State on the server, split by key; kv on Redis | `keyed` nodes, state on the server; kv on Redis |
| **Sources that remember their place** | Any | Place on the server; on one instance, or each its share (file, SQL) | Place on the server; on one instance at a time |
| **Remote nodes** | Yes | Yes, one remote plugin per host | Yes, one remote plugin per replica |
| **Tunnels** | Yes | Yes | Yes, each end on one instance at a time |
| **Placement** | [All rules](cluster-placement.md#placement-rules), pins, moves by hand, [rebalancing](cluster-placement.md#rebalancing) | The same; rebalancing moves shares of it | Per node: labels, taints, devices, requests |

"Kept" is about the first delivery: an event that's [delivered again](delivery.md#acknowledgements-and-redelivery) can arrive after later ones.

### Changing the mode

In the web UI: the scene's *Settings*, *In the cluster*. In the API: `defaults.mode`, `"hot"` or `"cool"`.

The nodes get new queues, and **events still waiting in the old ones aren't carried over**. So stop what feeds the scene, wait until its queues are empty (the *Stats* tab shows them), and change it then. The scene's check lists the nodes that can't run in the other mode.

## Partitioned scenes

A hot scene with `defaults.partitioning` is split into **slots**. Every event belongs to one of them, by its key, and several instances share the slots. Each of them (a *host* of the scene) runs every node, for its slots.

```json
"partitioning": { "slots": 256, "hosts": { "min": 2, "max": 4 } }
```

- **`slots`** (1 to 4096, default 256): how many slots events are hashed into. Changing it starts the slots' state over.
- **`hosts.min`** (default 1): how many instances the scene waits for. **`hosts.max`** (default `min`): how many may run it at once.

The assigner places the scene as any other, then adds the best fitting instances up to `max` (those running it already first) and spreads the slots over them in ranges. When hosts come and go, it moves as few slots as it can.

### Keys

A node names the key of the events it produces in its setting `partition`, with one of:

| Setting | The key |
|---|---|
| `key` | The values at up to 8 dot paths, e.g. `["device.id"]` |
| `template` | A rendered text, e.g. `{{ site }}/{{ device.id }}` ([template](mappings.md) syntax, the event's fields as variables) |
| `lua` | What a script returns (the body of `function(payload, meta)`) |
| `constant` | A fixed text: every event goes to the same slot |

- **An event keeps its key** through the scene: what a transform makes of it stays in the same slot. Events of a node without a key stay on the instance that made them, and the scene's check warns about such sources.
- **A single integer is its own hash,** so keys 0, 1, 2… fall into slots 0, 1, 2…. Anything else is hashed with XXH3-64: a string as its UTF-8 bytes, bytes as they are, an integer as decimal text, other values as JSON. Several fields are each prefixed by their length; a missing one is empty. The slot is the hash modulo the number of slots. The key and hash travel in the event's [metadata](protocol.md#72-metadata).
- **Template and Lua keys** need builds with `mapping-template` and `mapping-lua`; the scene is placed only on instances that have them.

**An event for another host's slot** is sent there over the instances' [internal channel](cluster.md#turning-it-on), into the receiving node's queue. The producer gets its acknowledgement only once every copy is queued (stored, for a durable queue). If the slot has moved meanwhile, the event goes to whoever runs it now.

### Where sources run

A source on several hosts would read the same input several times, unless the input can be shared. So it depends on the plugin (its manifest's [`partitioning`](plugin-spec.md)):

| Sources | On a scene with several hosts |
|---|---|
| HTTP, WebSocket | On every host, behind a load balancer |
| MQTT, Kafka | On every host. The broker shares the messages out: MQTT by a shared subscription (`$share/flwrs-<node id>/<filter>`), Kafka by its consumer or share group |
| File, SQL | On every host if the node has a key made of fields or a template: each host reads the files or rows of its slots, and keeps its progress per slot. Without one, or with a Lua key: on one host |
| NATS | On one host, or on every host if you say so, for core subjects (a queue group) and JetStream (a durable consumer) |
| Others (cameras, timers, serial ports) | On one host, the one with slot 0 |

- **`partition.run`** (`every_host` or `one_host`) overrides it. The check warns about a source set to run on every host whose plugin doesn't share its input.
- **The file source** splits files by the key when the key reads only a file's own fields (`path`, `name`, `size`, `modify_time`), else by the path. Each file is read by one host, and its events go on to their key's slots.
- **Other nodes** run on every host, tunnel sinks and error catches too. Tunnel sources always run on one.

### Tunnels in a partitioned scene

- **A tunnel sink runs on every host,** each publishing its slots' events. A key's events stay in order. Events of different hosts mix as they come, as events of different keys do anywhere in the scene. With the `log` transport the hosts append to the same log, one batch at a time.
- **A tunnel source runs on one host** (slot 0's) and hands each event to its key's host. If one host can't take in everything, split the input before the tunnel, or use a source that reads on every host.
- **When slots move,** what the sink holds for sources on other instances is sent first. If a host dies, its durable queues' events go on from the slots' next hosts; those in memory are lost, as in the rest of the scene.

### Remote nodes in a partitioned scene

Each host expects a plugin of its own, so start as many remote plugins as the scene has hosts (`hosts.max`), all with the node's id and token. A source that runs on one host needs only one. Give each the addresses of all hubs, or one address in front of them: a plugin that reaches an instance that doesn't need it is [sent on or passed through](cluster-deploying.md#remote-plugins) to one that does.

- **Too few plugins:** the events of a host without one wait in its queue.
- **Too many,** or a host is gone: the spare ones are turned away for now and keep trying, so they step in when a host needs one.
- **Plugins that must know their slots** have to offer the protocol's [`SLOTS`](protocol.md#24-slots-capability-slots) capability: those that keep state on the server, and sources that read only their share. Without it the hub refuses them. Other plugins need nothing special.
- **Remote sources on every host** have to be set up to share their input, for example with an MQTT shared subscription (`$share/…`). The server does that only for plugins it starts itself; the check warns about it.

### When slots move

When a range of slots moves to another host (a host joins or leaves, or [rebalancing](cluster-placement.md#rebalancing) moves it), the old host hands it over in order:

1. It sends new events of these slots to the next host, which holds them until it has taken over.
2. It waits until its own queues hold none of their events any more.
3. It has its plugins let the slots go ([protocol, section 24](protocol.md#24-slots-capability-slots)), so state they hold in memory is saved.
4. It gives up the range, and the next host starts on it.

So a key's events stay in order across the move. The wait is bounded by the scene's `defaults.drain_timeout`, else `[cluster] drain_timeout`; past it, the range is let go anyway.

**If a host dies,** the others take its slots over once its lease has run out. Its durable queues' events are delivered there (at least once). Events in its memory and spill queues are lost.

### Limits

With `hosts.max` above 1, the scene's check refuses:

- nodes that keep state anywhere but on the server (`state.backend: server`). The kv plugin may use Redis too, which its instances share,
- a change stream, or a NATS source watching a KV bucket or an object store, set to run on every host: it has one place it has read up to, so it runs on the host of slot 0.
- nodes that reserve a remote location.

Events dropped at the receiving instance aren't reported to the scene's error catches. The assigner doesn't add or remove hosts by load yet.

### Watching it

The *Stats* tab draws every slot, coloured by host and shaded by its rate, and lists each host's ranges, rates and share. The scene's status has the same: `slot_hosts` (each host's ranges, and per slot the events, bytes and what's queued), and in `partition` the slots of the answering instance, events forwarded and received, and slots being handed over. Metrics: `flwrs.scene.slots.held`, `.events`, `.bytes`, `.queued`, `.forwarded`, `.arrived` and `.handovers`, per scene and instance.

### Leases and fences

Every hot scene has slots; an ordinary one has a single slot. Each host holds a [lease](cluster-how-it-works.md#how-instances-work-together) per range, `scene/<id>/<from>-<to>` (`scene/<id>/0-1` for an ordinary scene: "the scene's lease" elsewhere in these documents). A host taking over a range gets a higher epoch than those slots ever had. Queues and state on the server check the epoch on every write, so a former host can't write over its successor. If a handover doesn't end, the lease is given up 30 s after the drain timeout.

Spill and durable queues of a scene with several hosts are each instance's own, in the shared store, and every event in them records its slot: that's how a host finds the events of the slots it takes over.

## Cool scenes

```json
"defaults": { "mode": "cool", "replicas": { "min": 2 } }
```

### Replicas

- **How many:** the node's `replicas`, else the scene's `defaults.replicas`, else one. `{"min": 3}` runs three, at most one per instance.
- **Where:** on instances that meet the node's own needs: its plugin's targets, devices, its settings' needs, requests, and the scene's placement labels and taints. The assigner leaves replicas where they are while they fit, and places others where the load is lowest. [Rules between scenes](cluster-placement.md#placement-rules), pins, moves by hand and rebalancing don't apply.
- **Too few instances:** the node runs with the replicas that fit, and the scene's placement problem names it.
- **Status:** any instance reports the whole scene, each node's counters added up over its replicas and each replica under `replicas`. The Cluster page lists where each node's replicas run. Error catches run wherever any replica of the scene does.

### How replicas share the events

The node's `delivery`:

| `type` | Who gets an event | Order |
|---|---|---|
| `shared` (default) | Whichever replica is free | None |
| `keyed` | Always the same replica for the same key | Kept per key |
| `broadcast` | Every replica | Kept |

- **`shared`:** a replica that's held up leaves the events it hasn't taken to the others.
- **`keyed`:** `{"type": "keyed", "partitions": 64, "key": ["device"]}`. The node's `partitions` (1 to 4096, default 64) are spread over its replicas, and each event belongs to one of them by its key. The key is the node's own (`key`, `template`, `lua` or `constant`, as [above](#keys), read from the event as it arrives), else the one its source gave it (`partition`), else the event id. Such a node may keep state on the server: it's kept per partition and moves with it.
- **`broadcast`:** a new replica starts at the newest event. The queue keeps what the slowest replica hasn't read yet, so its `capacity` holds producers back.

### Autoscaling

With a `max` above `min` (`{"min": 1, "max": 4}`), a node gets as many replicas as its backlog needs: the events waiting in its queue, divided by `target_backlog` per replica (the node's, else the scene's, else [`[cluster.autoscale]`](configuration.md#clusterautoscale)'s, 100).

- **Up:** at the next round (`check_every`, 5 s).
- **Down:** one replica at a time, each after the backlog has stayed low for `scale_down_after` (5 minutes). Events the replica had taken go back to the others. A new assigner starts these waits over.
- **To see it:** the canvas shows the replicas as ×N (×running/placed while it scales) and the backlog on the edge; the status has `replicas_wanted`.

It goes by the backlog only, not by CPU or by how old the events are.

### The shared queue

It's in the store named by `cool_queue_store`, else `queue_store` ([choosing stores](storage.md#choosing-stores)): PostgreSQL, MySQL / MariaDB, NATS JetStream or Kafka. A node has one, whoever sends to it and wherever its replicas run.

- **Taking events:** a replica takes up to 64 events (4 MiB) for 30 s, and extends that while it works on them. Acknowledged events are deleted, refused ones go back with their attempt counted. If the replica is gone, the others get its events once the 30 s are over, so an event may be delivered twice but isn't lost.
- **Waking up:** an instance that adds events tells the replicas' instances, so an idle one starts at once. An empty queue is also polled, from every 20 ms to every 5 s.
- **When it's full** (`capacity`, `max_bytes`, counted over the cluster every second): `block` waits, the other policies drop the new event (`drop_oldest` acts as `drop_newest`).
- **Clean-up:** the queue is dropped once the node is gone from the scene.
- **In a database:** a table per node (`pull_<id>`, listed in `pull_queues`), or `pull_events` for all with `queue_tables = "shared"`.
- **On NATS JetStream:** a stream per node, read through durable consumers.
- **On Kafka:** a topic per node. `shared` delivery needs share groups (Kafka 4.2 or newer). On older brokers the replicas split the topic's partitions (`partitions` in the store): one that's held up keeps its partitions' events waiting, and no more replicas work than there are partitions.
- **On either broker:** an event's attempt is the broker's delivery count.

### Limits

The scene's check refuses:

- **Nodes that keep state,** unless it's split by key or shared:
  - A `keyed` node may keep it on the server (`state.backend: server`, the kv plugin's `backend: server`): the script transform, the accumulator and its presets, and the kv plugin.
  - A kv node on Redis may run with any delivery: its replicas share the store.
- **Sources that keep their place anywhere but on the server** (see below).
- **More than one replica of a source** that can't share its input. HTTP, WebSocket, MQTT and Kafka sources can, and the NATS source for core subjects and JetStream (a durable consumer).
- **More than one replica of a node that reserves a remote location.**
- **Partitioning,** which is for hot scenes. A source's `partition` still gives events their key; its `run` is ignored.

### Sources that remember their place

The file source, the SQL source, the change stream (`sql_cdc`) and the NATS source on a KV bucket or an object store remember how far they've read. In a cool scene:

- **Keep their place on the server:** `state.backend: server`.
- **They run on one instance at a time,** whatever `replicas` says: two would read everything twice. What comes after them runs with as many replicas as you like.
- **If the instance dies,** the source goes on from its place on another one after [about 20 s](cluster-failover.md#how-long-a-scene-is-down). Places are written about once a second, so the events of the last second may come again.

### State split by key

A `keyed` node's state is kept per partition. For the script transform and the kv plugin that means: two events that use the same stored key must have the same delivery key, or two replicas overwrite each other's value. Counting per device, for example, needs `"key": ["device"]` in the node's `delivery`. The same goes for the [partition key](#keys) in a hot scene with several hosts. Where that doesn't fit, use the kv plugin on Redis.

### Tunnels in a cool scene

[Tunnel](scenes.md#tunnels-between-scenes) sinks and sources work as in a hot scene, and the other end may be in a hot or a cool one. Each runs on one instance at a time, whatever `replicas` says: a sink is the one that puts its events in order, and a source has one place it has read up to.

- **Their events are always kept in the store,** not in memory: what waits for a source, and with the `push` transport what a sink holds for sources on other instances (`durable_queue_store`, else `queue_store`).
- **If the instance dies,** the node starts on another one after [about 20 s](cluster-failover.md#how-long-a-scene-is-down) and goes on where it was. An event may come twice, none is lost.
- **Speed:** a tunnel node doesn't get faster with more instances. What comes after it does, with more replicas.

### Remote nodes

Each replica's instance expects a plugin of its own, so start as many remote plugins as there are replicas. Give each the addresses of all hubs, or one address in front of them. A plugin that reaches an instance without a free replica is [sent on or passed through](cluster-deploying.md#remote-plugins) to one that has one. With every replica taken, its connection is closed and it tries again later.

### When an instance dies

Its replicas stop, the others go on. After [about 20 s](cluster-failover.md#how-long-a-scene-is-down), the missing replicas are placed on the instances left. A node with a single replica stands still until then, its events waiting in its queue. The partitions of a `keyed` node go to other replicas once their leases have run out, and the dead replica can't write over their state. An instance that's stopped gracefully hands its events and partitions back first.

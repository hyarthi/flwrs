# Where scenes run

In a [cluster](cluster.md), one instance has the role of the
[assigner](cluster-how-it-works.md#how-instances-work-together): it decides
which instance runs which scene. An enabled scene normally runs whole on
one instance, with all its local nodes and queues there. Every other
instance leaves it alone: its status there is `STOPPED`, with `placement`
naming the instance that runs it. Scenes spread over several instances, and
those whose nodes are placed one by one, are in
[Hot and cool scenes](hot-and-cool-scenes.md).

## How an instance is chosen

- **What an instance must have.** The assigner picks among live, active
  instances that can run every one of the scene's local nodes:
  - a target of each node's plugin that the instance meets (plugins with
    `targets`, manifest version 3: its os, architecture, libraries,
    accelerators, … as its capabilities say);
  - every device a node claims (`x-flwrs-device`, `x-flwrs-resource` of
    type device), declared by the instance (`[capabilities] devices`, or
    found by a probe): a scene reading `/dev/video0` runs where that camera
    is;
  - the labels the scene requires, the taints it tolerates, room for what
    it requests, and the rest of its [placement rules](#placement-rules);
  - what its local nodes' settings need (`x-flwrs-requires` in the
    plugin's launch-args schema, [plugin spec](plugin-spec.md)): the vision
    source's `"device": "gpu"` runs where a probe found a GPU. A setting
    whose plugin falls back without it (the vision source's
    `allow_fallback`) is a preference instead, like a preferred label.
- **Scenes holding the same device or local path** (reservations:
  `x-flwrs-device`, `x-flwrs-resource` of type device or path, a file or
  folder outside the node's own folder) go to different instances: a
  device or a path is each machine's own, so the assigner doesn't put a
  scene where a scene it placed already holds an overlapping one. The
  scene check only warns about such a pair (on a single server it's a
  problem), tunnel partners included; a scene with no instance left that
  doesn't hold one says so in its status' `placement`.
- **Remote locations** (`x-flwrs-resource` of type location: a bucket
  prefix, an SFTP folder) are reserved across the cluster: an instance
  takes a scene's locations in the cluster database (`reservations`)
  before it starts the scene's nodes, and a plugin's own requests
  (`RESERVATIONS`) for locations go there too. A location another scene
  holds on any instance refuses the start (`FAILED`), as on a single
  server, and the scene check lists two enabled scenes naming overlapping
  locations as a problem. A reservation counts only while the instance
  that took it holds the scene's lease, so one left by a dead instance
  frees itself when the lease runs out; while the cluster database doesn't
  answer, a scene with locations can't start.
- **Scenes joined by tunnels** (a tunnel sink and its sources share a
  broadcast id) may run on different instances: tunnels cross them (see
  [Tunnels across instances](#tunnels-across-instances)). A scene to place
  prefers an instance already running its partners, after its preferred
  labels and settings' needs and before load, so partners stay together
  when nothing says otherwise.
- **Staying put.** A scene stays where it runs while that instance is live
  and still has what the scene needs; only [rebalancing](#rebalancing)
  moves it for load, one scene at a time and only while the imbalance
  lasts, or an operator [moves it](#moving-a-scene-by-hand). A new instance
  gets newly enabled scenes, those that must move, and what rebalancing
  hands it.
- **By load.** A scene to place goes to the fitting instance that suits
  it best (its [placement rules](#placement-rules)' preferences), then whose load
  (its largest share of its capacity, see [Load and
  capacity](#load-and-capacity)) is lowest once the scene is added: the
  scene's last measured load, or for a scene never measured, its nodes
  times what the measured scenes cost per node. So a bigger instance takes
  more, and an instance busy in one respect (CPU, memory, events, bytes,
  or its `max_scenes` / `max_nodes`) is passed over even when it runs few
  scenes. Larger scenes are placed first; where loads don't tell instances
  apart (nothing measured yet), the one running the fewest scenes, then the
  fewest nodes.
- **Nowhere to run.** A scene no live instance can run is assigned nowhere:
  its `placement` says why (what each instance lacks), its check lists it
  as a problem (so it can't be enabled while that holds), and it starts as
  soon as an instance that fits joins or gets what was missing.
- **On a single server** a scene's `placement` group checks this server's
  labels: a required label it hasn't is a problem of the scene's check.

## Placement rules

A scene says where it may run with `placement` groups in its settings
(the *Placement* groups of its Settings dialog), and other scenes refer
to it by its tags (`defaults.tags`: 1–64 of lowercase letters, digits,
`_` and `-`, starting with a letter; at most 32):

```json
{"name": "orders-db-feed",
 "defaults": {"tags": ["db"]},
 "groups": [
   {"id": "site", "family": "placement",
    "policy": {"strategy": "pack", "required": true, "labels": {"site": "plant-2"},
               "tolerations": [{"key": "gpu"}], "apart_from": ["db"]}},
   {"id": "near", "family": "placement",
    "policy": {"strategy": "pack", "weight": 10, "with": ["cache"],
               "spread": {"label": "zone", "among": "db", "max_skew": 1}}}]}
```

A group is `required` (rules that must hold, else the scene waits) or a
preference (the default), weighed by its `weight` (1–100, default 1).
Its rules:

- `labels`: what the instance must (or should) have. An instance has the
  labels of `[cluster] labels`, its `[cluster] labels_file` (e.g. a pod's
  labels, kept up to date by Kubernetes: a relabelled instance's scenes
  are placed again by its new labels) and `FLWRS_LABELS`, each over the
  one before, and `[capabilities] labels` (and those its probes find).
- `tolerations`: the instances' taints the scene may run despite,
  `{key, value?, effect?}`; without a `value` any value of the key, without
  an `effect` every effect. Tolerations apply whether their group is
  required or not.
- `apart_from`: tags of other scenes it keeps away from. Required: never
  on an instance running one, and the other way round (a scene tagged
  `db` isn't placed beside a running scene that keeps away from `db`
  either): pairs for high availability. Preferred: only a preference.
- `with`: tags of other scenes it prefers to run beside (a preference
  only; tunnel partners are preferred anyway).
- `spread`: scenes tagged `among` are spread over the values of an
  instance label (`label`, e.g. `zone`): no value runs more of them than
  the emptiest value plus `max_skew` (default 1). Instances without the
  label don't take part. Preferred: the emptiest value is preferred.

### Taints

Taints keep scenes off an instance unless they tolerate them, as in
Kubernetes. `[cluster] taints` sets an instance's start value; the API
(`PUT /api/cluster/instances/by-id/{id}/taints`, `{"taints": [...]}`, on
any instance; *Taints…* on the Cluster page) replaces it while the
cluster runs, kept in the cluster database across the instance's
restarts until `DELETE …/taints` brings the config's back. Each taint is
`{key, value?, effect}`:

- `no_schedule`: only scenes tolerating it are placed there; scenes
  already there stay.
- `no_execute`: as `no_schedule`, and scenes running there without
  tolerating it move off (like a drain, for them only).
- `prefer_no_schedule`: scenes go there only when the instances without
  it don't fit (or suit them worse).

### Requests

A node may say what it needs (`runtime.requests`: `cpu`
cores, fractions allowed, and `memory_bytes`; a plugin's manifest may set
them in `runtime_defaults`); a scene requests the sum of its local nodes'.
A scene is placed only on an instance with that much left of its capacity
([Load and capacity](#load-and-capacity)): its cores, and its memory where
it's known, less what the scenes placed there request. Scenes without
requests take nothing off. Requests decide only where a scene fits; load,
as measured, still decides among the instances where it does.

### The order

For each scene to place, the assigner

1. keeps the instances that can run it (plugin targets, devices, build
   features, exclusive devices and paths), whose `no_schedule` and
   `no_execute` taints it tolerates, with room for its requests, and that
   meet its required labels, `apart_from` and `spread` (a scene staying
   where it runs is held only to the first of these and to `no_execute`:
   a new taint, a new scene beside it or a full instance doesn't move it);
2. ranks them by: an operator's pin, fewer `prefer_no_schedule` taints it
   doesn't tolerate, its preferences met (the summed weights of preferred
   labels, `with`, `apart_from` and `spread` that hold, plus 1 per
   settings' need with fallback met), its tunnel partners there, then the
   lowest load once it's added, the fewest scenes and nodes;
3. takes the first. None left: it's placed nowhere, and its `placement`
   says why not, each reason once with the first few instances it's
   true of.

Scenes are placed largest first; rebalancing moves a scene only to an
instance that fits it and suits it at least as well, and operators'
orders are refused where the scene doesn't fit (taints included).

## Load and capacity

Each instance measures what its scenes cost, so placing them can go by
load: per node the events and event bytes it produced and was handed, and
for local nodes the CPU and memory of the plugin's processes (the plugin
and what it started; sampled every 2 s). These are in each scene's status
and Stats tab, in the merged overview, and in the telemetry metrics
(`flwrs.node.bytes.*`, `flwrs.node.process.*`, `flwrs.server.process.*`).

An instance's **capacity** is what it may use, not the machine's figures:
in Kubernetes, a container or a systemd slice the host's cores and memory
aren't the instance's. It's taken from `[cluster.capacity]`, else the
orchestrator's requests and limits (env variables; the Kubernetes example
passes the pod's from the downward API), else cgroup quotas, else the
machine; by default a request counts where one is known (what's
guaranteed), and per instance `basis = "limit"` takes the limit instead
([the keys](configuration.md#clustercapacity)). The rates an instance can
route are derived from its cores unless set. Each instance advertises its
capacity, with where each figure came from, and logs it at start-up.

A scene's **load** is what it costs, as a few figures: its nodes, the
events and event bytes its nodes emit per second, and the CPU cores and
memory its local plugins use. The assigner works them out from the
instances' status reports every 10 s, smoothed over about a minute (a
burst doesn't count as a new level; a node restarting or the scene moving
starts its rates over), and keeps each scene's last figures in the
cluster database, so they outlive moves, restarts and a new assigner
(figures not updated for a week, of a scene gone or long stopped, are
dropped). An instance's **share** of each resource is the sum of its
scenes' loads over its capacity (scenes and nodes only against a
`max_scenes` / `max_nodes` it sets), and its load is the largest share:
an instance full in any one respect counts as full, whatever the others
say. The Cluster API lists each live instance's shares, its largest and
the figures behind them (`load` in `GET /api/cluster/instances`; a scene
not measured yet counts as one scene with no other cost).

The assigner's own work is load too: the CPU time its rounds, checks and
measurements take, smoothed like a scene's, counts on its instance beside
the scenes, for placement, rebalancing and the shares shown
(`orchestration` in `GET /api/cluster/rebalance`). To keep more room for
it, set `[cluster] assigner_reserve`: at least that share of the
instance's cores, memory and rates counts as used while it's the assigner
(`1`: it counts as full, so scenes go elsewhere while others have room).
It weighs, but doesn't forbid: a scene that fits nowhere else still runs
there, and scenes' `requests` aren't held against it.

## Rebalancing

Placing scenes by load keeps new placements even, but loads change and
instances come and go. So the assigner also compares the instances' loads
each round: when the most and least loaded live instances are further
apart than `threshold` (their largest shares, `0.2` by default: 20 points),
it works out the move that brings them closest (a scene from the most
loaded instance to another that fits it at least as well, labels and
settings' needs included; among moves that gain about as much, the one
parting fewer tunnel partners), and makes it once
the gap has lasted `sustain` (`2m`). One move a round by default
(`max_moves`); the next is worked out with that move's load counted, so
moves stop as soon as the spread is within the threshold, and they never
swing back and forth: a move is made only when it lowers the larger of
the two loads.

A scene spread over several hosts doesn't move whole: rebalancing moves
a range of its slots from one of its hosts to another of them instead
(a range at either end of the busy host's, which keeps at least one
slot). A slot's load is its host's measured load times its weight there:
the larger of its share of that host's events and its share of its bytes,
the weights summing to one (equal while nothing flows). A moved range
counts as one move against `max_moves`, waits out the same `cooldown`
and `sustain`, follows the same `mode`, and is handed over
[in order](hot-and-cool-scenes.md#when-slots-move).

What rebalancing leaves alone:

- a scene moved, placed or put back within `cooldown` (`30m`);
- a scene a move would lose something of (see
  [What a move loses](cluster-failover.md#what-a-move-would-lose-scene-by-scene)) unless all of its lossy nodes
  allow it (`runtime.allow_lossy_moves`, or the scene's
  `defaults.allow_lossy_moves`); a scene whose only losses are memory and
  spill queues, or plugin state that drains, counts as movable, as a
  drain-move empties them first;
- everything, with `mode = "off"`; with `mode = "suggest"` moves are only
  listed, for an operator to make (by a pass, [below](#rebalance-now));
- a pinned scene, beyond its [pin](#moving-a-scene-by-hand).

A rebalancing move is an ordinary move: the scene drains on its instance
and starts on the next. If its queues don't empty within its drain
timeout and losing events isn't allowed (some node holds a queue or
drainable state, and doesn't allow lossy moves), the move is **given up**
instead: its instance starts its sources again and keeps it, records
that in the cluster database, and the assigner puts the scene back there,
counted as a fresh placement, so its cooldown starts over. Moves for any
other reason (an instance drained, stopping, gone, or no longer fitting
the scene) are never given up.

`GET /api/cluster/rebalance` shows the rebalancer as the assigner last
saw it: the mode and settings, the imbalance (the most and least loaded
instance and their shares), since when it's over the threshold and
whether that lasted, the moves worked out but not made (`planned`: in
`suggest` mode, or while waiting for `sustain`) and the latest made
(`recent`, ordered ones and returns to a pin included, each with its
`cause`, the instances' loads before and after, whether it
drains and whether it may be given up). The web UI's Cluster page shows
the same on its Rebalancing tab. The assigner logs each move it makes at
INFO. Settings: [`[cluster.rebalance]`](configuration.md#clusterrebalance).

### Rebalance now

`POST /api/cluster/rebalance` (the Rebalancing tab's
button) has the assigner make one pass out of turn, whatever the `mode`.
Only the waits are lifted: it doesn't wait for `sustain`, it moves
recently placed scenes too, and it makes as many moves as it takes to
bring the loads within `threshold`. The rest holds as ever: scenes a move
would lose something of stay, pins are kept, and a move that doesn't
drain in time is given up. `?dry_run=true` answers the moves without
making them; the assigner works the pass out again when it makes it.

## Moving a scene by hand

`POST /api/cluster/scenes/by-id/{id}/move`, on any instance (*Move…* on
the Cluster page's Scenes tab), orders an enabled scene moved. It isn't
rebalancing: the operator decides, and the load has no say in it. The
`target` is

- an instance: `{"target": {"instance": "flwrs-2"}}`, or
- a group, any instance that has what's asked for, given as a plugin
  target's `requires` (`labels`, `accelerators`, `libraries`, `os`,
  `arch`, `libc`, `cpu_features`):
  `{"target": {"requires": {"labels": {"zone": "a"}, "accelerators": {"cuda": "*"}}}}`.
  The one that suits the scene best takes it (its preferred labels, its
  tunnel partners, then the load); a scene on one of them already stays.

The order is refused (409, with why) when no live, active instance is the
target or none of them can run the scene. Otherwise the assigner carries
it out within moments, and the move **goes on whatever it loses**: the
scene's queues are drained first, but what's left when its drain timeout
is up is lost, and so is plugin state in node folders. The answer's
`warnings` say what that may be; `"dry_run": true` only answers where it
would go and what it would lose. Afterwards it's a scene like any other:
it stays, and rebalancing may move it once its cooldown is over.

With `"pin": true` it's **pinned**, kept on the target:

- It's placed there whenever an instance of the target can run it.
- When none can (the instance is gone, draining, or no longer fits), it
  fails over like any scene. Once one can again, it goes back, though not
  before it has been where it is for `[cluster.rebalance] sustain`, so an
  instance that comes and goes doesn't pull it along. That move too goes
  on whatever it loses.
- Rebalancing never takes it off the target; within a group it may still
  move it.
- Draining and shutting down an instance move its pinned scenes as well.

With `"hold": true` as well, the pin **holds** it: while no instance of
the target can run it, it runs nowhere (its `placement` says why) rather
than failing over, and starts there again as soon as one can. For a scene
tied to one machine, such as a camera's. Placements show `pin_held`.

Moving it again without a pin drops the pin, and so does
`DELETE /api/cluster/scenes/by-id/{id}/pin`, which leaves the scene where
it runs. A pin outlives disabling the scene, and goes with the scene when
it's deleted; it belongs to the cluster, so exports don't carry it. To
place a scene by what it needs rather than by an operator's choice, use
a `placement` group in the scene itself.

## Tunnels across instances

A tunnel's sink and its sources may run on different instances. How
events cross is the sink's **transport** (`transport` in its settings):

- **Push** (the default): the sink's instance hands each event to every
  source. A source running on the same instance gets it in its
  subscription queue, as on a single server. For each other source of an
  enabled scene that's placed somewhere, the sink's instance keeps a
  queue configured like the sink's own (memory, spill or durable, the
  same limits and store) and sends its events to the instance running the
  source, over the internal channel (batches of up to 256 events, up to 8
  of them waiting for their answers); that instance stores them in the
  source's subscription queue before it answers, and the source's events
  stay in order (at least once). While a
  source runs nowhere (its scene moving, or restarting), its events wait
  in that queue, within its limits; a source whose scene is disabled, or
  placed nowhere, gets nothing (its queue goes). When the assigner places or moves a scene, or a scene gains or loses a tunnel source or sink (edited, enabled, disabled), the instances running scenes that share that tunnel are sent a notice too, so a sink learns at once of its sources and where they run. What the sink publishes before it knows of a new source doesn't reach that source. A durable sink's held
  events survive its own move; a memory one's go with it, as any memory
  queue's do (a drain-move waits for them).
- **Log**: the sink appends its events to the tunnel's log in a store
  (`transport.store`, else `[director] tunnel_store`, else
  `[director] queue_store`; in cluster mode a Postgres or MySQL / MariaDB
  store), a table of its own per tunnel, kept for `retention` (`1d`) and
  up to `max_bytes` (256 MiB), whatever has been read. Each source reads
  it from its own place, kept in the store, wherever it runs: it reads on
  after a move, a restart or a stop, and starts at `start_from`
  (`latest`, by default, or `earliest`: everything the log still keeps)
  only the first time. An event the log dropped before a source read it is
  counted as missed (`skipped`). A source confirms its place after its
  events are routed: after a crash, what it routed since its last
  confirmation comes again (at least once). The sink's instance trims the
  log; logs no sink names, and places of sources that are gone, are
  dropped by the assigner.

A [cool scene's](hot-and-cool-scenes.md#tunnels-in-a-cool-scene) tunnel
nodes each have a lease of their own, and their queues are always durable. In
a [partitioned scene](hot-and-cool-scenes.md#tunnels-in-a-partitioned-scene)
the sink runs on every host, its writes fenced slot by slot.

Writes to a log and to a source's place are fenced by the writing scene's
lease (in a cool scene, the node's), as queues are: an instance that lost a scene can't append or move
a place any more.

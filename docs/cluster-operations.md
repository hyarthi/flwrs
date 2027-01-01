# Operating a cluster

Watching a [cluster](cluster.md), taking an instance out for maintenance,
and upgrading.

## Draining an instance

`POST /api/cluster/instances/by-id/{id}/drain`, on any
instance, marks one `draining`: it stays in the cluster and serves the
API, but the assigner places no scenes on it, so those it runs move to
the others, each by a [drain-move](cluster-failover.md#drain-moves) and then started by its next
instance. Use it
before maintenance. `DELETE …/drain` makes it `active` again; scenes that
moved stay where they went (placement is sticky), new and moving ones
may come back. A restart makes it active too.

## Seeing the cluster

Every list below comes a page at a time (`offset`, `limit` up to 200,
`q`: words to search for); each answer says how many rows match in all
(`total`).

- `GET /api/cluster/instances` (with the API's auth): the instances (live,
  dead and left ones, until pruned; live first) with their addresses,
  labels, heartbeat age, capabilities (what its machine offers, as
  `GET /api/server/capabilities` shows it on the instance itself, with its
  server version and build features; kept up to date as its probes run),
  open issues and how many scenes each is assigned and runs; who holds the
  assigner lease; the instance's view of itself (`self`: `starting`,
  `waiting`, `active`, `draining`, …, and how many scenes it runs).
  `alive=true` lists the live ones only. The Cluster page shows each one's
  load as shares of its capacity, the largest marked; hover it for the
  figures, the limits and where each limit comes from.
- `GET /api/cluster/instances/by-id/{id}`, and `…/stream` (`instance` events
  every `[scenes] stream_interval_ms`): one instance, the web UI's instance
  page (click its id): its load against its capacity, its figures as it
  last wrote them (hub connections, queue budget, spill memory, spool
  disk, its scenes by state), a page of its scenes with their state and
  load, the moves to and from it, its open issues, and in the stream its
  event and byte rates. One that stopped writing, or is down, is shown as
  it last wrote (`overview.stale`).
- `POST /api/cluster/instances/by-id/{id}/refresh` and
  `POST /api/cluster/scenes/by-id/{id}/refresh`: an instance (or every
  instance running a scene) writes its status report now, asked over the
  internal channel; what's shown next has it (the web UI's refresh
  buttons beside "Last updated").
- `PUT` / `DELETE /api/cluster/instances/by-id/{id}/taints`: an
  instance's taints set at run time, or dropped for its config's
  ([Placement rules](cluster-placement.md#placement-rules)); each instance in the list shows
  its `taints` and `taints_from` (`set` or `config`).
- `GET /api/cluster/placements`: where each enabled scene is placed
  (`instance_id`, or none and the `problem`) and which instance runs it now
  (`running_on`: its lease's holder); a scene no longer placed whose old
  owner still stops it is listed with `assigned: false`, and `pin` is where
  an operator pinned it (search `pinned`). `load` is what it costs, also as
  shares of the capacity of the instance running it, and `mobility` what a
  move would lose.
- `GET /api/cluster/locations`: the remote locations nodes hold (scene,
  node, location, whether the running plugin asked for it, the instance).
- `POST` / `DELETE /api/cluster/instances/by-id/{id}/drain`: drain an
  instance or make it active again ([above](#draining-an-instance));
  the answer says how many scenes it still holds.
- `GET /api/cluster/stream`: a page each of the instances, placements and
  issues as Server-Sent Events (`instances`, `placements`, `issues`, every
  `[scenes] stream_interval_ms`; `instances_offset`, `placements_q`, … pick
  the pages), for the web UI's Cluster page
  (instances, labels, heartbeats, scenes and load per instance, drain and
  take back, where each scene is placed, its load, open issues and closing
  them).
- `GET /api/scenes/by-id/{id}/status` on any instance: the scene as the
  instance running it reports it ([below](#any-instance-answers)), with
  `answered_by` (that instance) and `placement` (the instance it's placed
  on, or why none can, and whether it's this one).
- `GET /api/status` and the overview's stream on any instance: the whole
  cluster ([below](#any-instance-answers)).
- `GET /api/cluster/issues?open=true&limit=100`: what instances ran into,
  newest first, one row per instance and kind while open, counted:
  `duplicate_id`, `replaced`, `database_unreachable` (recorded once it
  answered again), `lease_lost`, `gossip_refused` (datagrams on the internal
  channel not signed with the cluster's secret, e.g. an instance with
  another secret), `plugin_unrunnable` (installed plugins none of whose
  targets this instance meets; open while that holds, resolved when a
  fitting target is installed or a probe finds what was missing),
  `schema_incompatible` (a newer build changed a database's schema in a way
  this build can't follow: it stands aside, see [Upgrades](#upgrades)).
  Each issue has an `id`.
- `POST /api/cluster/issues/by-id/{id}/close`: close an open issue by hand,
  from any instance, once it's dealt with or over (say, leases lost while
  the machine slept). It stays listed with `open=false` until pruned. The
  next occurrence of its kind on that instance opens a new issue. A
  `plugin_unrunnable` issue closed while it still holds comes back when
  what's missing changes or the instance restarts.
- Prometheus scrapes each instance's own `/metrics`
  ([`[telemetry.prometheus]`](configuration.md#telemetryprometheus)); no
  instance answers for the others.
- Telemetry (`[telemetry]`): `flwrs.cluster.member.up`,
  `flwrs.cluster.members`, `flwrs.cluster.assigner`,
  `flwrs.cluster.scenes.owned`, counters of membership and assigner changes,
  failed renewals, lost leases, database errors and refused datagrams, of
  scenes taken and released (`flwrs.cluster.scenes.taken` /
  `.released`) and the time their handovers took
  (`flwrs.cluster.scenes.handover`, ms summed: divided by `taken`, the
  average), drain-moves (`.drain_moves`, `.drain_timeouts`, `.drain_gap`),
  and on the assigner `flwrs.cluster.scenes.unplaced` (enabled
  scenes no instance can run). And:
  - Moves between instances, in scenes, by why:
    `flwrs.cluster.moves.failover` (the instance died), `.drain` (drained or
    stopped), `.rebalance`, `.manual` (ordered), `.pin` (back to its pin),
    `.unfit` (the instance no longer met the scene's needs), and
    `.given_up` (rebalancing moves taken back). The assigner counts them, and
    the role moves: add them up over the instances.
  - `flwrs.cluster.replicas.added` / `.removed`: replicas
    [autoscaling](hot-and-cool-scenes.md#autoscaling) added to cool scenes' nodes and took away
    (counted by the assigner, as moves are).
  - `flwrs.cluster.imbalance`, on the assigner: the load of the most loaded
    instance less that of the least loaded, what `[cluster.rebalance]
    threshold` is compared with.
  - `flwrs.cluster.load`: the instance's own load (its largest share of
    capacity, 1 = full), and each share: `.cpu`, `.memory`, `.events`,
    `.bytes`, and `.scenes` / `.nodes` where a maximum is set; measured
    every 10 s, left out while the cluster database doesn't answer.
  - `flwrs.cluster.state.fenced_commits`: commits to nodes' state on the
    server refused because another instance had taken the scene over. A few
    after a failover are the fence at work; a steady rise means an instance
    keeps losing its leases. (Plugins keeping their state in a database of
    their own fence it themselves, and aren't counted.)

  Each instance exports with its instance id
  as `service.instance.id` (unless `[telemetry.otlp]` sets one) and
  `flwrs.cluster.instance.id`, and its labels as `flwrs.label.<key>`
  resource attributes.
- Traces (`[telemetry.traces]`): a trace goes on across instances (pushed
  tunnels, tunnel logs, partitioned scenes' and cool nodes' events), each
  instance exporting the spans of its own nodes. A hop between two is timed
  by both their clocks: keep them in step (NTP). Give every instance the
  same section: one without it exports no spans, so traces have gaps there.
- Logs: every server log line names the instance (`[<instance id>]` before
  the message), and a node's log records carry the `instance_id` that ran
  it.

## Any instance answers

The API can be called on any instance (behind one address, a load
balancer): what concerns a running scene is answered by the instance
running it.

- **Passed on:** a scene's status, purges (`…/spool`), inject, its nodes'
  live feeds, event logs and log streams, and pre-flight checks
  (`…/preflight`) go to the instance holding the scene's lease (during a
  move, the previous owner until it has stopped the scene), else to the one
  it's placed on. That instance answers as if it had been asked itself
  (streams included), after the first one has checked the caller's
  credentials; they aren't passed on. If it can't be reached within 5 s,
  or doesn't start its answer within 60 s (or `[plugins]
  configure_timeout_ms` + 30 s, if that's longer), the call gets a 502
  naming it; a stream that has started isn't cut off. A scene placed nowhere, or running here, is answered
  here. The scene view's status events come from the running instance
  too.
- **Merged:** `GET /api/status` (and the overview's live stream) shows the
  whole cluster. Every instance writes its status report (its figures and
  its scenes' states and counters) to the cluster database every 10 s, of
  the scenes only those whose figures changed since (CPU and memory: by
  more than a tenth);
  the instance asked reads the rows (at most every 2 s, shared by
  everything asking there), uses its own figures as they are now, and
  adds them up: queue budget, spill memory and disk, hub connections;
  each running scene once, from the instance running it (`instance_id`,
  `sample_time`; `stale` when that instance's report is older than 30 s:
  it stopped writing), and each instance's own figures in `instances`.
  Event rates are taken per scene from its own samples. So what's shown
  of other instances may be up to 10 s behind, whoever looks and however
  many; a refresh ([above](#seeing-the-cluster)) has them write at once. The same rows feed
  autoscaling's backlogs, the assigner's load measurements, the slot
  strip of a spread scene and the plugin redirector's view of which
  replicas have a plugin. The scene view's status comes from the running
  instance itself, live.
- **Stored checks and states:** the scenes list and the overview don't
  check scenes or ask every instance about every scene. The assigner keeps
  each scene's check in the main database, rechecking a scene when it, a
  plugin it uses, the kinds of machine in the cluster or a scene sharing a
  port, a reservation or a tunnel with it changes (an instance that joins
  or leaves beside others with the same capabilities rechecks nothing; of
  its labels, only those scenes or plugins ask for count); each instance writes its own scenes' run states
  there (only changes, and every row again each 30 s). The overview counts
  and pages those rows; a scene whose instance is no longer live counts as
  not running and is listed as having no recent report. Enabling a scene
  and the scene view still check it as it is then.
- **One instance's own page:** a request for the server page
  (`/api/server/…`: info, config, capabilities, probes run, restart) may
  name the instance it's for in an `X-Flwrs-Instance` header; whichever
  instance takes it passes it there (404 when no live instance has that
  id). The web UI's Server page does it with an instance picker
  (searchable by id, state and labels): in a cluster, any instance may
  answer each call, so the page stays on the instance first answering, or
  the one picked. Every answer names the instance that gave it in the same
  header. The config is read-only in cluster mode either way.
- Everything else (scenes, drafts, plugins, uploads) is in the shared
  databases and file stores, the same on every instance.

## Upgrades

Instances of different versions may run side by side, so a cluster is
upgraded one instance at a time, without stopping it: stop one (a graceful
stop drains it first: its scenes move to the others), replace its binary or
image, start it, wait until it's ready (`/api/health/ready`), go on with
the next. A Kubernetes StatefulSet's rolling update does exactly this,
given a termination grace period longer than `drain_timeout`.

What makes it safe:

- **Database schemas.** The first instance of a newer build migrates the
  main and the cluster database (one instance at a time; the others wait).
  Migrations only add (tables, columns with defaults), so older instances
  keep working on the newer schema: they log that it's newer than they
  know, and go on. A release that must change a schema in a way older
  builds can't follow says so in its notes: its migration raises the
  schema's **compatibility floor**, the oldest build that can use it.
  A build below the floor refuses to start ("needs a newer build"), and
  instances already running such a build notice within `check_every`: each
  records a `schema_incompatible` issue, stops being ready, gives up the
  assigner role and drains itself, so its scenes move to the upgraded ones.
  Upgrade them next. (With such a release, plan for the old instances
  standing aside as soon as the first new one has started.)
- **Between instances.** The internal channel's handshake names the
  versions of it each side speaks, and the highest both do is used; two
  instances with none in common refuse each other, naming both. A change
  notice in a format an instance doesn't know is taken as a change (it
  reads the tables again). What instances read of each other in the
  database (status reports, capabilities) is read leniently: what's
  unknown is skipped, what's missing taken as empty. API calls passed to
  another instance carry the asking instance's version
  (`x-flwrs-version`).
- **Build features.** A scene runs only on an instance whose build has the
  server features it uses: Lua in mappings or inject presets
  (`mapping-lua`), template rules (`mapping-template`), YAML, MessagePack,
  CSV or XML rules (`mapping-formats`), remote nodes (`remote`). Each
  instance advertises its build's features with its capabilities
  (`GET /api/cluster/instances`); one that lacks a feature isn't picked,
  and a scene no live instance can run says why in its `placement`, as for
  any other need. So instances of different builds (or flavours) can make
  one cluster.
- Plugins are upgraded through the plugin registry, as on a single server,
  not with the server (a bundle's `[plugins] install_dir` installs newer
  packages it brings at start-up).

Going back to an older build works as long as the schema's floor allows
it; migrations aren't undone by an older build.

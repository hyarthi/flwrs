# Clusters

A flwrs cluster is several servers (instances) working as one, on a shared
database server: Postgres, or MySQL / MariaDB. It's for data centres: more
capacity than one machine, and scenes that keep running when an instance
goes away. A single server (the default) needs none of it.

Scenes are spread over the instances and move when one dies, stops or is
drained; any instance answers the API for the whole cluster; instances of
different versions run side by side during an upgrade. What isn't there yet
is under [Not yet](#not-yet). To run one: [Deploying](#deploying) (a
container image, Kubernetes and systemd examples), [what the database must
offer](#the-database-server) and [how many instances](#sizing).

## Builds

Cluster mode is in builds with the `cluster` cargo feature: the `cluster`
flavour and the default `full` one (which is `cluster` for now). The
`single` flavour (`full` without cluster mode), `edge` and barebones builds
don't have it, and refuse to start with it turned on.

## Turning it on

Every instance runs with the same config (see
[`config-examples/cluster.toml`](config-examples/cluster.toml)) and its own
id and address:

```toml
[cluster]
enabled = true
# instance_id = "flwrs-0"   # or FLWRS_INSTANCE_ID, which wins
secret_file = "/run/secrets/flwrs-cluster"   # or FLWRS_CLUSTER_SECRET

[cluster.internal]
port = 7402                  # UDP and TCP, open between instances
# advertise = "10.0.3.17"    # or FLWRS_CLUSTER_ADVERTISE, e.g. a pod's IP

[cluster.files]              # where every instance finds uploaded files and plugin packages
type = "s3"                  # or "local" (a folder every instance mounts), "gcs", "azure"
bucket = "flwrs"
access_key_id = "…"
secret_file = "/run/secrets/flwrs-s3"
```

- **An instance id is required**, from `[cluster] instance_id` or the
  `FLWRS_INSTANCE_ID` environment variable (e.g. a Kubernetes pod's name).
  There's no default: host names aren't reliably unique in containers.
- **A cluster secret is required**, the same on every instance (16 bytes or
  more): instances sign the notices they send each other with it, and
  encrypt the plugin connections they pass through to each other.
- **Instances reach each other** on `[cluster.internal]` (UDP and TCP, port
  7402 by default) at the address they advertise.
- **Shared files are required** (`[cluster.files]`): a folder every
  instance mounts (NFS, a cloud file share), or an S3, GCS or Azure
  bucket, set up as the file plugins' `location`. Files uploaded to nodes
  and plugin packages live there; see
  [how a cluster is laid out](#how-a-cluster-is-laid-out).
- **Every store must be shared.** The main database (`[db.main]`), the
  cluster's own database (`[db.cluster]`, in the main database's store: it
  may name that store, never another) and node queues (`[director] queue_store`) must be on a Postgres or
  MySQL / MariaDB store; a SQLite store is refused at start-up, and a scene
  or node whose queues name one doesn't load (`check` says why). SQLite has
  no redundancy, so an instance that goes away would take its data with it.
- The web UI's server page shows the config but doesn't edit it in cluster
  mode, whatever `[http] config_edit` says: a cluster's configs come from
  where it's deployed from (a ConfigMap, a secret store), and are usually
  read-only there. Restarts from the page still work.
- Telemetry files (`[[telemetry.file]]`, the SQLite format included) stay
  allowed: each instance writes its own, on its own disk; they aren't
  state the cluster shares.

Every key: [configuration](configuration.md#cluster).

## How a cluster is laid out

A cluster has more moving parts than a single server, and each part keeps
a different kind of state. Knowing which is which tells you what to back
up, what each machine's disk must hold, and what happens when a part goes
away.

```
                       clients (web UI, REST) ─▶ load balancer
                                                    │ any instance takes any request
              ┌─────────────────────────────────────┼──────────────────────────────┐
              ▼                                     ▼                              ▼
       ┌─────────────┐   UDP notices (7402)  ┌─────────────┐                ┌─────────────┐
       │ instance A  │◀─────────────────────▶│ instance B  │◀──────────────▶│ instance C  │
       │ hub, plugins│                       │ hub, plugins│                │ hub, plugins│
       │ local disk  │                       │ local disk  │                │ local disk  │
       └──────┬──────┘                       └──────┬──────┘                └──────┬──────┘
              │ SQL                                 │                              │
              ├───────────────────────▶  database server (Postgres / MySQL / MariaDB):
              │                          main DB, cluster DB, node queues
              └───────────────────────▶  shared store ([cluster.files]: S3 / GCS / Azure / a mount):
                                         uploads/, packages/
```

**What's shared** (the cluster's state; back these up):

| Where | What |
|---|---|
| Main database (`[db.main]`) | Scenes, their graphs and drafts, the plugin registry, which files are uploaded to which node, uploaded probes. |
| Cluster database (`[db.cluster]`, same store) | Instances, leases, the change counters, issues. Rebuilt by the instances; nothing to restore. |
| Queue store (`[director] queue_store`) | Spill and durable node queues. |
| Shared store (`[cluster.files]`) | `uploads/`: files uploaded to nodes, by content hash. `packages/`: plugin packages, each file once by hash (`packages/blobs/`) and a list of files per package version (`packages/index/`). |

**What each instance keeps on its own disk** (none of it needs a backup: it's
fetched again or made again):

| Folder | What | How big |
|---|---|---|
| `<[plugins] dir>/.shared` | Copies of the shared plugin packages this instance uses: the files every machine needs and the one target that fits this machine (a multi-platform package's other targets stay in the store). | At most `[cluster.files] max_package_cache_bytes` (10 GiB), unless more is in use at once (a WARN says so). |
| `[director] files_dir` | Copies of the uploaded files (models, certificates, keys, samples) this instance's nodes, configurators and downloads use. | At most `[cluster.files] max_upload_cache_bytes` (10 GiB), unless more is in use at once. |
| `[director] nodes_dir` | Running nodes' working folders: links into the package copies, their `config/` files, and whatever the plugins write there. | Per plugin: what it keeps in its folder (some keep their progress there, e.g. the file and SQL sources). |
| `[plugins] dir` (the rest) | Staging of uploads being installed; with `share_packages = false`, the installed packages themselves. | A package's unpacked size while installing. |
| Logs, `[[telemetry.file]]` | This instance's own. | As configured. |

Every instance must reach the database server (SQL), the shared store
(HTTPS for an object store, or the mount), and every other instance on
`[cluster.internal]` (UDP and TCP). Its plugins connect to its own hub, as
on a single server. Remote plugins may connect to any instance: one whose
node runs elsewhere is redirected or passed through there ([remote
plugins](#remote-plugins)).

**When the shared store doesn't answer:** uploads, plugin installs and
upgrades fail (503) and can be retried. Whatever an instance has already
fetched keeps working; a node whose package or files it lacks doesn't
start (the scene shows "couldn't fetch …"), and pre-flight checks report it
as retryable. Nothing is lost: everything in the store was written before
the row naming it.

### Shared plugin packages

With `[cluster.files] share_packages = true` (the default):

- **Installing.** The instance that takes the upload checks it as a single
  server does (it unpacks it, validates it, runs its probes and, on an
  upgrade, the nodes' configurators), then writes it to the shared store:
  each file once (a file already there from another version isn't written
  again), then the package's file list, then the registry row. The row
  names the package's place in the store, so every instance sees the same
  version.
- **Fetching.** An instance fetches a package when it needs one: before
  starting a scene's local nodes, before running a configurator, a
  pre-flight check or a describe, before serving a plugin's files (icon,
  docs, editor files, a remote definition), and to run plugins' probes
  (only the probes). It takes the files every machine needs and the target
  that fits its own machine, checks each against its hash, and keeps them
  in `<[plugins] dir>/.shared`. Until scenes are placed on instances, every
  instance runs every enabled scene, so in practice each fetches the
  packages of every enabled scene's local nodes.
- **Upgrades and targets.** An upgrade is a new entry in the store; running
  nodes move to it when their scene reloads, as on a single server.
  Uploading another target of the same version (a merge) makes a new entry
  too, of the same archive: running nodes keep running on the copy they
  have.
- **The cache.** An instance drops its copy of a version no longer
  installed, and beyond `max_package_cache_bytes` the least recently used
  copies, never one that a running node or a configurator uses. A dropped
  copy is fetched again when it's needed.
- **Garbage.** The assigner deletes package versions no row names, and the
  files no remaining version lists, every ten minutes, once they're older
  than `grace`.
- `[plugins] install_dir` bundles work as on a single server, on every
  instance that has the folder: the first instance installs a package, the
  others find it installed. One instance having the folder is enough.

With `share_packages = false`, each instance keeps its own installs in its
`[plugins] dir`, as a single server does, and you install every package on
every instance yourself (the same `[plugins] install_dir` on each is the
simplest way). A package uploaded through one instance's API is on that
instance only: the others list the plugin (the registry is shared) but log
that its files are missing, and its nodes fail to start there. Packages
already in the shared store stay there, and every instance still fetches
them. A package installed while sharing was off stays on the instance that
installed it until it's upgraded or installed again with sharing on.

## How instances work together

The database is the cluster's single source of truth; instances never vote
among themselves.

- **Membership.** At start-up an instance joins: it writes its row (its id,
  a new *incarnation* per start, its addresses, labels and what it is) and
  then a heartbeat every `lease_renew_every`. An instance is alive while its
  heartbeat is younger than `lease_ttl`. At a graceful stop (SIGTERM, Ctrl+C,
  a restart) it drains first (below), so its scenes are placed elsewhere
  while they stop and each starts on its next instance as soon as it has
  stopped here (waiting at most `[cluster] drain_timeout`, 60 s); then it
  leaves: it frees what it still holds and is listed as `left` at once.
- **Draining.** `POST /api/cluster/instances/by-id/{id}/drain`, on any
  instance, marks one `draining`: it stays in the cluster and serves the
  API, but the assigner places no scenes on it, so those it runs move to
  the others, each stopped there first (its queues finished, its plugins
  shut down as at a stop) and then started by its next instance. Use it
  before maintenance. `DELETE …/drain` makes it `active` again; scenes that
  moved stay where they went (placement is sticky), new and moving ones
  may come back. A restart makes it active too.
  Rows of instances gone for a day are pruned.
- **An id held by another live instance.** A newcomer whose id another
  live incarnation holds **waits**: it isn't ready, logs an ERROR (once a
  minute), records a `duplicate_id` issue and tries again, until the other
  stops. If an instance's id is taken anyway (its heartbeats were late for
  a whole lease), it drops everything it held, records `replaced`, and
  joins again as a new incarnation.
- **Leases.** Work that must run on one instance at a time is held by a
  lease: a row naming its holder until an expiry on the *database's* clock,
  renewed every `lease_renew_every`. Each new holder gets a higher *epoch*
  (a fencing token). An instance takes a lease as gone a little before the
  database does (a fifth of `lease_ttl`, at most 2 s, counted from when it
  sent the renewal), so it stops before another can start; a renewal that
  fails or doesn't answer in time loses the lease by that deadline.
- **The assigner.** One instance holds the `cluster/assigner` lease: it
  decides where scenes run ([Where scenes run](#where-scenes-run)). When it
  dies, another takes the lease once it expires.
- **Noticing changes.** Every change others should notice (a join, a leave,
  a lease changing hands) bumps a change counter in the same transaction.
  The instance that made it sends a signed UDP notice to every live member,
  which then re-reads the tables. Notices are only triggers: one lost or
  forged costs at most an extra read, and every instance reads the counter
  every `check_every` anyway. No database notifications are used, so
  connection poolers such as PgBouncer in front of the database are fine.
- **The change feed.** Every write to the main database also bumps a
  counter per topic in the cluster database, in the same transaction:
  `scenes` (scenes, their graphs, drafts and uploads), `plugins` (the
  registry) and `probes` (uploaded probes); the change counter moves with
  it, and the instance announces it as above. Instances read the counters
  with the members, and when one moved, what shows its topic is brought up
  to date as it is for the instance's own changes: the web UI's live
  scenes list and scene views, scenes' checks, tunnels' schemas, the probes
  that run. That's why `[db.cluster]` must be in the main database's store
  (the counters are written by the main database's transactions).
- **Shared files.** A file uploaded to a node (or returned by a
  configurator, or brought by an imported scene) is written to
  `[cluster.files]` under `uploads/`, by its content's SHA-256, before the
  row naming it is committed; so any instance that sees the row finds the
  file. Each instance's `[director] files_dir` is a cache: before a scene's
  nodes start, a configurator or pre-flight check runs, an export is
  written or a file is downloaded, the instance fetches what it lacks
  (resuming a partial fetch, and refusing a file whose content doesn't
  match its name). The assigner deletes shared files no row names (live
  nodes, drafts, undo history) every ten minutes, once they're older than
  `grace` (1 hour by default), so an upload between its file and its row is
  never lost.
- **The upload cache.** An instance drops its copies of files no node has
  any more, and beyond `max_upload_cache_bytes` the least recently used,
  never one a scene running here uses or one used in the last ten minutes
  (an upload being saved, a configurator run, a download). A dropped copy
  is fetched again when it's needed. On a single server `files_dir` is the
  only copy, and nothing is trimmed.
- **Shared packages.** Plugin packages are kept in the same store, and
  fetched by the instances that need them; see
  [shared plugin packages](#shared-plugin-packages).
- **Changes on two instances at once.** Writes to the main database are
  taken one at a time across the cluster, as on a single server. A change
  prepared from what an instance read before writing (a node saved with
  its configurator's results, a batch, a draft submitted, rebased or
  resolved, a plugin upgrade checked against its nodes, a target merged
  into a shared package) is refused with a 409 asking to try again when
  that changed in between on another instance, never applied over it. Two
  edits to the same draft row from two instances at once: the later one
  wins.
- **Enabling and submitting.** On a single server, enabling a scene or
  submitting a draft to a running one runs its nodes' pre-flight checks
  first, and a submit with retryable problems waits (`WAITING`) before
  anything is committed. In a cluster the scene may run on another
  instance, so these checks there would say nothing about it: a submit is
  committed once the draft passes its check, which in a cluster also asks
  whether a live instance can run the scene (a problem when none can; see
  [Where scenes run](#where-scenes-run)). The pre-flight checks then run
  where the scene runs: the scene waits (`WAITING`, a running one keeping
  its previous graph meanwhile) or fails there, as a single server's
  director does after a start.
- **Losing the database.** An instance that can't reach the cluster database
  stays live (`/api/health/live` 200) but isn't ready (503): it can't know
  the cluster's state. Its leases lapse at their deadlines, so its work
  stops (its scenes too); once the database answers again, it records the
  outage as a `database_unreachable` issue and carries on.

## Where scenes run

Each enabled scene runs whole on one instance: all its local nodes as
processes there, its queues fed and drained there. The assigner decides
which, writes it down (the cluster database's `assignments`), and the
instance named takes the scene's lease (`scene/<id>`) before it starts it.
Every other instance leaves the scene alone: its status there is
`STOPPED`, with `placement` naming the instance that runs it.

- **What an instance must have.** The assigner picks among live, active
  instances that can run every one of the scene's local nodes:
  - a target of each node's plugin that the instance meets (plugins with
    `targets`, manifest version 3: its os, architecture, libraries,
    accelerators, … as its capabilities say);
  - every device a node claims (`x-flwrs-device`, `x-flwrs-resource` of
    type device), declared by the instance (`[capabilities] devices`, or
    found by a probe): a scene reading `/dev/video0` runs where that camera
    is;
  - the labels the scene requires. A scene says where it may run with a
    `placement` group in its settings (packing; `spread` is refused):

    ```json
    {"id": "site", "family": "placement",
     "policy": {"strategy": "pack", "required": true, "labels": {"site": "plant-2"}}}
    ```

    An instance has the labels of `[cluster] labels` and
    `[capabilities] labels` (and those its probes find). With `required`
    false the labels are a preference: an instance that has them is picked
    over one that doesn't.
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
  problem), unless tunnels join them; a scene with no instance left that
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
  broadcast id) run on one instance, so they're placed together, needing
  what all of them need. A scene's check lists it as a problem when it
  could run somewhere alone but no live instance can run it together
  with the enabled scenes it shares tunnels with (naming them), so it
  can't be enabled until that changes.
- **Staying put.** A scene stays where it runs while that instance is live
  and still has what the scene needs; nothing is moved to balance load. A
  new instance gets newly enabled scenes and those that must move.
- **Spreading.** A scene to place goes to the fitting instance that has
  the most of its preferred labels and settings' needs, then runs the fewest scenes, then the
  fewest nodes (larger scenes are placed first).
- **Nowhere to run.** A scene no live instance can run is assigned nowhere:
  its `placement` says why (what each instance lacks), its check lists it
  as a problem (so it can't be enabled while that holds), and it starts as
  soon as an instance that fits joins or gets what was missing.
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
  queue store's `scene_fences`). The instance taking a scene over raises
  the fence to its own lease's epoch before it opens any queue, and every
  write to a queue (adding events, deleting delivered ones, dropping it)
  first checks, in its own transaction, that the fence is still the one
  the queue was opened under. The old instance's writes are then refused
  (logged as warnings, `fenced`): its producers are told their events
  weren't taken, and it stops the scene as soon as it sees its lease is
  gone. (On MySQL / MariaDB a fenced queue's emptied table isn't truncated,
  since a truncate commits on its own.)
- **Purging a scene's queues** (`DELETE /api/scenes/by-id/{id}/spool`, or
  a node's) goes to the instance that runs the scene; another instance
  answers 409 and names it. While no instance runs it (disabled, or
  nowhere to run), any instance may purge it, under the same fence: an
  instance taking the scene over meanwhile keeps what it adopted.
- **Clean-up.** Queues are kept in shared stores, so a lost instance leaves
  nothing behind there that nobody cleans: every 10 minutes the assigner
  drops the stored queues of deleted scenes and nodes, the spill queues of
  scenes no instance runs (an owner always starts those afresh), the
  fences of deleted scenes, and the leases of scenes deleted a day ago.
  Durable queues of existing nodes stay until their scene runs again, as
  on a single server. What a store keeps is listed before the scenes are
  read, so a queue opened meanwhile is never dropped. Each instance also
  drops the node folders of scenes that are gone, and of scenes that moved
  to another instance at least 10 minutes ago (what a plugin kept there is
  behind the new owner's by then). On a single server all of this happens
  at start, as before.
- **Changes.** A change to a scene made on any instance reloads it on the
  instance that runs it (the change feed), as on a single server: only the
  nodes that changed restart.
- **Stopping an instance.** A graceful stop (SIGTERM, Ctrl+C) stops its
  scenes, releasing each lease as its scene stops, so the others take them
  over at once; a killed instance's scenes wait for their leases to expire.
- **On a single server** a scene's `placement` group checks this server's
  labels: a required label it hasn't is a problem of the scene's check.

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
  `alive=true` lists the live ones only.
- `GET /api/cluster/placements`: where each enabled scene is placed
  (`instance_id`, or none and the `problem`) and which instance runs it now
  (`running_on`: its lease's holder); a scene no longer placed whose old
  owner still stops it is listed with `assigned: false`.
- `GET /api/cluster/locations`: the remote locations nodes hold (scene,
  node, location, whether the running plugin asked for it, the instance).
- `POST` / `DELETE /api/cluster/instances/by-id/{id}/drain`: drain an
  instance or make it active again ([above](#how-instances-work-together));
  the answer says how many scenes it still holds.
- `GET /api/cluster/stream`: a page each of the instances, placements and
  issues as Server-Sent Events (`instances`, `placements`, `issues`, every
  `[scenes] stream_interval_ms`; `instances_offset`, `placements_q`, … pick
  the pages), for the web UI's Cluster page
  (instances, labels, heartbeats, scenes per instance, drain and take back,
  where each scene is placed, open issues and closing them).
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
- Telemetry (`[telemetry]`): `flwrs.cluster.member.up`,
  `flwrs.cluster.members`, `flwrs.cluster.assigner`,
  `flwrs.cluster.scenes.owned`, counters of membership and assigner changes,
  failed renewals, lost leases, database errors and refused datagrams, of
  scenes taken and released (`flwrs.cluster.scenes.taken` /
  `.released`) and the time their handovers took
  (`flwrs.cluster.scenes.handover`, ms summed: divided by `taken`, the
  average), and on the assigner `flwrs.cluster.scenes.unplaced` (enabled
  scenes no instance can run). Each instance exports with its instance id
  as `service.instance.id` (unless `[telemetry.otlp]` sets one) and
  `flwrs.cluster.instance.id`, and its labels as `flwrs.label.<key>`
  resource attributes.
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
  credentials; they aren't passed on. If it doesn't answer, the call gets
  a 502 naming it. A scene placed nowhere, or running here, is answered
  here. The scene view's status events come from the running instance
  too.
- **Merged:** `GET /api/status` (and the overview's live stream) shows the
  whole cluster: each instance writes its own figures to the cluster
  database every 2 s, and the instance asked adds them up: queue budget,
  spill memory and disk, hub connections; each running scene once, from the
  instance running it (`instance_id`, `sample_time`; `stale` when that
  instance's report is older than 6 s, e.g. while it's unreachable), and
  each instance's own figures in `instances`. Event rates are taken per
  scene from its own samples.
- **Stored checks and states:** the scenes list and the overview don't
  check scenes or ask every instance about every scene. The assigner keeps
  each scene's check in the main database, rechecking a scene when it, a
  plugin it uses, the members or a scene sharing a port, a reservation or a
  tunnel with it changes; each instance writes its own scenes' run states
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

## What's there

- Cluster mode as a setting, with the checks above.
- The cluster database, `[db.cluster]`: its own migrations (so a single
  server never gets its tables), run at start-up one instance at a time.
- Membership, leases, the assigner role, change notices, the change feed
  and issues, as above.
- Scenes placed on instances, by what they need, and moved when an
  instance dies, leaves or stops fitting ([Where scenes run](#where-scenes-run)),
  durable queues taken over and fenced against the previous instance, and
  what a lost instance leaves in shared stores cleaned up.
- Shared files and shared plugin packages, as above: uploads and installed
  plugins are on every instance.
- Rolling upgrades ([Upgrades](#upgrades)), a container image and
  Kubernetes and systemd examples ([Deploying](#deploying)).
- Health probes on every server, clustered or not, without auth:
  `GET /api/health/live` (the process answers) and `GET /api/health/ready`
  (the main database and the director answer, and in cluster mode the
  cluster database and the instance's membership; 503 names the failed
  checks). Point a load balancer's or Kubernetes' probes at them.
- `GET /api/server/info` names the instance (`instance_id`).
- Each instance's capabilities in its row, which the assigner places
  scenes by. Probes uploaded through the API
  (`[capabilities] allow_probe_upload`) live in the shared main database,
  so every instance runs them. A plugin package none of whose targets this
  instance meets is installed anyway, with a warning: another instance may
  run it ([plugin packages](plugin-spec.md#21-targets-a-build-per-machine)).
  Its nodes can be added to scenes, which then run on an instance that
  meets one of its targets; the scene's check lists it as a problem (so the
  scene can't be enabled) when no live instance does.

## Remote plugins

Every instance has a hub. Give remote plugins an address any instance
answers at (a DNS name listing them all, a load balancer), one instance's,
or a list of several (`--host a,b,c`, with one `--port` for all or one per
host; [protocol](protocol.md#3-processes-and-connections)): a plugin tries
them in turn, so it gets in while any of them is up. The instance it reaches
finds where the node's scene runs and, if the plugin offers the
`REDIRECT` capability ([protocol](protocol.md#21-redirects-capability-redirect);
every Rust SDK plugin does), sends it there; otherwise it passes the
plugin's connection through (below). The redirect is for that one
connection: when it's lost, the plugin starts again at the address(es) it
was given, and is sent on to wherever the scene runs by then (after a move, or
a failover).

- Only a plugin whose credentials match its node's (token, TLS, client
  certificate, as the target instance will check them) is told where it
  runs; anything else is refused as an unknown instance, as on a single
  server.
- An instance publishes where plugins reach its hub: its advertised host
  and its hub's ports, or `[cluster.remote_plugins] host`, `port`,
  `tls_port` (a NAT, a node port). A plugin that came over TLS is sent to a
  TLS listener, one over plain TCP to a plain one.
- **Instances behind one address** (a Kubernetes ingress or service, a
  load balancer that doesn't keep a plugin on one instance): a redirect
  can't name a single instance there. Set `[cluster.remote_plugins]
  redirect = false` on those instances (in every instance's config, for the
  whole cluster): no plugin is sent to them, and their nodes' plugins are
  passed through instead.
- **Passing through** (a plugin that doesn't follow redirects, or whose
  node runs on an instance taking none): the instance it reached has
  checked its credentials (and, over TLS, its client certificate), and
  opens a connection to the node's instance on its `[cluster.internal]`
  address (TCP; the same channel carries the API calls passed on between
  instances, each on a connection of its own, so a plugin's traffic and
  API calls never share one). Both prove they hold the cluster secret, and everything
  between them is encrypted with keys derived from it and fresh for each
  connection (ChaCha20-Poly1305). The node's instance takes the other's
  word for how the plugin connected (TLS, its certificate), and serves it
  as if it had come straight there. The plugin sees nothing of it; its
  traffic takes one more hop. If either instance goes away, the
  plugin's connection drops and it reconnects.
- A plugin connecting while its scene starts on the instance it reached,
  or while the scene is placed nowhere, has its connection closed (not
  refused: it comes back after its backoff).
- **When the instance a plugin was sent to goes away** (stopped, crashed,
  drained), the plugin's connection drops or its next one isn't answered:
  it tries the other hubs the redirect named, then the address it was
  given, and is sent on to wherever the scene runs by then. A hub it was
  sent to that no longer runs its node sends it back the same way.

## Failover, and what a move loses

**How long a scene is down.** When an instance stops gracefully (SIGTERM,
a restart, a drain), each of its scenes is released as soon as it has
stopped, and its next instance starts it at once: the gap is the stop and
the start. When an instance dies (killed, crashed, cut off), its scenes
wait for its leases to run out on the database's clock: `lease_ttl`
(15 s), then up to `check_every` (5 s) until the assigner sees it gone and
places them elsewhere (if the dead instance was the assigner, another takes
that role meanwhile), then their start: about 20 s plus the plugins' start
by default. A shorter `lease_ttl` (3 s at least) narrows the window, at the
price of more database writes and an instance more easily taken for dead
when the database is slow.

**What a move keeps and loses.** The new instance starts the scene as a
restart would:

- **Durable queues** are kept: the new instance takes them over from the
  shared queue store, and what wasn't acked is delivered again (at least
  once).
- **Memory and spill queues** start empty: the events they held are lost.
  Use durable queues where an event must not be.
- **Node folders** are each instance's own: what a plugin keeps there
  stays behind. That includes the file source's progress, the SQL source's
  cursor, the script transform's and accumulator's state, a kv store or a
  debug sink on SQLite, a MySQL change stream's position. On the new
  instance they start over (a source may send again what it had sent, or,
  started from "now", skip what happened in between). Keep state that must
  move with the scene outside the node folder: kv on Redis, a database the
  SQL plugins write to, PostgreSQL's change stream (its replication slot is
  its checkpoint).
- **Plugins** start fresh: events inside a plugin that weren't acked are
  redelivered from durable queues; counters and live feeds start over.
- **Devices and local paths** are a machine's own: a scene that needs one
  only one instance declares (a camera, a serial port) has nowhere to go
  while that instance is down.
- Sources' outside clients reconnect: an HTTP client's request in flight
  fails and is retried by the client, MQTT brokers redeliver to persistent
  sessions, remote plugins reconnect to wherever the scene runs then.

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

## Deploying

**The container image.** Each release has an image per server flavour
(`single`, `cluster`), for x86_64 and aarch64, as OCI archives:
`flwrs-<flavour>-<version>-image.oci.tar`. Load one with
`podman load -i …`, or push it to a registry with
`skopeo copy --all oci-archive:flwrs-cluster-<version>-image.oci.tar docker://registry.example.com/flwrs-cluster:<version>`.
It's Debian (bookworm-slim) with the server and its plugin bundle
(installed or upgraded at each start, `[plugins] install_dir`), running as
user 10001:

| | |
|---|---|
| `/etc/flwrs/config.toml` | The config: a single server on SQLite. Mount your own (cluster mode: as below). |
| `/data` | A volume: everything the server writes. |
| `8080` | The API and web UI. From outside the container they need a secret key: `FLWRS_SECRET_KEY` (16 bytes or more). |
| `7400` | The hub, for remote plugins. |
| `7402` (TCP and UDP) | Cluster mode's internal channel. |
| `/opt/flwrs/` | The server, `plugins/`, `probes/`, the licences. |

The image has a health check on `/api/health/ready`. Plugins are the
server's child processes; if a plugin dies leaving processes of its own,
only an init reaps them (`podman run --init`).

**Kubernetes:** [`deploy/kubernetes/`](../deploy/kubernetes/), applied with
`kubectl apply -k`: a StatefulSet of three instances, each taking its id
from its pod's name (`FLWRS_INSTANCE_ID`) and its address from its IP
(`FLWRS_CLUSTER_ADVERTISE`); a headless service for the instances' own
channel, services for the API and the hub, the config as a ConfigMap and
the secrets as files from a Secret; readiness, liveness and start-up probes;
Postgres and the shared file store outside. Fill in `config.toml`,
`secret.yaml` and the image, then apply. The hub service is a shared
address, so the config sets `[cluster.remote_plugins] redirect = false`.

**systemd:** [`deploy/systemd/`](../deploy/systemd/): a unit for a release
bundle unpacked into `/opt/flwrs`, its data in `/var/lib/flwrs`, secrets
from an environment file; restarts from the web UI use
`[server] restart = "exit"` and `RestartForceExitStatus=75`. For a cluster
instance, add the cluster sections of
[`config-examples/cluster.toml`](config-examples/cluster.toml) and its id,
secret and address to the environment file.

## The database server

A cluster's instances agree through one database server: Postgres (12 or
later; tested with 17) or MySQL / MariaDB (tested with MySQL 8.4 and
MariaDB 11.4).

- **One writable primary,** reached by every instance. Leases expire by
  the database's clock, not the instances'.
- **Replication for failover.** With asynchronous replication, a failover
  of the database can lose a lease write it had acknowledged, so for a
  moment two instances may each think they run a scene. Durable queues are
  fenced by the lease's epoch, so they stay consistent; what plugins did
  outside (a sink's request) may happen twice, as with any redelivery.
  Synchronous (Postgres), semi-synchronous (MySQL) replication or Group
  Replication narrow that window.
- **Galera / MariaDB Cluster and multi-primary Group Replication:** send
  every instance to one writer node (single-primary mode, or a proxy such
  as ProxySQL, MaxScale or HAProxy routing to one node). Writers take turns
  through a locked row, which several primaries only check at commit (as
  deadlocks to retry), and migrations take a `GET_LOCK`, which isn't
  replicated between nodes.
- **Poolers** (PgBouncer, ProxySQL) in session mode: a connection sets its
  schema when it opens, and migrations hold a session lock.
- **Load:** small. Each instance writes a heartbeat every
  `lease_renew_every`, its status every 2 s and its scenes' leases, and
  reads the counters every `check_every`; each change to scenes or plugins
  is a few rows more. Each instance opens up to `max_connections` per
  feature using the store (main database, cluster database, queues): 30 by
  default.

## Sizing

- **Three instances or more.** Two work, but while one is being upgraded
  or drained the other carries everything with no spare; with three, one
  can be down for maintenance and another can still fail.
- **Room for one missing:** size each instance so the others can run its
  scenes: with N instances, plan each for about (N−1)/N of its capacity.
  The assigner places by what scenes need, not by load, and doesn't move
  running scenes to balance it.
- Scenes pinned to one machine (a device, a required label only one
  instance has) don't fail over; give them a second machine with the same
  device or label where that matters.
- The database server and the shared file store are the cluster's single
  points of failure: run them highly available (above), and back them up
  ([what's shared](#how-a-cluster-is-laid-out)).

## Not yet

- **Balancing:** scenes stay where they are; a new instance only gets new
  and moved scenes.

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
access_key_id = "…"          # or auth = "identity": the machine's IAM role, no key
secret_file = "/run/secrets/flwrs-s3"
```

- **An instance id is required**, from `[cluster] instance_id` or the
  `FLWRS_INSTANCE_ID` environment variable (e.g. a Kubernetes pod's name).
  There's no default: host names aren't reliably unique in containers.
- **A cluster secret is required**, the same on every instance (16 bytes or
  more): instances sign the notices they send each other with it, and
  encrypt the plugin connections they pass through to each other.
- **Instances reach each other** on `[cluster.internal]` (UDP and TCP, port
  7402 by default) at the address they advertise: UDP for change notices,
  TCP for API calls passed on (one HTTP/2 connection per peer, closed
  after a minute without calls), push tunnels' events (one connection per
  peer, the same), partitioned scenes' events and plugins passed through.
- **Shared files are required** (`[cluster.files]`): a folder every
  instance mounts (NFS, a cloud file share), or an S3, GCS or Azure
  bucket, set up as the file plugins' `location`. Files uploaded to nodes
  and plugin packages live there; see
  [how a cluster is laid out](#how-a-cluster-is-laid-out).
- **Every store must be shared.** The main database (`[db.main]`), the
  cluster's own database (`[db.cluster]`, in the main database's store: it
  may name that store, never another) and node queues (`[director]
  queue_store` and the stores per kind of queue) must be on a Postgres or
  MySQL / MariaDB store (durable and cool scenes' shared queues may also be
  on a NATS JetStream or Kafka store); a SQLite store is refused at
  start-up, and a scene or node whose queues name one doesn't load (`check`
  says why). SQLite has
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
              │                          main DB, cluster DB, node queues,
              │                          plugin state, tunnel logs
              └───────────────────────▶  shared store ([cluster.files]: S3 / GCS / Azure / a mount):
                                         uploads/, packages/, blobs/
```

**What's shared** (the cluster's state; back these up):

| Where | What |
|---|---|
| Main database (`[db.main]`) | Scenes, their graphs and drafts, the plugin registry, which files are uploaded to which node, uploaded probes. |
| Cluster database (`[db.cluster]`, same store) | Instances, leases, assignments, the scenes' last loads, issues: rebuilt by the instances. And the pins operators set, which aren't. |
| Queue stores (`[director] queue_store`; per kind: `spill_queue_store`, `durable_queue_store`, `cool_queue_store`) | Spill and durable node queues, cool scenes' shared queues. Durable and shared ones may be on a message broker (NATS JetStream, Kafka), which keeps its bookkeeping (fences, out-of-order acks, readers' places) in the queue ledger beside the cluster database. |
| State store (`[plugins] state_store`, the queue store's unless set) | The state of plugin nodes set to keep it on the server (`state.backend` `server`). |
| Tunnel store (`[director] tunnel_store`, the queue store unless set) | The logs of tunnels with the `log` transport, and how far each source has read. |
| Shared store (`[cluster.files]`) | `uploads/`: files uploaded to nodes, by content hash. `packages/`: plugin packages, each file once by hash (`packages/blobs/`) and a list of files per package version (`packages/index/`). `blobs/`: events too large for their queue and plugins' `BLOB_REF` values ([`[blobs]`](configuration.md#blobs)), by day; an event's blob goes once the event is delivered, every blob after `[blobs] ttl` at the latest (whole days swept by the assigner). Plugins on an instance read and write them through its hub, or by a short-lived signed URL from an object store. |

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
  the others, each by a drain-move (below) and then started by its next
  instance. Use it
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
  lease: a row naming its holder (the instance and its incarnation). A
  lease lives as long as its holder's heartbeat: each heartbeat extends
  the instance's expiry (`lease_ttl` ahead, on the *database's* clock), and
  every lease it holds with it, so an instance holding thousands of leases
  writes one row per heartbeat, not one per lease. A lease whose holder
  left, was replaced or let its expiry pass is free. Each new holder gets a
  higher *epoch* (a fencing token). An instance takes its leases as gone a
  little before the database does (a fifth of `lease_ttl`, at most 2 s,
  counted from when it sent the heartbeat), so it stops before another can
  start; a heartbeat that fails or doesn't answer in time loses them all by
  that deadline.
- **Locks of a stalled instance.** An instance that freezes, or loses its
  network, in the middle of a transaction would keep its database locks,
  and so block the others, for as long as its connection lasts. So in
  cluster mode the database ends any of the server's sessions that sits
  idle inside a transaction for `lease_ttl`, which undoes the transaction
  (Postgres `idle_in_transaction_session_timeout`, MariaDB
  `idle_transaction_timeout`, MySQL `wait_timeout` while a transaction is
  open; set per session, nothing to configure). The instance gets an error
  for that write when it goes on, and opens a new connection. Writes it had
  waiting for the same lock each get it in turn, so several can add up to a
  few times `lease_ttl`. Plugins' own connections (the SQL plugins, or
  `state.backend = "database"`) aren't covered: set such a timeout for
  their user on the database server.
- **The assigner.** One instance holds the `cluster/assigner` lease: it
  decides where scenes run ([Where scenes run](#where-scenes-run)). When it
  dies, whichever instance asks first takes the lease once it expires.
  The role costs some CPU, so it's best on a plain instance: every 30 s
  the assigner compares the active instances, and hands the role straight
  to one that's clearly plainer than itself and has been live for 5
  minutes. What counts against an instance: each class of device and each
  accelerator it has, and labels and libraries few others have (a label
  that's different on every instance, such as a pod's name, counts for
  nothing). `[cluster] assigner` has the last word: `avoid` (it takes the
  role only while no active instance allows it, and gives it back) or
  `never`. A cluster whose live instances all say `never` places nothing.
- **Noticing changes: the change log.** Every change others should notice
  (a join, a leave, a lease changing hands, a scene placed, an order)
  bumps a change counter in the same transaction and logs what it was
  about in `change_log`: one row per thing (a member, a scene's
  assignment, a lease, an order) at the counter's new version. Every
  write to the main database does the same for what it changed: `scenes`
  with the ids of the scenes it touched (their graphs, drafts, checks,
  uploads; a write it can't name a scene for logs "any scene"),
  `plugins` (the registry) and `probes` (uploaded probes). That's why
  `[db.cluster]` must be in the main database's store (the main
  database's transactions write the log).
  Each instance keeps the version it has read up to and reads only the
  log's rows since, a batch at a time: it re-reads the members and
  scene assignments the rows name, and wakes only what follows the
  scenes they name (the director's running scenes, the plugin redirector,
  the web UI's live views). The assigner reads everything each round, as
  it needs all of it. The log keeps an hour; an instance further behind
  (or one just started) reads everything once. The instance that made a
  change sends a signed UDP notice to the instances it concerns (the
  scene's instances and the assigner, or everyone for a member or
  registry change), which then read the log at once. Notices are only
  triggers: one lost or forged costs at most an extra read, and every
  instance reads the log every `check_every` anyway. No database
  notifications are used, so [connection poolers](#poolers) in
  front of the database are fine.
- **What only the assigner does.** Work that needs every scene runs on
  the assigner alone, as on a single server: scenes' stored checks, and
  keeping tunnel sources' copies of their sinks' schemas up to date. The
  other instances hear of what it writes through the log.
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
instance named takes the scene's lease before it starts it. Every other
instance leaves the scene alone: its status there is `STOPPED`, with
`placement` naming the instance that runs it.

Scenes are **hot** or **cool** (the scene setting `defaults.mode`,
default `hot`): a hot scene runs whole on each instance running it, every
node there; a cool scene's nodes are placed on their own, each as
replicas on several instances ([Cool scenes](#cool-scenes)). The web UI
marks hot scenes with an orange flame and cool ones with a blue snowflake
in cluster mode (in the scenes list, the scene's header and the Cluster
page).

**Slots.** Every scene's events belong to its slots, `0` up to its slot
count. A scene runs on its slots' hosts: the assignment's slot map
(`hosts`: each instance with the ranges of slots it runs), and each host
holds a lease per range, `scene/<id>/<from>-<to>`. An ordinary scene has
one slot, so one host holding `scene/<id>/0-1`: that's what "the scene's
lease" means below. A **partitioned** scene (`defaults.partitioning`)
has more:

```json
"partitioning": { "slots": 256, "hosts": { "min": 1, "max": 1 } }
```

`slots` (1–4096, default 256) is how many slots its events are hashed
into (changing it starts the slots' state over); `hosts.min` is how many
instances it waits for (default 1), `hosts.max` how many may run it at
once (default `min`). The assigner places the scene as any other, then
adds the best fitting instances up to `max` (those running it already
first) and spreads its slots over them in ranges, moving as few slots as
it can when hosts come and go; the host of slot 0 is the one the
`placement` names. A host taking over a range gets an epoch above every
epoch those slots had, so a former host can't write over it; one going on
with part of its range keeps its epoch.

**Routing by slot.** A node of a partitioned scene names its events' key
in its settings, `partition.key`: dot paths into what it produces (at
most 8). A new trace's key is those fields' values (a string as its
UTF-8 bytes, bytes as they are, an integer as decimal text, anything
else as JSON; several fields each prefixed by its length, a missing one
empty), its hash XXH3-64 of them, except that a single integer field is
its own hash, so keys 0, 1, 2… fall into slots 0, 1, 2…. The event's
slot is the hash modulo the scene's slots. The hub puts the key and the
hash in the event's metadata ([protocol, section 7.2](protocol.md#72-metadata));
a transform's outputs keep their input's hash, so a trace stays on its
slot, and events from a node without a key stay where they were made. An
event whose slot another instance runs is handed to it on the internal
channel (a connection per scene and peer, in batches, a window of eight
unanswered), which puts it into the receiving node's queue there and
answers; the producer is acknowledged only once every copy is queued
(committed, for a durable queue). An instance that no longer runs the
slot says so, and the event goes to whoever runs it now.

A node's `partition.constant` (a string, instead of `key`) gives every
trace it starts the same key, so they all go to one slot (the string's
UTF-8 bytes, hashed the same way). `partition.template` (Jinja syntax,
the event's fields as variables; builds with `mapping-template`) makes
the key the rendered text, e.g. `{{ site }}/{{ device.id }}`, hashed
with XXH3-64. `partition.lua` (the body of `function(payload, meta)`;
builds with `mapping-lua`) returns it: an integer is its own hash, as a
single integer field's, other values their text's. A node has one of
the four; a scene using a template or Lua key is placed only on
instances built with that feature.

Where a source runs on a spread scene is its plugin's call
(manifest `partitioning`, [plugin specification](plugin-spec.md)) unless
the node's `partition.run` says otherwise (`every_host` / `one_host`):
on one host by default, the host of slot 0 (a camera, a timer, a change
stream); on every host for sources whose input each host gets a share of
(the HTTP and WebSocket sources behind a load balancer; the MQTT source,
which then subscribes with a shared subscription, `$share/flwrs-<node
id>/<filter>`, so the broker hands each message to one of them); and for
sources reading an input every host sees (the SQL source's table, the
file source's folder), on every host when the node has a key they can
filter by (fields, or a template where their manifest's `filter_keys`
says so: both of these do), each emitting only the rows or files of its
slots, and keeping its progress (cursor, files read) per slot in its
state on the server, so a slot's progress moves with the slot. The file
source splits files by the key when it reads only a file's own fields
(`path`, `name`, `size`, `modify_time`), else by the file's path: each
file is read by one host, and its events go on to their key's slots.
Without a key, or with a Lua key, they run on one host. Other nodes run on every host;
tunnel sources always on one, error catches on every one. The scene's
check warns about a source set to run on every host whose plugin
doesn't split its input: each host may read the same events.

The scene's status shows the slots its answering instance runs and
the events it forwarded and received (`partition`), and every host's
slots as it last reported them (`slot_hosts`: each held range with its
epoch, and per slot the events and bytes routed there and what's queued
for it). The web UI's Stats tab draws them as a strip of every slot,
coloured by host and shaded by its rate, and a table per host (ranges,
rates, share, queued). Telemetry has the same per scene and instance:
`flwrs.scene.slots.held`, `.events`, `.bytes`, `.queued`, `.forwarded`,
`.arrived` and `.handovers`.

**Handing a slot over.** When a range of slots moves to another host
(a host joins or leaves, an order), the instance giving it up first stops
routing its events to itself (new ones go to the next host, which holds
them until it has the range), then waits until its queues hold none of the
range's events any more, then asks its plugins offering `SLOTS` to let
those slots go ([protocol, section 24](protocol.md#24-slots-capability-slots)),
and only then releases the range's lease: the next host takes it, so a
key's events are handled in order across the move, and a plugin's
in-memory state for the slots is saved first. The wait is bounded by the
scene's `defaults.drain_timeout` (else `[cluster] drain_timeout`); past
it the range is let go anyway, and the instance gives up a lease it still
holds 30 s after that. The scene's status shows the ranges being handed
over (`partition.handing_over`) and how many were (`handovers`).

**Queues and state by slot.** Spill and durable queues of a scene spread
over several hosts are each instance's own (in the shared queue store,
named by the instance), and every event in them records its slot. A
host taking a range over moves the durable queues' events of those slots
into its own queues, and they're delivered there (at least once); an
instance that's gone leaves its spill queues to the collection, and its
durable ones once they're empty. Writes are fenced per slot (the queue
store's `slot_fences`): a former host can't write a slot's events once
another holds it. A node keeping state needs it on the server and a
plugin that splits it by slots (manifest `slots`; today the script
transform, the accumulator and its presets): its state requests name
their slot, are fenced by it, and its timers only work on the slots their
instance holds.

A scene spread over several hosts (`hosts.max` above 1) can't yet have
remote nodes, other state (in the node's folder, or a store of the
plugin's own), tunnel sinks or location reservations: each is a check
problem. Its sources without a key are a warning (their events stay on
the instance that made them), and so is this: events in memory queues are
lost when a host goes away. A drop at the receiving instance isn't
reported to its error catch nodes, and rebalancing still moves a scene as
a whole.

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
    it requests, and the rest of its [placement rules](#placement-rules).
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
- **Purging a scene's queues** (`DELETE /api/scenes/by-id/{id}/spool`, or
  a node's) is passed on to the instance that runs the scene, whichever
  one is asked. While no instance runs it (disabled, or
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
  instance that runs it (the change log), as on a single server: only the
  nodes that changed restart.
- **Stopping an instance.** A graceful stop (SIGTERM, Ctrl+C) stops its
  scenes, releasing each lease as its scene stops, so the others take them
  over at once; a killed instance's scenes wait for their leases to expire.
- **On a single server** a scene's `placement` group checks this server's
  labels: a required label it hasn't is a problem of the scene's check.

### Cool scenes

A cool scene (`"defaults": {"mode": "cool"}`) isn't placed whole: each of
its nodes runs as **replicas** (`replicas`, a node setting, else the
scene's `defaults.replicas`, else one: `{"min": 3}` runs three), at most
one per instance, each on an instance that meets the node's own needs (its
plugin's targets, devices, the settings' needs, the scene's placement
labels and taints; rules between scenes, pins and moves by hand don't
apply). The assigner keeps replicas where they run while they fit, places
the others where they leave the lowest load, and writes where each node's
replicas run (the assignment's `replicas`). A node short of instances
runs the replicas that fit; the scene's placement problem says which.
There are no scene leases: the assignment is the ownership, and an
instance runs (and reloads, when its replicas come and go) the nodes
placed on it. Error catches run wherever any of the scene's replicas does.
The scene's status, asked of any instance, covers every replica: one
report per node, its counters every replica's added up, and `replicas`
listing each instance's; the Cluster page lists where each node's replicas
run (and a keyed node's partitions).

#### Autoscaling

A node whose `replicas` has a `max` above its `min` (`{"min": 1, "max":
4}`) scales between them by its **backlog**: the events waiting in its
shared queue, as the instances running it report it. Its target is
`replicas.target_backlog` events per replica (the node's, else the scene's
`defaults.replicas`, else `[cluster.autoscale] target_backlog`, 100). Each
round (every `check_every`) the assigner works out how many replicas the
backlog needs (backlog ÷ target, rounded up, between `min` and `max`):
more than run are placed at once; fewer take one replica away only after
the backlog has stayed that low for `[cluster.autoscale] scale_down_after`
(5 minutes), and again before the next. A replica taken away stops on its
instance; the events it had leased go back to the others (a keyed node's
partitions are handed over as when a replica moves). With fewer instances
fitting than the backlog needs, the node runs on those there are. The node
reports `replicas_wanted` (the replicas placed) beside the replicas
running; the scene canvas shows them as ×N (×running/placed while it
scales), and the edge into a cool node its queue's backlog. A new assigner
starts its waits over.

Every receiving node has **one shared queue**, in the cool queues' store
(`[director] cool_queue_store`, else `queue_store`: a Postgres, MySQL /
MariaDB, NATS JetStream or Kafka one), whoever sends to it and wherever
its replicas run: in a database, a table `pull_<id>` of the queue schema
per node (`pull_queues` lists them), or `pull_events` with
`queue_tables = "shared"`; on a broker, a stream or topic per node.
Producers append to it, on any instance; how its replicas share it is the
node's `delivery` (`{"type": …}`):

- `shared` (the default): each replica takes the next events. No order
  and no split by key, but a replica that's held up leaves its share to
  the others.
- `keyed`: each event belongs to one of the node's `partitions` (1–4096,
  default 64) by its key, and each partition to one replica at a time, so
  a key's events go to one replica, in the order they were queued. The
  key is the node's own (`key`: dot paths into the event as it arrives,
  after the edge's mapping; or `constant`, `template`, `lua`, as a
  partition key's), else the key the event's trace got from its source
  (`config.partition`), else its event id. The assigner spreads the
  partitions over the node's replicas; each replica's instance holds its
  partitions by leases (`scene/<scene>/<node>/<from>-<to>`) with epochs,
  and the queue gives a replica only rows of partitions whose lease it
  holds at their epoch. A partition moving to another replica is handed
  over as a partitioned scene's slots are: the old replica stops taking
  its events, finishes those it has (or the drain timeout passes), its
  plugin lets the partition go, and only then is the lease released. The
  plugin sees its partitions as slots (`SLOTS`), so a keyed node may keep
  state on the server (manifest `state` and `slots`): kept per partition
  and fenced by its lease, it follows the partition.
- `broadcast`: every replica gets every event, in order: the queue is a
  log, each replica reads it from its own place (a new replica from the
  newest event), and events every replica has read are dropped. A
  replica's place stays for a minute after it leaves the node's
  replicas; the log holds what the slowest one hasn't read, and its
  `capacity` pushes back on producers as any queue's does.

On a broker:

- **NATS JetStream**: a stream per node (a subject per partition); shared
  and keyed delivery through durable consumers (one per partition for
  keyed), their ack wait the lease; broadcast readers read the stream from
  their places (kept in the ledger).
- **Kafka**: a topic per node. Shared delivery uses a share group
  (KIP-932, Kafka 4.2 and newer, found by the brokers' `share.version`):
  each event goes to one replica at a time, under the broker's acquisition
  lock. Older brokers have no share groups: the replicas split the topic's
  partitions (`partitions` in the store) as a consumer group, so a replica
  that's held up keeps its partitions' events waiting, and there are never
  more working replicas than partitions. For true shared delivery there,
  use another store. Keyed delivery gives each of the node's partitions a
  topic partition; broadcast uses one partition. Outside share groups,
  acks are kept in the ledger, the committed offset follows the oldest
  event not acknowledged, and records behind it are deleted.

A broker has one visibility for all its leases (30 s), and a returned
event's attempt is the broker's delivery count.

A replica takes up to 64 events (4 MiB) at once
under a lease of 30 s, extended while it works on them; acked events are
deleted, refused ones go back with their attempt counted, and the events
of a replica that's gone are taken by the others once their lease runs
out (at least once). An instance that appends events
(or gives some back) nudges the instances running the node's replicas, a
datagram on the internal channel (at most one per node every 50 ms), so
an idle replica takes them at once; an empty queue is otherwise polled
from every 20 ms up to every 5 s, which also picks up events whose lease
ran out. A full queue (`capacity`, `max_bytes`, counted across the
cluster every second; in a database store by one of the node's
instances, the others reading that count, `pull_depths`) pushes back
like any other: `block` waits, other policies drop the new event (`drop_oldest` acts as
`drop_newest`). A node's shared queue stays when it leaves an instance;
it's dropped once the node is gone from the scene (the assigner's
housekeeping, or a single server's start).

The scene check lists what a cool scene can't have: tunnel nodes, nodes
keeping state (but keyed ones keeping it on the server split by slots),
`defaults.partitioning` (a source's `config.partition` gives traces their
key; its `run` is ignored), a `delivery` on a source, more than one
replica of a source whose plugin doesn't share its input between
instances (manifest `partitioning`: `every_host`, as the MQTT source), or
of a node reserving a location. On a single server a cool scene runs
whole, as a hot one (one of each node), with a warning.

**Remote nodes** of a cool scene: each replica's instance expects a
plugin, so run as many remote plugins as replicas, giving them every hub
(or one address in front of them all). A plugin reaching an instance
whose replica already has one, or one running none, is sent to a replica
instance that has none (by the instances' status reports): redirected if
it follows redirects and that instance takes them, else passed through,
as any remote plugin is ([Remote plugins](#remote-plugins)), so an
ingress or load balancer in front of the hubs works too. With every
replica taken it's closed, and comes back later.

### Placement rules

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

**Taints** keep scenes off an instance unless they tolerate them, as in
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

**Requests.** A node may say what it needs (`runtime.requests`: `cpu`
cores, fractions allowed, and `memory_bytes`; a plugin's manifest may set
them in `runtime_defaults`); a scene requests the sum of its local nodes'.
A scene is placed only on an instance with that much left of its capacity
([Load and capacity](#load-and-capacity)): its cores, and its memory where
it's known, less what the scenes placed there request. Scenes without
requests take nothing off. Requests decide only where a scene fits; load,
as measured, still decides among the instances where it does.

**The order.** For each scene to place, the assigner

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

### Load and capacity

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

### Duplicates across instances

A node's dedup by an idempotency key (`runtime.dedup`, see the README)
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

### Tunnels across instances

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

Writes to a log and to a source's place are fenced by the writing scene's
lease, as queues are: an instance that lost a scene can't append or move
a place any more.

### Rebalancing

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
and `sustain`, follows the same `mode`, and is handed over as above.

What rebalancing leaves alone:

- a scene moved, placed or put back within `cooldown` (`30m`);
- a scene a move would lose something of (see
  [What a move loses](#failover-and-what-a-move-loses)) unless all of its lossy nodes
  allow it (`runtime.allow_lossy_moves`, or the scene's
  `defaults.allow_lossy_moves`); a scene whose only losses are memory and
  spill queues, or plugin state that drains, counts as movable, as a
  drain-move empties them first;
- everything, with `mode = "off"`; with `mode = "suggest"` moves are only
  listed, for an operator to make (by a pass, below);
- a pinned scene, beyond its pin (below).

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

**Rebalance now.** `POST /api/cluster/rebalance` (the Rebalancing tab's
button) has the assigner make one pass out of turn, whatever the `mode`.
Only the waits are lifted: it doesn't wait for `sustain`, it moves
recently placed scenes too, and it makes as many moves as it takes to
bring the loads within `threshold`. The rest holds as ever: scenes a move
would lose something of stay, pins are kept, and a move that doesn't
drain in time is given up. `?dry_run=true` answers the moves without
making them; the assigner works the pass out again when it makes it.

### Moving a scene by hand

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
  ([Placement rules](#placement-rules)); each instance in the list shows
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
  instance or make it active again ([above](#how-instances-work-together));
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
    [autoscaling](#autoscaling) added to cool scenes' nodes and took away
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
  many; a refresh (above) has them write at once. The same rows feed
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

## What's there

- Cluster mode as a setting, with the checks above.
- The cluster database, `[db.cluster]`: its own migrations (so a single
  server never gets its tables), run at start-up one instance at a time.
- Membership, leases, the assigner role, change notices, the change log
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
when the database is slow. An instance that froze in the middle of a
database write can hold the others up for another `lease_ttl`, or a few
([locks of a stalled instance](#how-instances-work-together)).

**What a move would lose, scene by scene.** Each scene's check (in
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

**Drain-moves.** When a scene leaves an instance that's still alive (the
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
A move made by [rebalancing](#rebalancing) that may not lose events is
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

**Cool scenes** have no scene to move: when an instance dies, its
replicas stop with it, and the others go on. Once the assigner sees it
gone (as above: `lease_ttl`, then up to `check_every`), each node's
replicas are placed again on the instances left (as many as fit; a node
short of instances says so in the scene's placement problem). Its events
are in the node's shared queue, so nothing is lost: those the dead
replicas had taken come back once their lease runs out (30 s) and go to
the replicas left, delivered again (at least once). A keyed node's
partitions held there wait for their leases to run out, then go to other
replicas at a new epoch, so the dead replica's state for them can't be
written over theirs. A broadcast replica's place is dropped a minute
after it left the node's replicas; the others read on from theirs. An
instance stopped gracefully hands its keyed partitions over first, and
returns what it had taken at once.

**What a move keeps and loses.** The new instance starts the scene as a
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

**The container image.** `hyarthi/flwrs:<version>-cluster` on Docker Hub,
for amd64 and arm64: Debian with the server, running as user 10001,
without plugins. What it holds, its ports, and how plugins get in:
[the image's README](../release/image/README.md). A cluster's config is
mounted at `/etc/flwrs/config.toml`; secrets come as files or from the
[environment](configuration.md#environment-variables). A plugin uploaded
to one instance is there for all of them
([shared packages](#shared-plugin-packages)).

**Kubernetes, with Helm:** the [chart](../deploy/helm/flwrs/README.md)
installs one server or a cluster (`cluster.enabled`), upgrades it an
instance at a time, and takes the config as values.

**Kubernetes, with the operator:** its [chart](../deploy/helm/flwrs-operator/README.md)
installs it once; then clusters are [`FlwrsCluster` resources](../operator/README.md),
and scenes and plugins can be resources beside them.

**Kubernetes, without Helm:** [`deploy/kubernetes/`](../deploy/kubernetes/), applied with
`kubectl apply -k`: a StatefulSet of three instances, each taking its id
from its pod's name (`FLWRS_INSTANCE_ID`) and its address from its IP
(`FLWRS_CLUSTER_ADVERTISE`), its labels from its pod's (a downward API
file, `[cluster] labels_file`); a headless service for the instances' own
channel, services for the API and the hub, the config as a ConfigMap and
the secrets as files from a Secret; readiness, liveness and start-up probes;
Postgres and the shared file store outside. Fill in `config.toml` and
`secret.yaml`, then apply; plugins are uploaded with the admin token. The hub service is a shared
address, so the config sets `[cluster.remote_plugins] redirect = false`.

**systemd:** [`deploy/systemd/`](../deploy/systemd/): a unit for a release
bundle unpacked into `/opt/flwrs`, its data in `/var/lib/flwrs`, secrets
from an environment file; restarts from the web UI use
`[server] restart = "exit"` and `RestartForceExitStatus=75`. For a cluster
instance, add the cluster sections of
[`config-examples/cluster.toml`](config-examples/cluster.toml) and its id,
secret and address to the environment file.

### The file store without a key

In a cloud, an instance can reach the file store as the role of its pod or
machine, with no key to keep or replace. Leave the key and the secret out
and say so:

```toml
[cluster.files]
type = "s3"
bucket = "flwrs-files"
auth = "identity"
# region: AWS_REGION, which EKS and ECS set, unless given here
```

`auth = "identity"` never uses a key, not even one in the environment.
`auth = "key"` insists on `access_key_id` and the secret, so a forgotten one
is an error at the start. Without `auth`, S3 takes the key if there is one,
else `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`, else the role. Azure's
`auth` is `identity` unless set; GCS uses the machine's identity unless
`credentials_file` names a key.

What gives a pod its role, with the Helm chart's values:

| | Set up in the cloud | Values |
|---|---|---|
| **EKS, Pod Identity** | an association of the role with the namespace and service account (the Pod Identity agent runs in the cluster) | none |
| **EKS, IRSA** | a role that trusts the cluster's OIDC provider for the service account | `serviceAccount.annotations`: `eks.amazonaws.com/role-arn: arn:aws:iam::…:role/flwrs` |
| **GKE, Workload Identity** | a Google service account the Kubernetes one may act as | `serviceAccount.annotations`: `iam.gke.io/gcp-service-account: flwrs@….iam.gserviceaccount.com` |
| **AKS, Workload ID** | a managed identity with a federated credential for the service account | `serviceAccount.annotations`: `azure.workload.identity/client-id: …`; `podLabels`: `azure.workload.identity/use: "true"` |

With the operator, make the service account yourself, with the annotation,
and name it in `spec.pod.serviceAccountName`; labels go in `spec.pod.labels`.
Outside Kubernetes, an EC2 instance's role, an ECS task's role, a Google VM's
service account and an Azure VM's managed identity work without more.

- **Rights:** on S3 the role needs `s3:ListBucket` on the bucket, and
  `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject` and
  `s3:AbortMultipartUpload` on its objects. On Azure: *Storage Blob Data
  Contributor*. On Google Cloud: *Storage Object User*, and *Service Account
  Token Creator* on itself, to sign URLs.
- **Signed URLs end with the role's session.** Plugins may read
  [blobs](configuration.md#blobs) by signed URLs, good for `[blobs] url_ttl`.
  One signed with a role's temporary keys stops working when those keys
  expire, which can be sooner. Keys are renewed when they have five minutes
  left, so a URL is good for that long at least.
- **Local plugins run with the same role.** They inherit the server's
  environment and network, so a file plugin's location can use
  `auth = "identity"` as well; but so can any plugin installed here. Give the
  role only what flwrs needs, and a node its own key where it needs another
  bucket.
- AWS profiles and single sign-on (`~/.aws`) aren't read.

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
- **Load:** small. Each instance writes a heartbeat and renews its leases
  (one statement for all of them) every `lease_renew_every`, its status
  report every 10 s (one small row, and one per scene whose figures
  changed), and reads the change log every
  `check_every`; the assigner writes scenes' loads when they move
  (or once a minute); each change to scenes or plugins is a few rows more.
- **Connections:** each instance opens up to `max_connections` (20) to the
  store, shared by everything it keeps there (main database, cluster
  database, queues, tunnel logs, plugin state), and keeps them open while
  idle (MySQL / MariaDB: up to a minute). Two of them are reserved for
  heartbeats, leases and short lookups, so busy queues never cost an
  instance its scenes. Size the server's connection limit for every
  instance at once: Postgres' default (100) is enough for four, MySQL's
  (151) for seven. SQL plugins and nodes keeping their state in a database
  open connections of their own.

### Poolers

A database server has a cost per connection, so beyond some ten instances
put a pooler in front of it: many client connections share a few server
connections, each lent for one transaction at a time. With hundreds of
instances it's a requirement. flwrs keeps nothing in its sessions, so it
works with:

- **PgBouncer** 1.21 or newer with `pool_mode = transaction` and
  `max_prepared_statements` above 0 (say 200; flwrs uses prepared
  statements).
- **ProxySQL** for MySQL (tested) and MariaDB (not tested through it),
  with one writer in the hostgroup and no read/write split.

Point the store's `url` at the pooler and `direct_url` at the server itself,
which migrations use at start-up: they hold a session's lock.

```toml
[stores.shared]
backend = "postgres"
url = "postgres://flwrs@pgbouncer.example.com:6432/flwrs"
direct_url = "postgres://flwrs@db.example.com:5432/flwrs"
password_file = "/run/secrets/flwrs-pg"
```

**Limit idle transactions yourself.** An instance that stalls inside a
transaction holds its locks until its session ends. Connected directly,
flwrs asks the server to end such sessions after `lease_ttl`; through a
pooler it can't, since sessions are shared. Set the limit to `lease_ttl`:

- Postgres: `ALTER ROLE flwrs SET idle_in_transaction_session_timeout = '15s'`
  (flwrs logs a warning at start-up while the role has no such limit), or
  PgBouncer's `idle_transaction_timeout = 15`.
- ProxySQL: `mysql-max_transaction_idle_time = 15000` (milliseconds; its
  default is four hours).

Size the pooler's server connections by load (20 to 50 are plenty to start
with: writers to the main and cluster databases take turns anyway), and its
client limit for `max_connections` times the number of instances.

### SQL nodes behind a pooler

The SQL plugins, and plugins keeping their state in a database, connect on
their own, not through a store. Each such node keeps up to 4 connections
(`max_connections`), on every instance or replica it runs on. A pooler helps
once nodes × instances × 4 nears what the server takes and the load can't be
split over several servers. With a few nodes it doesn't: every statement
takes a detour. (Measured on one laptop, 40 busy connections shared 20
server ones through PgBouncer, and each statement took about three times as
long, 0.15 → 0.45 ms with one client; the detour there is a long one.)

So it's off unless the node's connection says so:

```json
{ "type": "postgres", "url": "postgres://app@pgbouncer:6432/app", "pooler": true }
```

- **Without it**, PgBouncer refuses the connection (the statement timeout is
  a start-up option), and the error names the setting. ProxySQL works, but
  the node logs a warning: it may not share the connection.
- **The statement timeout** is then kept by the plugin: it has the server
  cancel what runs longer (on MySQL every statement, not only `SELECT`s).
- **`direct_url`**, the server's own URL, is needed for what keeps a session:
  the SQL source's `listen` trigger and the change stream (`sql_cdc`).
- **No `options` in a Postgres URL**: PgBouncer takes a search path, but its
  other clients then see it too. Name tables with their schema, or set the
  role's `search_path`.
- **PgBouncer** 1.21 or newer, `pool_mode = transaction` and
  `max_prepared_statements` above 0. Checked with 1.26.
- **ProxySQL**, checked with 3.1 for MySQL and MariaDB. After an insert into
  a table with an `AUTO_INCREMENT` column it keeps the connection to that
  client for up to 10 s; the plugins don't need that:
  `mysql-auto_increment_delay_multiplex = 0`, unless other clients read
  `LAST_INSERT_ID()`.

## Sizing

- **Three instances or more.** Two work, but while one is being upgraded
  or drained the other carries everything with no spare; with three, one
  can be down for maintenance and another can still fail.
- **Room for one missing:** size each instance so the others can run its
  scenes: with N instances, plan each for about (N−1)/N of its capacity.
  Placement and [rebalancing](#rebalancing) go by load, but nothing keeps
  an instance from being given more than its capacity when all are full,
  and scenes pinned by their local state don't move to even things out.
- **Give each instance its real capacity.** In a container, check the
  figures it logs at start-up ([load and capacity](#load-and-capacity)):
  with neither a request nor a limit known, it takes the whole machine's,
  and instances sharing a machine each count all of it.
- **Keep state where it can move** (`state.backend` `server` or
  `database`) for scenes that should fail over or be rebalanced without
  starting over.
- Scenes pinned to one machine (a device, a required label only one
  instance has) don't fail over; give them a second machine with the same
  device or label where that matters.
- The database server and the shared file store are the cluster's single
  points of failure: run them highly available (above), and back them up
  ([what's shared](#how-a-cluster-is-laid-out)).

## Not yet

- **Cool scenes'** autoscaling goes by the backlog only (not by CPU or
  the age of the oldest event). On a broker, events keep no order between
  partitions, and spill queues never go to a broker.

- **Spreading one scene by load:** a partitioned scene runs on as many
  hosts as `hosts` allows, and rebalancing moves its slots between them,
  but the assigner doesn't yet add or remove hosts as the scene gets
  busier or quieter.

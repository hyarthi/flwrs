# How a cluster works

What a [cluster](cluster.md) keeps where, and how its instances agree.
You don't need this to use one; it helps when you size, back up or debug
one.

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
plugins](cluster-deploying.md#remote-plugins)).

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
  in `<[plugins] dir>/.shared`.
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
- **A package for other machines.** A package none of whose targets fits
  the instance taking it is installed anyway, with a warning: another
  instance may run it ([targets](plugin-spec.md#21-targets-a-build-per-machine)).
  Its nodes run on an instance that meets one of its targets; while no live
  one does, the scene's check lists it as a problem.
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
  a restart) it [drains](cluster-operations.md#draining-an-instance) first, so its scenes are placed elsewhere
  while they stop and each starts on its next instance as soon as it has
  stopped here (waiting at most `[cluster] drain_timeout`, 60 s); then it
  leaves: it frees what it still holds and is listed as `left` at once.
- **Gone instances.** Rows of instances gone for a day are pruned.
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
  decides where scenes run ([Where scenes run](cluster-placement.md)). When it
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
  notifications are used, so [connection poolers](cluster-deploying.md#poolers) in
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
  [Where scenes run](cluster-placement.md)). The pre-flight checks then run
  where the scene runs: the scene waits (`WAITING`, a running one keeping
  its previous graph meanwhile) or fails there, as a single server's
  director does after a start.
- **Losing the database.** An instance that can't reach the cluster database
  stays live (`/api/health/live` 200) but isn't ready (503): it can't know
  the cluster's state. Its leases lapse at their deadlines, so its work
  stops (its scenes too); once the database answers again, it records the
  outage as a `database_unreachable` issue and carries on.

## Changes, purges and clean-up

- **Changes.** A change to a scene made on any instance reloads it on the
  instance that runs it (the change log), as on a single server: only the
  nodes that changed restart.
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

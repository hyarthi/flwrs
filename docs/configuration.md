# Server configuration

The flwrs server reads one TOML file: `--config <path>`, by default `./config.toml`. Every section and every key is optional; what's left out gets the default listed here. Misspelt keys aren't ignored silently: the strict sections (`[hub]`, `[director]`, `[scenes]`, `[http.auth]`, `[telemetry.otlp]`, the stores) refuse them at start-up, and the web UI's check lists every unknown key. Relative paths resolve against the server's working directory (file settings of a store against its `dir`: see [Stores](#stores)).

The web UI's server page shows the same settings as forms, with each value's source (file, environment, default), and checks a change before it's saved (`[http] config_edit`; see [`[server]`](#server)).

Sizes are bytes, times with `_ms` milliseconds and with `_s` seconds; durations written as text take `90s`, `30m`, `6h`, `1d`, `2w`.

Contents: [Sample files](#sample-files) · [`[http]`](#http) · [`[http.auth]`](#httpauth) · [`[server]`](#server) · [`[runtime]`](#runtime) · [`[logging]`](#logging) · [Stores](#stores) · [`[db.main]`](#dbmain) · [`[cluster]`](#cluster) · [`[db.cluster]`](#dbcluster) · [`[hub]`](#hub) · [`[hub.tls]`](#hubtls) · [`[director]`](#director) · [`[scenes]`](#scenes) · [`[plugins]`](#plugins) · [`[capabilities]`](#capabilities) · [`[telemetry]`](#telemetry) · [Environment variables](#environment-variables)

## Sample files

Complete configs for common set-ups, in [`config-examples/`](config-examples/). Copy one and adjust it. A test checks each of them the way the server does, so they stay valid as settings change.

| File | For |
|---|---|
| [`minimal.toml`](config-examples/minimal.toml) | Trying it out: the web UI on port 8080, everything else at its defaults, open to this machine only. |
| [`single-server.toml`](config-examples/single-server.toml) | One server behind a reverse proxy that terminates TLS: a secret key, file logging, data under `/var/lib/flwrs`, plugin uploads, restarts by systemd. |
| [`edge.toml`](config-examples/edge.toml) | A small device: few threads, small queue budgets, syslog, stats in local files written rarely (flash), plugins installed from a bundled folder. |
| [`postgres.toml`](config-examples/postgres.toml) | The main database and node queues on Postgres. |
| [`mysql.toml`](config-examples/mysql.toml) | The same on MySQL or MariaDB. |
| [`mixed-stores.toml`](config-examples/mixed-stores.toml) | The main database on Postgres, queue files on a fast local disk. |
| [`brokers.toml`](config-examples/brokers.toml) | Durable queues on Kafka (or NATS JetStream), the rest on Postgres. |
| [`remote-plugins.toml`](config-examples/remote-plugins.toml) | Plugins on other machines connecting over TLS (tokens or client certificates), and remote configurator endpoints. |
| [`telemetry.toml`](config-examples/telemetry.toml) | Stats and traces exported to an OpenTelemetry collector, stats kept in local files. |
| [`cluster.toml`](config-examples/cluster.toml) | One instance of a cluster: every store on a shared Postgres server, the instance id and address from the environment, the cluster secret from a file. |

The repository's [`config.dev.toml`](../config.dev.toml) is the development config (`cargo dev`): everything under `./.data/`.

## `[http]`

The management API and the web UI.

| Key | Default | What it does |
|---|---|---|
| `enabled` | `true` | `false`: no HTTP server at all. Scenes still run, e.g. on an edge box that was configured and then runs without its management API. |
| `host` | `"0.0.0.0"` | The address to listen on (`0.0.0.0`: every interface). |
| `port` | `80` | The port to listen on. |
| `swagger_ui` | `false` | Serve Swagger UI at `/swagger-ui`, where the build has it (feature `swagger-ui`). The OpenAPI document at `/api-docs/openapi.json` is always served. |
| `config_edit` | `false` | Let the web UI's server page edit this file. Some keys stay locked even then (below), saving asks for the secret key again, and this key can only be set here. Ignored in cluster mode: the page never edits a cluster instance's file. |

Whatever `[http.auth]` says, two probes answer without auth, for load balancers and orchestrators: `GET /api/health/live` (200 while the process answers) and `GET /api/health/ready` (200 when the main database and the director answer, and in cluster mode the cluster database and the instance is a member in good standing (joined, its id not held by another live instance, the cluster database answering its heartbeats), each within 2 s; else 503 naming the failed checks). A cluster instance that loses its database stays live but isn't ready.

## `[http.auth]`

Who may use the API and the web UI. With a key, the web UI asks for it once and keeps a session cookie, and scripts send `Authorization: Bearer <key>`. Without a key, only clients on this machine get in, and only when they name the server by a loopback address. An invalid section stops the start. The whole section is locked against editing from the web UI.

| Key | Default | What it does |
|---|---|---|
| `secret_key` | none | The key, at least 16 bytes (`openssl rand -hex 32`). Prefer `secret_key_file` or `FLWRS_SECRET_KEY`, so the key needn't sit in this file. |
| `secret_key_file` | none | A file holding the key (surrounding whitespace ignored). Used when `secret_key` isn't set. |
| `session_ttl` | `"7d"` | How long a login lasts (at most a year). |
| `allowed_origins` | `[]` | Other origins (`https://flwrs.example.com`) allowed to send state-changing requests with a session, e.g. when a proxy serves the UI under another name than the `Host` the server sees. |
| `secure_cookie` | unset | `Secure` on the session cookie. Unset: set when a proxy says the request came over HTTPS (`X-Forwarded-Proto: https`). |

The key travels with every login or bearer request, so put TLS in front of the server (a reverse proxy) when it's reached over a network. Behind a proxy on the same machine every client looks like loopback, so set a key there.

## `[server]`

Restarts from the web UI's server page.

| Key | Default | What it does |
|---|---|---|
| `restart` | `"exec"` | `exec`: the server restarts itself (on Unix in place, with the same PID, so systemd and launchd keep tracking it; elsewhere it starts a new process and exits). `exit`: it stops with status 75, for a service manager to start it again. |
| `confirm_timeout_s` | `120` | After a restart with a changed config, the change must be confirmed on the page within this time, or the previous config comes back (with another restart). At least 30. |

## `[runtime]`

| Key | Default | What it does |
|---|---|---|
| `threads` | `0` | Cores the server itself uses: `1` = single-threaded, N = the main thread + N - 1 workers, `0` = one worker per core. Plugins are separate processes: see `[director] plugin_threads`. |

## `[logging]`

The server's own log. Without this section: the console, at INFO.

| Key | Default | What it does |
|---|---|---|
| `id` | `"flwrs"` | The syslog process name and the log files' prefix. |
| `format` | `"PLAIN"` | The line format (only `PLAIN` so far). |
| `level` | `"INFO"` | `TRACE`, `DEBUG`, `INFO`, `WARN` or `ERROR`. |

Each `[[logging.sinks]]` entry is a place records go (default: one `CONSOLE`):

| Key | Default | What it does |
|---|---|---|
| `sink_type` | required | `CONSOLE`, `FILE` or `SYSLOG`. |
| `file_directory` | `"logs/"` | `FILE`: the folder for the rotating log files. |
| `file_max_size_bytes` | `5242880` (5 MiB) | `FILE`: rotate after this many bytes. |
| `file_max_log_history` | `10` | `FILE`: how many rotated files to keep. |

Plugins' logs (their `LogEvent`s, stdout and stderr) go to this log too, tagged with their scene and node, and to each node's log book in the web UI.

## Stores

Where data lives is set per feature through named stores. A store called `sqlite` (SQLite files, in the working directory) always exists; `[stores.<name>]` defines more, or replaces it. The features that use stores name one: the main database (`[db.main] store`) and node queues (`[director] queue_store` and the stores per kind of queue, `spill_queue_store`, `durable_queue_store`, `cool_queue_store`, which scenes' `defaults` and nodes' `runtime.queue` can set too: see [`[director]`](#director)). Several features can share a store: each keeps its own tables (in Postgres, its own schema; in MySQL / MariaDB, its own database).

`backend = "sqlite"`:

| Key | Default | What it does |
|---|---|---|
| `dir` | none | The base folder for the store's files: relative file settings of the features using it (`[db.main] filename`, `[director] spool_dir`) resolve against it. None: as written (the working directory). |

`backend = "postgres"` (builds with the `postgres` feature, part of the default `full` build; elsewhere such a store is refused where it's used). Postgres 12 or newer:

| Key | Default | What it does |
|---|---|---|
| `url` | required | Where to connect: a URL (`postgres://user@host:5432/database`) or libpq's `key=value` form. A password may be in it, or below. |
| `password` | none | The password, unless the URL has it. A secret: the web UI never shows it. |
| `password_file` | none | A file holding the password (trailing whitespace ignored). |
| `tls` | `"verify_full"` | `verify_full`: TLS, with the server's certificate checked against `ca` (or the public roots) and its name. `disable`: plain TCP (a socket on this machine, or a trusted network). |
| `ca` | none | CA certificates (PEM) the server's certificate must chain to. |
| `client_cert`, `client_key` | none | A client certificate (PEM chain) and its key, for servers that ask. |
| `direct_url` | none | Set it when `url` goes through a pooler (PgBouncer in transaction mode): the Postgres server itself, for the few things that need a session of their own (migrations). Same credentials and TLS settings. See [poolers](cluster-deploying.md#poolers). |
| `max_connections` | `20` | The most connections this server opens to the store, shared by every feature using it (the main DB, the queues, …); at least 2. |
| `connect_timeout_ms` | `10000` | How long to wait for a connection to open. |

`backend = "mysql"` (builds with the `mysql` feature, part of the default `full` build; elsewhere such a store is refused where it's used). MySQL 8.0 or newer, or MariaDB 10.6 or newer:

| Key | Default | What it does |
|---|---|---|
| `url` | required | Where to connect: `mysql://user@host:3306`. A database in the URL is ignored: each feature works in its own (below). A password may be in it, or below. |
| `password` | none | The password, unless the URL has it. A secret: the web UI never shows it. |
| `password_file` | none | A file holding the password (trailing whitespace ignored). |
| `tls` | `"verify_full"` | `verify_full`: TLS, with the server's certificate checked against `ca` (or the public roots) and its name. `disable`: plain TCP. |
| `ca` | none | CA certificates (PEM) the server's certificate must chain to. |
| `client_cert`, `client_key` | none | A client certificate (PEM chain) and its key, for servers that ask. |
| `direct_url` | none | Set it when `url` goes through a pooler (ProxySQL): the server itself, for the few things that need a session of their own (migrations, named locks). Same credentials and TLS settings. See [poolers](cluster-deploying.md#poolers). |
| `max_connections` | `20` | The most connections this server opens to the store, shared by every feature using it (the main DB, the queues, …); at least 2. |
| `connect_timeout_ms` | `10000` | How long to wait for a connection to open. |

`backend = "nats"` (builds with the `nats` feature, part of the `single` build and up): a NATS server with JetStream (2.10 or newer). It holds durable queues and cool scenes' shared queues, never spill queues or a database:

| Key | Default | What it does |
|---|---|---|
| `url` | required | Where to connect: `nats://host:4222` (`tls://` for TLS from the start); several separated by commas. |
| `credentials_file` | none | A credentials file (`.creds`: a user JWT and its NKey seed). |
| `token`, `token_file` | none | A token, or a file holding it. A secret. |
| `user`, `password`, `password_file` | none | A user name and its password. A secret. |
| `tls` | `"verify_full"` | `verify_full`: TLS required, the server's certificate checked against `ca` (or the public roots) and its name. `disable`: plain TCP. |
| `ca`, `client_cert`, `client_key` | none | As for Postgres. |
| `stream_prefix` | `"flwrs"` | The start of every stream's name the store makes (a stream per node queue, dropped with it). |
| `replicas` | `1` | Copies of each stream the JetStream cluster keeps (1, 3 or 5). |
| `connect_timeout_ms` | `10000` | How long to wait for the connection to open. |

`backend = "kafka"` (builds with the `kafka` feature, part of the `single` build and up): Kafka 3.0 or newer (KRaft or ZooKeeper; cool scenes' shared delivery uses share groups on 4.2 and newer). Like NATS, durable and shared queues only:

| Key | Default | What it does |
|---|---|---|
| `bootstrap` | required | Brokers to start from (`["kafka-0:9092", …]`). |
| `tls` | `"verify_full"` | `verify_full`: TLS, the brokers' certificates checked against `ca` (or the public roots) and their names. `disable`: plain TCP. |
| `ca`, `client_cert`, `client_key` | none | As for Postgres. |
| `sasl` | none | `{ mechanism = "plain" \| "scram_sha256" \| "scram_sha512", username, password \| password_file }`. The password is a secret. |
| `topic_prefix` | `"flwrs"` | The start of every topic's name the store makes (a topic per node queue, dropped with it). |
| `partitions` | `16` | Partitions of a cool node's topic with shared delivery. On brokers without share groups the replicas split them, so it's also the most replicas that take part. |
| `replication_factor` | the brokers' default | Copies of each partition. |
| `connect_timeout_ms` | `10000` | How long to wait for a connection to open. |

The user needs the right to create and delete topics, write to them transactionally (a durable queue's transactional id is its topic's name: a new owner fences out the old one), delete records, and, for share groups, alter a group's configuration (each topic's group, `flwrs-<topic>`, starts from its earliest record).

**Event size:** a broker takes messages up to its limit: NATS' `max_payload` (1 MiB by default), Kafka's `max.message.bytes` of the topic (the broker's `message.max.bytes`, about 1 MiB, unless set). An event larger than that for a queue in a broker store is dropped when it's queued (counted as oversized, an error catch's `dropped`, its producer told for good), so it never fails the write of the events queued with it. The limit is read once the store is connected; when it's below `[hub] max_event_bytes`, the server log says so once per store. Raise the broker's limit, or lower `[hub] max_event_bytes` or the nodes' `runtime.queue.max_event_bytes` to match, or let such events travel as blobs (`[blobs] fallback`, or a scene's `defaults.blob_fallback`): an event over its queue's limit (the node's, the hub's or the store's, whichever is smallest) is then kept in the blob store and queued as a reference.

A broker store keeps its bookkeeping in the **queue ledger**, a few tables beside the cluster database in cluster mode, else beside the main database: the queues it made, scenes' fences (so a former owner's writes are refused, as in a database store), acknowledgements that came out of order (Kafka: a queue's committed offset follows its oldest event not acknowledged, and what's behind it is deleted), and broadcast readers' places.

A MySQL database plays the part of a Postgres schema: each feature keeps its tables in a database of its own (`[db.main] schema`, `[director] queue_schema`), created when missing (`utf8mb4`, binary collation), so the user needs the right to create databases, or one made for it. MySQL's DDL isn't transactional: a main DB migration that fails halfway can leave part of its changes behind (each script is undone by its `down` script where it can be).

Writers take turns per schema in every backend (SQLite's single writer; a transaction-scoped advisory lock in Postgres; a locked row in MySQL), so servers can share a Postgres or MySQL server as long as each has its own schemas or databases.

## `[db.main]`

The main database: scenes, nodes, edges, drafts, the plugin registry. Its migrations run at start-up.

| Key | Default | What it does |
|---|---|---|
| `store` | `"sqlite"` | The store holding it. |
| `filename` | `"main.db"` | SQLite stores: the file (relative to the store's `dir`); parent folders are created. |
| `schema` | `"flwrs_main"` | Postgres stores: the schema holding its tables; MySQL / MariaDB stores: the database (created if missing). |

## `[cluster]`

Cluster mode: several servers sharing a Postgres or MySQL / MariaDB server (the backbone). Builds with the `cluster` feature only (the `cluster` and default `full` flavours); a build without it refuses to start with cluster mode on. See [Clusters](cluster.md) for what it does so far. In cluster mode the web UI's server page shows the config but doesn't edit it, whatever `[http] config_edit` says: in a cluster, configs come from where it's deployed from (and are usually read-only there).

| Key | Default | What it does |
|---|---|---|
| `enabled` | `false` | Cluster mode. Every store the server uses must then be one every instance shares: the start is refused while `[db.main]`, `[db.cluster]` or a `[director]` queue store setting (`queue_store`, `spill_queue_store`, `durable_queue_store`, `cool_queue_store`) names a SQLite store, or a database names a message broker; SQLite stores can't hold node queues. |
| `instance_id` | none | This instance's id, unique in the cluster: letters, digits, `.`, `_` and `-`, at most 128 characters. `FLWRS_INSTANCE_ID` overrides it (e.g. set from a pod's name). Required in cluster mode; there's no default, since host names aren't reliably unique in containers. An instance whose id another live instance holds waits (not ready) until that one stops, and says so in its log and the cluster's issues. |
| `secret` | none | The secret instances sign their messages to each other with: 16 bytes or more, the same on every instance. Prefer `secret_file` or `FLWRS_CLUSTER_SECRET`. Required in cluster mode. |
| `secret_file` | none | A file holding the secret (surrounding whitespace ignored). |
| `labels` | `{}` | This instance's labels, `name = "value"` (names: letters, digits, `.`, `_`, `-`, `/`; values: letters, digits, `.`, `_`, `-`; at most 63 characters each). Listed with the instance; scenes' `placement` groups require or prefer them ([placement rules](cluster-placement.md#placement-rules)). |
| `labels_file` | none | A file of more labels, `name="value"` lines (the form Kubernetes' downward API writes a pod's labels or annotations in), over `labels` and under `FLWRS_LABELS`. Read at start and every 5 s after: a change goes out with the instance's capabilities, so its scenes are placed by its new labels. Lines that aren't valid labels (e.g. long annotation values) are skipped with a warning; a missing file adds nothing. |
| `taints` | `[]` | What this instance takes only from scenes that tolerate it: `[{ key = "gpu", value = "a100", effect = "no_schedule" }]` (`value` optional; `effect` `no_schedule`: only tolerating scenes are placed here, those already here stay; `no_execute`: also moves scenes off that don't tolerate it; `prefer_no_schedule`: taken last). Keys and values as labels'; one taint per key and effect, at most 32. The start value: taints set through the API (`PUT /api/cluster/instances/by-id/{id}/taints`) replace it until dropped ([placement rules](cluster-placement.md#placement-rules)). |
| `lease_ttl` | `"15s"` | How long a lease lasts without a renewal, on the database's clock (at least `3s`): roughly how long a dead instance's work waits to be taken over. Each instance takes its leases as gone a little earlier (a fifth of this, at most 2 s), so it stops before another can start. Also how long one of the server's database sessions may sit idle inside a transaction before the database ends it. |
| `lease_renew_every` | `"5s"` | How often leases are renewed and the heartbeat written; at most a third of `lease_ttl`. |
| `check_every` | `"5s"` | How often the cluster's change counter is read, as a backup for change notices that got lost. |
| `drain_timeout` | `"60s"` | At a graceful stop, how long the instance waits for its scenes to stop (each handed to its next instance as it stops) before it leaves anyway, which frees the rest (at least `1s`). Also how long a drain-move waits for a leaving scene's memory and spill queues to empty, unless the scene sets its own `defaults.drain_timeout` ([cluster docs](cluster.md)). |
| `assigner` | `"allow"` | Whether this instance may be the assigner, the one that decides where scenes run ([the assigner](cluster-how-it-works.md#how-instances-work-together)): `allow`; `avoid`: only while no other active instance allows it; `never` (a cluster of only such instances places nothing). |
| `assigner_reserve` | `0.0` | The least share of this instance (0 to 1) that counts as used by the assigner's work while it has that role, so fewer scenes are placed here; the work's measured CPU time counts anyway ([load](cluster-placement.md#load-and-capacity)). |

### `[cluster.internal]`

The channel instances notify each other on: a signed UDP datagram to every member when something changed (a join, a leave, a lease changing hands), so the others re-read the cluster database at once rather than at their next check. Losing notices only delays things until then. On the same port over TCP, instances pass remote plugins' connections through to each other ([remote plugins](cluster-deploying.md#remote-plugins)), encrypted with keys derived from the cluster secret.

| Key | Default | What it does |
|---|---|---|
| `host` | `"0.0.0.0"` | The address to listen on. |
| `port` | `7402` | The port to listen on, UDP and TCP (0: a free one). Open both between instances. |
| `advertise` | none (the `host`, when it's a specific address) | The host the other instances reach this one at (an address or a name; also used for the API and hub addresses the instance lists). `FLWRS_CLUSTER_ADVERTISE` overrides it. Required when `host` is a wildcard. |

### `[cluster.remote_plugins]`

Remote plugins may connect to any instance. One whose node runs on another instance is sent there, if the plugin follows redirects (the `REDIRECT` capability, [protocol section 21](protocol.md#21-redirects-capability-redirect); the Rust SDK's plugins do) and that instance takes them; otherwise its connection is passed through to that instance over `[cluster.internal]`. These keys are about this instance as a redirect's target.

| Key | Default | What it does |
|---|---|---|
| `redirect` | `true` | Plugins may be redirected to this instance's hub. Turn it off (its nodes' plugins are then passed through to it) where plugins can't reach this instance on its own: several instances behind one address (a Kubernetes ingress or service, a load balancer) where a new connection may land on any of them. Set it the same in every instance's config to decide for the whole cluster. |
| `host` | the advertised host (`[cluster.internal] advertise`) | The host plugins reach this instance's hub at, when it isn't the one the other instances use (a public name, an address outside a NAT). |
| `port` | `[hub] port` | The port plugins reach the hub's plain listener at, when it isn't the hub's own (a NAT, a node port). |
| `tls_port` | `[hub.tls] port` | The same for the TLS listener. |

### `[cluster.capacity]`

What this instance may use: the scale its load is measured against when scenes are placed ([load and capacity](cluster-placement.md#load-and-capacity)). Every key is optional; what isn't set is found out, from the first source that knows it:

1. the orchestrator's requests and limits, passed as env variables: `FLWRS_CPU_REQUEST_MILLICORES`, `FLWRS_CPU_LIMIT_MILLICORES`, `FLWRS_MEMORY_REQUEST_BYTES`, `FLWRS_MEMORY_LIMIT_BYTES` (the Kubernetes example fills them from the downward API);
2. cgroup quotas on Linux (v2 `cpu.max` / `memory.max`, v1 `cpu.cfs_quota_us` / `memory.limit_in_bytes`; the tightest of the process' cgroup and its parents): limits, as Docker, Podman, systemd's `CPUQuota` / `MemoryMax` and Kubernetes set them;
3. the machine: the CPUs this process may run on, and its memory.

The instance logs what it found, and where each figure came from, at start-up.

| Key | Default | What it does |
|---|---|---|
| `basis` | `"request"` | Which figure counts where both a request and a limit are known: `request` (what the instance is guaranteed) or `limit` (what it may burst to). Where only one is known, that one. Memory is never taken above a known limit. |
| `cores` | found out | Cores this instance may use (fractions allowed). |
| `memory_bytes` | found out | Memory this instance may use, in bytes. |
| `events_per_core` | `20000` | Events per second the instance can route, per core. |
| `bytes_per_core` | `52428800` (50 MiB) | Event bytes per second the instance can route, per core. |
| `events_per_second` | `events_per_core` × cores | The events per second it can route, set outright. |
| `bytes_per_second` | `bytes_per_core` × cores | The event bytes per second it can route, set outright. |
| `max_scenes` | none | How many scenes count as a full instance. A measure for placing and rebalancing, as the figures above: an instance goes past it when no other that fits has room. |
| `max_nodes` | none | The same for the nodes of its scenes, added up. |

### `[cluster.rebalance]`

Moving scenes between instances as their loads drift apart ([rebalancing](cluster-placement.md#rebalancing)). The assigner reads it from its own config, so set it the same on every instance. Every key is optional.

| Key | Default | What it does |
|---|---|---|
| `mode` | `"auto"` | `auto`: moves are made; `suggest`: they're only listed (`GET /api/cluster/rebalance`); `off`: nothing is worked out. An operator's "rebalance now" (`POST /api/cluster/rebalance`) works in all three. |
| `threshold` | `0.2` | How far apart (their largest shares of their capacity, 0.2 = 20 points) the most and least loaded live instances may be before a move is worked out; above 0, at most 10. |
| `sustain` | `"2m"` | How long the gap must last before a move is made. |
| `cooldown` | `"30m"` | A scene placed, moved or put back this recently isn't moved. |
| `max_moves` | `1` | Moves at most per round (1–100). |

### `[cluster.autoscale]`

How cool scenes' nodes whose `replicas.max` is above their `min` scale ([autoscaling](hot-and-cool-scenes.md#autoscaling)). The assigner reads it from its own config, so set it the same on every instance. Every key is optional.

| Key | Default | What it does |
|---|---|---|
| `target_backlog` | `100` | Events waiting in a node's shared queue per replica that it aims at, for nodes and scenes that don't set `replicas.target_backlog`; at least 1. |
| `scale_down_after` | `"5m"` | How long a node's backlog must stay low enough for one replica fewer before it loses one, and again before each next one; at least `1s`. |

### `[cluster.files]`

Where every instance keeps and finds the files uploaded to nodes and, unless `share_packages = false`, the plugin packages (required in cluster mode; [how it works](cluster-how-it-works.md#how-a-cluster-is-laid-out)). A location as the file plugins take it, by `type`, plus a few keys of the server's own. Locked against editing from the web UI, as the rest of `[cluster]`.

| Key | Default | What it does |
|---|---|---|
| `type` | required | `local` (a folder every instance mounts: NFS, a cloud file share), `s3` (AWS and S3-compatible stores), `gcs`, `azure`. |
| `root` | | `local`: the folder (relative to the server's working folder). `follow_links` (false): follow symlinks out of it. |
| `bucket`, `prefix`, `provider`, `region`, `endpoint`, `account_id`, `path_style`, `auth`, `access_key_id`, `conditional_writes` | | `s3`: as the file plugins' S3 location (`provider` aws / r2 / b2 / wasabi / spaces / minio / custom fills in the rest). `auth`: `key` (`access_key_id` and the secret) or `identity` ([the machine's IAM role](cluster-deploying.md#the-file-store-without-a-key)); unset: the key if there is one, else what the environment or the machine has. `region` on AWS: `AWS_REGION` unless set, else `us-east-1`. |
| `bucket`, `prefix`, `endpoint` | | `gcs`: as the file plugins' GCS location. |
| `account`, `container`, `prefix`, `endpoint`, `auth`, … | | `azure`: as the file plugins' Azure location. |
| `secret` / `secret_file` | none | S3's secret access key, Azure's account key, SAS token or client secret (`secret_file`: read from a file, trimmed). One or the other. |
| `credentials_file` | none | `gcs`: a service account's JSON key (none: the machine's identity). |
| `ca` | none | A PEM file of CAs to trust besides the system's (a private S3 endpoint). |
| `grace` | `"1h"` | How long a shared file or package version no row names is kept before it's deleted (at least `60s`). |
| `share_packages` | `true` | Plugin packages are installed into this location, and each instance fetches what it needs ([how](cluster-how-it-works.md#shared-plugin-packages)). `false`: each instance keeps its own installs in `[plugins] dir`, and you install every package on every instance yourself (e.g. the same `[plugins] install_dir` everywhere). Packages already in the location stay there either way. |
| `max_upload_cache_bytes` | `10737418240` (10 GiB) | The most disk this instance's copies of uploaded files take (in `[director] files_dir`): copies of files no node has any more go, then the least recently used beyond the limit; never a file a running scene uses or one used in the last ten minutes. `0`: no limit. |
| `max_package_cache_bytes` | `10737418240` (10 GiB) | The most disk this instance's copies of shared packages take (in `<[plugins] dir>/.shared`): beyond it the least recently used go, never one a running node or a configurator uses. `0`: no limit. |

The location must answer at start-up (within 15 s), or the start is refused.

## `[db.cluster]`

Cluster mode's own database (only opened in cluster mode, so a single server never gets its tables): the instances, the leases, the change counter and its log (which the main database's write transactions write too), the issues instances report, the cluster's assignments. Its migrations run at start-up, one instance at a time. Locked against editing from the web UI.

| Key | Default | What it does |
|---|---|---|
| `store` | `[db.main]`'s | The store holding it: `[db.main]`'s (a Postgres or MySQL / MariaDB store). Another store is refused at start-up: the main database's transactions write the change log here. |
| `schema` | `"flwrs_cluster"` | Postgres stores: the schema holding its tables; MySQL / MariaDB stores: the database (created if missing). |

## `[hub]`

Where plugins connect. The hub binds its port at start-up, before any plugin is launched, so local plugins are told the actual port.

| Key | Default | What it does |
|---|---|---|
| `host` | `"127.0.0.1"` | The address the plain listener binds. Loopback suits local plugins; set a reachable address (or `0.0.0.0`) for remote plugins over plain TCP (better: `[hub.tls]`). |
| `port` | `0` | `0` picks a free port, fine for local plugins. Remote plugins need a fixed one. |
| `max_event_bytes` | `16777216` (16 MiB) | The largest data event a plugin may send (its encoded payload). Larger ones are refused with a NACK and the connection goes on. Nodes can lower it (`runtime.queue.max_event_bytes`). |
| `max_live_feed_bytes` | `4194304` (4 MiB) | The largest live feed frame (a stats sample, a preview image) the hub keeps; larger ones are dropped, the connection and its data go on. A node's lower event limit applies too. |
| `max_inflight_bytes` | `536870912` (512 MiB) | The budget for event bytes waiting in node queues, across every scene. When it's used up, `block` producers wait and `drop_*` queues drop. An event larger than this can never be queued. |
| `handshake_timeout_ms` | `10000` | How long a new connection may take to send its `Initialize`. |
| `max_handshake_bytes` | `1048576` (1 MiB) | The largest `Initialize` accepted from a connection not authenticated yet. |
| `max_pending_connections` | `256` | Connections still in their handshake, both listeners together; more are closed as soon as they're accepted. Each node has at most one connection past the handshake, so this bounds the total too. `0` = no limit. |
| `max_pending_per_ip` | `8` | The same per source address, so one address can't take every slot. Loopback isn't counted (every local plugin connects from it). `0` = no limit. |
| `heartbeat_interval_ms` | `10000` | The hub pings every connection this often (announced to the plugin); a connection silent for three intervals is closed. `0` = no heartbeats. |
| `credit_window` | `64` | For producers with `CREDITS`: events they may have sent that the hub hasn't finished routing. Larger: more throughput per producer, more memory per producer. A node can set its own (`runtime.credit_window`). |
| `credit_bytes` | `67108864` (64 MiB) | For producers with `CREDIT_BYTES` too: event bytes they may have sent that the hub hasn't finished routing; never below the event size limit, so any event can go. While `max_inflight_bytes` runs short, grants are held back from the producers holding more than an even share of it. A node can set its own (`runtime.credit_bytes`). |
| `max_unacked` | `1024` | The most a consumer may ask to have in flight unacknowledged (`max_unacked` in its `Initialize`). |
| `default_max_unacked` | `64` | The window for a consumer that asks for `0` (no preference). |
| `max_unacked_bytes` | `0` | The most event bytes a consumer may have in flight unacknowledged: its own `max_unacked_bytes` and its node's `runtime.max_unacked_bytes` are lowered to this. `0` = no bound (a consumer then has a byte window only if it or its node asks for one). |

A flood of connections that never authenticate is bounded by the pending limits; one from many addresses, or one that fills the OS accept backlog, needs a firewall or proxy in front of the hub.

## `[hub.tls]`

A second listener, with TLS, for remote plugins (builds with the `remote` feature, part of `edge` and `full`). Local plugins keep using the plain one. Present = on. Certificates are read at start-up.

| Key | Default | What it does |
|---|---|---|
| `host` | `"0.0.0.0"` | The address to listen on (remote plugins must reach it). |
| `port` | required | The port (remote plugins need a fixed one; `0` picks a free one, for tests). |
| `cert`, `key` | required | The hub's certificate chain and private key (PEM files). |
| `client_ca` | none | CA certificate(s) (PEM) that the client certificates of `mtls` nodes chain to (their name must then be the node's instance id). Without it, `mtls` nodes need a pinned certificate fingerprint. |

Remote token nodes may use the plain listener only when their `require_tls` is off.

## `[director]`

Runs the enabled scenes: their nodes, queues and routing.

| Key | Default | What it does |
|---|---|---|
| `max_hops` | `32` | An event is dropped once it has been handed over this many times, which stops runaway loops in scenes with cycles. Scenes can set their own (`max_hops`, 1–10 000). |
| `queue_store` | `"sqlite"` | The store node queues keep their events in (spill, durable and cool scenes' shared queues), unless a store for their kind is set (below). |
| `spill_queue_store` | none | The store of spill queues: a database or file store, never a message broker. Also where tunnel logs and plugins' state go unless they name a store. |
| `durable_queue_store` | none | The store of hot scenes' durable queues (and a single server's): a database, file or message broker store. |
| `cool_queue_store` | none | Cluster mode: the store of cool scenes' shared queues: a database or message broker store. |
| `spool_dir` | `"./scenes"` | File stores: where queue files go, `<spool_dir>/<scene-id>/<node-id>.<ulid>.db` (relative to the store's `dir`). Orphans (of deleted scenes and nodes) are removed when the director starts; durable queues' files stay until their node replays them. |
| `queue_schema` | `"flwrs_queues"` | Postgres stores: the schema holding the queues' tables; MySQL / MariaDB stores: the database (created if missing; lowercase letters, digits and `_`). |
| `queue_tables` | `"per_queue"` | Postgres and MySQL / MariaDB stores: `per_queue` gives each queue a table of its own, created and dropped with it (needs the right to create tables); `shared` keeps every queue's events in shared tables, `durable_events` and `spill_events` (and cool scenes' shared queues in `pull_events`), for a role without that right (an administrator can make them beforehand). In `per_queue`, a cool scene's node's shared queue is a table `pull_<id>`, listed in `pull_queues`. |
| `tunnel_store` | `[director] spill_queue_store`'s, else `queue_store`'s | The store tunnel logs go in (tunnel sinks with `transport.type = "log"`) unless the sink names one (`transport.store`). In cluster mode, not a SQLite store. |
| `tunnel_schema` | `"flwrs_tunnels"` | Postgres stores: the schema holding tunnel logs (a registry `tunnels`, and two tables per tunnel: its events and its readers' places); MySQL / MariaDB stores: the database. SQLite stores keep a file per tunnel under `<spool_dir>/tunnels/`. |
| `spill_default` | `false` | Spill to disk for nodes that don't say (`runtime.queue.spill.enabled`): a queue past its memory share goes on in its store instead of blocking or dropping. |
| `memory_soft_inflight_bytes` | `134217728` (128 MiB) | The memory soft limit across all spilling queues: past it, their new events go to their stores. |
| `spill_max_bytes` | `10737418240` (10 GiB) | The most all spill and durable queues keep in their stores together. |
| `spill_min_free_bytes` | `1073741824` (1 GiB) | File stores: never write when the spool's filesystem would have less free space than this. |
| `nodes_dir` | `"./nodes"` | Local nodes' folders, their working directories: `<nodes_dir>/<scene-id>/<node-id>/`. Kept until the node or its scene is deleted. |
| `files_dir` | `"./files"` | Files uploaded to nodes: `<files_dir>/<stem>_<sha256><.ext>`, stored once per name and content, removed once no node has them. |
| `plugin_threads` | none | Cores each local plugin may use, for nodes that don't say (`runtime.threads`) and plugins whose manifest sets no default (most of the plugins that come with flwrs ask for one). None or `0`: the plugins decide. Keeps cores free for other work on the machine. |
| `preflight_retry` | see below | How a scene waits out retryable pre-flight problems (state `WAITING`) before it starts or fails, whichever limit comes first: `max_attempts` (`10`), `max_wait` (`"5m"`), `initial_delay` (`"1s"`), `max_delay` (`"30s"`). Scenes can override each key in their `defaults`. |

Memory and spill queues lose their events when the server stops; durable queues (`runtime.queue.durable`, or a scene's `defaults.durable`) replay theirs.

A queue's store is picked by its kind: the setting for its kind at the node (`runtime.queue.spill_store`, `durable_store`, `cool_store`), the scene (`defaults.spill_queue_store`, `durable_queue_store`, `cool_queue_store`) and here, in that order; where none is set, the umbrella `queue_store` at the node (`runtime.queue.store`), the scene (`defaults.queue_store`) and here.

## `[scenes]`

| Key | Default | What it does |
|---|---|---|
| `max_upload_bytes` | `1073741824` (1 GiB) | The largest file uploaded to a node. |
| `max_import_bytes` | `1073741824` (1 GiB) | The largest scene import, and separately the most an imported archive may unpack to. |
| `max_import_entries` | `10000` | The most entries in an imported archive. |
| `stream_interval_ms` | `1000` | How often the live scene list and the overview (`GET /api/scenes/stream`, `/api/status/stream`) send the scenes' status. At least 100. |

## `[blobs]`

The blob store: events too large for where they go, and the files plugins hand along by reference in `BLOB_REF` fields ([protocol, section 25](protocol.md#25-blobs-capability-blob_ref)). In cluster mode blobs are kept in `[cluster.files]` (under `blobs/`), so every instance reads them; `dir` is then only a working folder.

| Key | Default | What it does |
|---|---|---|
| `dir` | `"./blobs"` | Where blobs are kept on a single server (relative to the server's working folder). |
| `fallback` | `false` | Scenes' default for `defaults.blob_fallback`: an event over its target queue's limit (the node's `runtime.queue.max_event_bytes`, `[hub] max_event_bytes` or its store's, whichever is smallest) is kept as a blob and queued as a reference, instead of being dropped as oversized; and producers may send events over their limit as blobs. Delivered to a plugin without `BLOB_REF`, such an event is dead-lettered. |
| `ttl` | `"1d"` | How long a blob is kept at most (the backstop: an event's blob goes once the event is delivered, dead-lettered or dropped from memory; events dropped from disk, by a purge or a deleted spill file, leave theirs to it). A tunnel log keeps its blob events' blobs this long, not as long as its `retention`: a source reading such an event after that dead-letters it. At least `1m`. |
| `url_ttl` | `"15m"` | How long a signed URL to a blob in an object store is good for (cluster mode). At least `1m`. |
| `max_blob_bytes` | `4294967296` (4 GiB) | The largest blob a plugin may create. |
| `max_fetch_bytes` | `67108864` (64 MiB) | The most the server reads of a blob itself: a blob event whose edge maps it, a `BLOB_REF` field a mapping turns into bytes. Larger ones fail their mapping. |

## `[plugins]`

The plugin registry. Installing a plugin installs code this server runs, so changes are off by default.

| Key | Default | What it does |
|---|---|---|
| `dir` | `"./plugins"` | Where packages are installed, `<dir>/<plugin-id>/<version>/`. Locked against editing from the web UI. |
| `allow_upload` | `false` | Turns on the upload, upgrade and delete endpoints for packages. Locked against editing from the web UI. Remote plugin definitions (which run nothing here) don't need it. |
| `admin_token` | none | If set, those endpoints also need `X-Flwrs-Admin-Token: <token>`, on top of `[http.auth]`; if not, they accept only loopback clients. A secret, locked against editing from the web UI. Prefer `admin_token_file` or `FLWRS_ADMIN_TOKEN`, so the token needn't sit in this file. |
| `admin_token_file` | none | A file holding the admin token (surrounding whitespace ignored), instead of `admin_token`. One that can't be read or is empty stops the start. Locked against editing from the web UI. |
| `max_upload_bytes` | `268435456` (256 MiB) | The largest package ZIP. |
| `max_unpacked_bytes` | `1073741824` (1 GiB) | The most a package may unpack to. |
| `max_entries` | `10000` | The most entries in a package. |
| `max_compression_ratio` | `200` | The highest compression ratio of a single large entry (a zip-bomb guard). |
| `configure_timeout_ms` | `30000` | How long a plugin's configurator may run. |
| `configure_max_response_bytes` | `1048576` (1 MiB) | The most a configurator's answer may hold. |
| `remote_configurator_urls` | `[]` | URL prefixes that remote nodes' configurator endpoints, and the files they return, may be at. A prefix matches itself and what follows it after a `/` or `?`. Empty: remote configurators are off. |
| `install_dir` | none | A folder of packages (ZIPs) installed at start-up: a plugin not installed yet is installed, one installed in an older version is upgraded, the rest are left alone. For bundles that ship the server with its plugins. |
| `state_store` | `[director] spill_queue_store`'s, else `queue_store`'s | The store that keeps the state of nodes set to keep it on the server ([plugin specification](plugin-spec.md#23-state)). In cluster mode, a Postgres or MySQL / MariaDB store (every instance shares it). |
| `state_dir` | `"./state"` | SQLite stores: the folder for the state files, one per node (`<state_dir>/<plugin id>/<node>.db`; relative to the store's `dir`). |
| `state_schema_prefix` | `"flwrs_state"` | Postgres and MySQL / MariaDB stores: each plugin type's nodes are in a schema (database) `<prefix>_<plugin id>` (names over 63 bytes shortened with a hash), each node in tables of its own (`n_<hash>_state`, `_outbox`, `_meta`, listed in its `nodes` table), so one node's load doesn't slow another's. |
| `state_max_keys` | `1000000` | The most keys a node may keep there. A commit that would go past it is refused; one that removes keys always goes through. |
| `state_max_bytes` | `1073741824` (1 GiB) | The most a node's keys and values may take there, likewise. |

## `[capabilities]`

What this server's machine offers, for plugin packages with targets (manifest version 3: the first target whose requirements the machine meets is the one that runs). The server detects the basics itself (OS, architecture, libc and its version, CPU features, cores); this section adds what it can't see, and the probes that find more. `GET /api/server/capabilities` shows the result, where each part came from and every probe's last run; `POST /api/server/capabilities/probe` runs the probes again.

| Key | Default | What it does |
|---|---|---|
| `labels` | `{}` | Labels this machine carries (`rack = "r1"`). In cluster mode the instance's labels are added (`[cluster] labels`, `labels_file`, `FLWRS_LABELS`). |
| `libraries` | `{}` | Libraries it has: name → version, or `"*"` for any. |
| `accelerators` | `{}` | Accelerators it has: name → version, or `"*"`. |
| `devices` | `[]` | Devices it has, each `{class, name, label?}` (`{class = "camera", name = "/dev/video0"}`). |
| `probes_dir` | none | A folder of probes, run at start and whenever probes run: each file is a program that prints what it finds as JSON. `.sh` files run through `sh` (not on Windows), `.ps1` files through PowerShell (Windows only), anything else as a program. Locked on the server page. |
| `allow_probe_upload` | `false` | Probes may be uploaded through the API (`PUT /api/probes/{name}`, `?os=` / `?arch=` to run them only there). They're kept in the main database, so every server sharing it runs them; that's code running on this server, so it's off by default and needs `[plugins] admin_token` (or a loopback client without one), as plugin uploads do. Deleting a probe needs only the token. Locked on the server page. |
| `probe_timeout` | `"10s"` | How long a probe may run before it's stopped (a failed run adds nothing). |
| `probe_every` | none | Run the probes again this often (at least `10s`), e.g. for devices that come and go. Without it they run at start, when plugins or uploaded probes change, and on request; a plugin's own probe may ask for its own interval. |
| `max_probe_bytes` | `1048576` | Largest uploaded probe. |

Besides the operator's folder and uploads, installed plugins may bring probes of their own (manifest `probes`): they run at install (before the package's target is picked) and whenever probes run. What's known first wins: the machine's own findings, then this section, then the probes (the folder's, plugins', uploads'); a later probe reporting another value for a known key is listed as a clash and ignored. Another server sharing the database picks up a new or deleted upload the next time its probes run.

A probe prints one JSON object on its standard output and exits 0:

```json
{"version": 1, "capabilities": {"libraries": {"gstreamer-1.0": "1.22.0"}, "accelerators": {"cuda": "12.4"}, "devices": [{"class": "camera", "name": "/dev/video0", "label": "USB camera"}], "labels": {"gpu": "yes"}}, "warnings": []}
```

It runs with a clean environment (`PATH` kept, `FLWRS_PROBE_FORMAT=1`) in an empty working folder; its output is capped at 1 MiB. How to write one, and two ready-made base probes (`sh` and PowerShell): [probes](probes.md).

## `[telemetry]`

The server's stats (per node: events, drops, queues, restarts, heartbeats, connections; hub-wide: memory and disk use) exported to a collector or to files, or read by Prometheus. Without an entry, nothing is exported; the status API and the web UI still show the current numbers.

### `[telemetry.otlp]`

To an OpenTelemetry collector over OTLP/HTTP with protobuf (builds with the `otel` feature). Present = on. Unset keys fall back to the standard `OTEL_*` environment variables (the metrics-specific one, then the generic one), then to the defaults.

| Key | Default | What it does |
|---|---|---|
| `endpoint` | `"http://localhost:4318/v1/metrics"` | The full URL of the metrics endpoint. |
| `headers` | `{}` | Extra HTTP headers, e.g. `authorization`. Values aren't logged. |
| `header_files` | `{}` | Headers whose values are in files, for secrets: `{ authorization = "/run/secrets/otlp" }` (the file holds the whole value, e.g. `Bearer …`). Read at start, whitespace around it ignored. One that can't be read is left out, with a warning in the log. |
| `interval_ms` | `60000` | How often to export. |
| `timeout_ms` | `10000` | How long an export may take. |
| `temporality` | `"cumulative"` | `cumulative` (totals since the start: Prometheus-style back-ends) or `delta` (change since the last export: Datadog- or Dynatrace-style ones). |
| `service_name` | `"flwrs"` | `service.name`. |
| `service_instance_id` | a new id per start | `service.instance.id`, identifying this server. |
| `resource` | `{}` | Extra resource attributes, e.g. `deployment.environment = "edge"`. |

Failures are logged (at most a WARN a minute), `Retry-After` is honoured, and a last export goes out at shutdown.

### `[telemetry.traces]`

Distributed tracing: what happened to single events, as OpenTelemetry spans sent to a collector over OTLP/HTTP with protobuf (builds with the `otel` feature). Present = on; without the section nothing is traced, and a caller's trace isn't taken over either. Plugins need no settings for it: those that report their own steps send them to the server, which exports them with its own.

| Key | Default | What it does |
|---|---|---|
| `endpoint` | `[telemetry.otlp] endpoint` with `/v1/traces` for `/v1/metrics`, else `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` / `OTEL_EXPORTER_OTLP_ENDPOINT`, else `"http://localhost:4318/v1/traces"` | The full URL of the traces endpoint. |
| `header_files` | `{}` | Headers whose values are in files, as `[telemetry.otlp]`'s, which are sent too when the endpoint is taken from it. |
| `headers` | `{}` | Extra HTTP headers, over `OTEL_EXPORTER_OTLP_HEADERS` / `…_TRACES_HEADERS`. `[telemetry.otlp]`'s are sent too when the endpoint is taken from it. Values aren't logged. |
| `timeout_ms` | `OTEL_EXPORTER_OTLP_TRACES_TIMEOUT` / `…_TIMEOUT`, else `10000` | How long an export may take. |
| `sample_rate` | `OTEL_TRACES_SAMPLER` (`always_on`, `always_off`, `traceidratio` with `OTEL_TRACES_SAMPLER_ARG`), else `0.01` | The share of traces recorded, 0 to 1. A scene's `defaults.trace_sample_rate` replaces it for traces starting in that scene. |
| `continue_traces` | `true` | An event that came to its source with a W3C `traceparent` goes on with the caller's trace, and is recorded if the caller records it (its sampled flag), whatever the rate. A scene with rate 0 records none of them. |

**What's recorded.** An event's `trace_id` (a ULID, 128 bits) is the W3C trace id, written in hexadecimal there. Each trace has:

- `<node name> emit`, for the node whose event started the trace: until the event was routed to every target (and stored, for durable queues);
- `<node name> process`, for each node the event went to: from being handed to its queue to the node being done with it. It ends as an error when the event was given up on or evicted. Under it:
  - `store`: written to the queue's store (durable, spilled and shared queues); `store blob`: turned into a blob, for being too large;
  - `queue`: the wait for the plugin, one for each time it was queued;
  - `deliver`: from being sent to the plugin to its answer, one per attempt, an error when it was refused or the connection was lost;
- `<node name> map` / `<node name> drop`: an edge's mapping (`filtered` when it let the event go nowhere, an error when it failed), or an event dropped on its way to a target; `read blob`, `copy blob`: a blob read for a mapping, or copied for a second target; `forward`: handed to another instance of a cluster; `append`: written to a tunnel's log;
- the plugins' own spans, `<node name> <step>`: `handle` under each `deliver` (the plugin's work on the event), and in it the plugin's key steps.

flwrs' own plugins report, beside `handle` (and a transform's `send outputs`):

| Plugins | Spans |
|---|---|
| HTTP source | the request, `POST /devices/{id}`, until it's answered |
| MQTT, Kafka, NATS, WebSocket and serial sources | `receive`, until the event is confirmed |
| File source, SQL source, change streams, vision source | `read`, `query`, `change`, `frame` (with each model's time) |
| HTTP, MQTT, Kafka, NATS, WebSocket and push sinks, NATS request | the request or message sent |
| SQL plugins | `query`, `execute`, `write batch` |
| Script transform, accumulator and its presets | `run script`, `state commit`; `timer` for outputs no input leads to |
| Key-value store, codec, file sink, file operations, serial sink and transform, debug sink | `apply`; `decode`, `encode`, `schema registry`; `write`, `append`, `spool`; each step by its name; `exchange`; `append` |
| Any plugin with state on the server or in a database, or with blobs | `state get`, `state scan`, `state commit`, `state outbox`; `read blob`, `write blob` |

Spans carry `scene.id`, `node.id` and `plugin.id`, the server's also `event.id`, `event.size`, `event.attempts` and `event.hops`, and the plugins' what the step was about (a host, a table, a topic, a status code), never payloads, credentials or URLs' paths. Whether a trace is recorded is decided once, where it starts, and goes along with its events: through tunnels, and to other instances of a cluster. A transform's output with no input (a timer's) starts a trace of its own.

**Who takes a caller's `traceparent` over:** the HTTP source (the request's header), the WebSocket source (the upgrade request's: all of a connection's messages share that trace), the MQTT source (an MQTT 5 user property), the Kafka and NATS sources (a header).

**Who sends it on,** for events of recorded traces: the HTTP sink (a header), the MQTT sink (an MQTT 5 user property; 3.1.1 has no place for it), the Kafka sink, the NATS sink and NATS request (a header; the NATS sink not for key-value entries), the WebSocket sink (in the JSON, at its `traceparent_path` setting; off by default), and the push sinks in their JSON envelope (`traceparent`). A `traceparent` the event itself carries is replaced when it's of the same trace, and kept when it's of another.

**What it costs.** Spans never hold up events: they wait in a bounded queue, and are dropped (with a WARN) when the collector can't keep up. An event whose trace isn't recorded costs a few bytes in its header. A recorded one makes about five spans per node, and a few more in the plugin, so keep the rate low where events are many. In a cluster, a hop between instances is timed by both their clocks, so keep them in step (NTP), or spans may seem to start before the one that caused them.

### `[telemetry.prometheus]`

`GET /metrics` on the server's HTTP port, for Prometheus and everything that reads its format (OpenMetrics for clients that accept it, else the text format). Present = on; every build has it. Counters end in `_total`, units are part of the name (`flwrs_node_queue_size_bytes`), and the labels are `scene_id`, `node_id`, `plugin_id` and `plugin_version`. In a cluster every instance reports its own figures: scrape each of them, not a load balancer in front.

Whoever may use the API may read the metrics too ([`[http.auth]`](#httpauth): the secret key, or loopback clients without one). Better give Prometheus a token of its own:

| Key | Default | What it does |
|---|---|---|
| `token` | none | A bearer token (16 bytes or more) that opens `/metrics` and nothing else. |
| `token_file` | none | A file holding the token, instead of `token`. |
| `public` | `false` | Anyone who reaches the port may read the metrics (ids and figures, no names or payloads). Not together with a token. |

With a wrong setting here (say, a missing `token_file`), the server logs an error and answers only the API's clients.

```yaml
# prometheus.yml
scrape_configs:
  - job_name: flwrs
    authorization: { credentials_file: /etc/prometheus/flwrs-token }
    static_configs:
      - targets: ["flwrs.example.com:8080"]
```

### `[[telemetry.file]]`

To local files (builds with the `telemetry-file` feature), one entry per format. Two entries with the same `dir` and `format` are refused.

| Key | Default | What it does |
|---|---|---|
| `format` | required | `sqlite` (`.db`), `influx` (InfluxDB line protocol, `.lp`), `openmetrics` (`.om`, written when a partition closes) or `otlp-json` (OTLP JSON Lines, `.jsonl`; needs `otel` too). |
| `dir` | `"./telemetry"` | The folder for the files; created if missing. |
| `interval_ms` | `10000` | How often stats are collected. |
| `flush_interval_ms` | `60000` | How often collected stats are written (fewer, bigger writes wear flash storage less). A crash loses at most this much. |
| `partition` | `"1d"` | The length of one file, aligned to UTC; at least a minute, in whole minutes. |
| `max_files` | `30` | Files kept, the current one included; the oldest go first. `0` = no limit. |
| `max_bytes` | `1073741824` (1 GiB) | The oldest closed files are deleted while this entry's files take more. `0` = no limit. |
| `max_age` | none | Files whose partition ended longer ago than this are deleted. |
| `compress` | `true` | gzip closed partitions of the text formats (not SQLite). |

## Environment variables

| Variable | What it does |
|---|---|
| `FLWRS_SECRET_KEY` | The API's key, when neither `[http.auth] secret_key` nor `secret_key_file` is set. |
| `FLWRS_ADMIN_TOKEN` | The token plugin changes need, when neither `[plugins] admin_token` nor `admin_token_file` is set. |
| `FLWRS_INSTANCE_ID` | This instance's id in cluster mode, over `[cluster] instance_id` (empty = unset). |
| `FLWRS_CLUSTER_SECRET` | The cluster secret, when neither `[cluster] secret` nor `secret_file` is set. |
| `FLWRS_CLUSTER_ADVERTISE` | The host other instances reach this one at, over `[cluster.internal] advertise`. |
| `FLWRS_LABELS` | More labels for this instance, `name=value,…`, over `[cluster] labels` and `labels_file`'s (an invalid one stops the start). |
| `OTEL_EXPORTER_OTLP_*`, `OTEL_METRIC_EXPORT_INTERVAL`, `OTEL_RESOURCE_ATTRIBUTES`, `OTEL_SERVICE_NAME` | `[telemetry.otlp]` keys left unset (only when the section is present). |
| `OTEL_EXPORTER_OTLP_TRACES_*`, `OTEL_TRACES_SAMPLER`, `OTEL_TRACES_SAMPLER_ARG` | `[telemetry.traces]` keys left unset (only when the section is present; it also takes the generic `OTEL_EXPORTER_OTLP_*` ones). |
| `HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY` | Proxies for the server's outgoing HTTP (OTLP export, remote configurators). The OS proxy settings aren't read. |

Local plugins get the server's environment, except `FLWRS_SECRET_KEY`, `FLWRS_ADMIN_TOKEN` and `FLWRS_CLUSTER_SECRET`.

Each scene and node has settings of its own on top of these: a scene's hop limit and `defaults` (queue kind, store, remote auth, pre-flight retries, the share of traces recorded), and a node's `runtime` (queue, delivery, timings, threads). They're set through the API and the web UI, not this file.

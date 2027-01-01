# Clusters

A flwrs cluster is several servers (instances) working as one, on a shared
database server: Postgres, or MySQL / MariaDB. It's for data centres: more
capacity than one machine, and scenes that keep running when an instance
goes away. A single server (the default) needs none of it.

Scenes are spread over the instances and move when one dies, stops or is
drained. Any instance answers the API for the whole cluster, and instances
of different versions run side by side during an upgrade.

This page is how to turn it on. The rest:

| | |
|---|---|
| [Hot and cool scenes](hot-and-cool-scenes.md) | The ways a scene can run in a cluster, and which one to use |
| [Where scenes run](cluster-placement.md) | Placement rules, load, rebalancing, moving a scene by hand, tunnels between instances |
| [Failover and moves](cluster-failover.md) | How long a scene is down, what a move keeps and loses |
| [Deploying a cluster](cluster-deploying.md) | Kubernetes, systemd, cloud roles, the database server, poolers, remote plugins, sizing |
| [Operating a cluster](cluster-operations.md) | Watching it, draining, upgrades, which instance answers what |
| [How a cluster works](cluster-how-it-works.md) | What's kept where, leases, the assigner, how changes spread |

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
  [how a cluster is laid out](cluster-how-it-works.md#how-a-cluster-is-laid-out).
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
- **A load balancer** in front of the API uses the instances'
  [health probes](operations.md#health-probes).
- Telemetry files (`[[telemetry.file]]`, the SQLite format included) stay
  allowed: each instance writes its own, on its own disk; they aren't
  state the cluster shares.

Every key: [configuration](configuration.md#cluster).

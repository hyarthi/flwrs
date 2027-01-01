# Deploying a cluster

How to run a [cluster](cluster.md): the ways to install it, what the
database server must offer, how remote plugins reach it, and how many
instances to plan.

## Ways to deploy

**The container image.** `hyarthi/flwrs:<version>-cluster` on Docker Hub,
for amd64 and arm64: Debian with the server, running as user 10001,
without plugins. What it holds, its ports, and how plugins get in:
[the image's README](../release/image/README.md). A cluster's config is
mounted at `/etc/flwrs/config.toml`; secrets come as files or from the
[environment](configuration.md#environment-variables). A plugin uploaded
to one instance is there for all of them
([shared packages](cluster-how-it-works.md#shared-plugin-packages)).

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

## The file store without a key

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

## Secrets from a vault

On Kubernetes, the secrets can come straight from a cloud's vault: a CSI
driver mounts them into the pods as files, and they never become a
Kubernetes Secret. The server reads every secret it needs from a file
(`secret_key_file`, `admin_token_file`, `password_file`, …). The Helm chart
does the rest with `secretsStore`, for a single server as well as a cluster:

| | Needs in the Kubernetes cluster | Who reads the vault |
|---|---|---|
| **AWS** (Secrets Manager, Parameter Store) | the EKS add-on `aws-secrets-store-csi-driver-provider` | the service account's role, by Pod Identity (`usePodIdentity: true`) or IRSA |
| **Google** (Secret Manager) | the GKE add-on (`--enable-secret-manager`) and Workload Identity Federation | the service account itself, with the role *Secret Manager Secret Accessor* |
| **Azure** (Key Vault) | the AKS add-on `azure-keyvault-secrets-provider` and the OIDC issuer | the managed identity in `clientID`, with a federated credential for the service account |
| **HashiCorp Vault** | the [driver](https://secrets-store-csi-driver.sigs.k8s.io/), and Vault's chart with `csi.enabled` | the Vault role in `roleName`, bound to the service account |

The service account is the release's (`flwrs` for `helm install flwrs`), or
the one in `serviceAccount.name`. The chart's values for AWS are in
[its README](../deploy/helm/flwrs/README.md#secrets-from-a-vault); for the others:

```yaml
# Google, with GKE's add-on
secretsStore:
  enabled: true
  driver: secrets-store-gke.csi.k8s.io
  provider: gke
  parameters:
    secrets:
      - { resourceName: projects/my-project/secrets/flwrs-key/versions/latest, path: secret-key }
      - { resourceName: projects/my-project/secrets/flwrs-admin/versions/latest, path: admin-token }
```

```yaml
# Azure: each object is a text of its own
secretsStore:
  enabled: true
  provider: azure
  parameters:
    clientID: 00000000-0000-0000-0000-000000000000   # the managed identity
    tenantId: 00000000-0000-0000-0000-000000000000
    keyvaultName: my-vault
    objects:
      array:
        - |
          objectName: flwrs-key
          objectType: secret
          objectAlias: secret-key
        - |
          objectName: flwrs-admin
          objectType: secret
          objectAlias: admin-token
```

```yaml
# HashiCorp Vault
secretsStore:
  enabled: true
  provider: vault
  parameters:
    roleName: flwrs
    objects:
      - { objectName: secret-key, secretPath: secret/data/flwrs, secretKey: secret-key }
      - { objectName: admin-token, secretPath: secret/data/flwrs, secretKey: admin-token }
```

- **The names matter:** `secret-key`, `admin-token` and, in a cluster,
  `cluster-secret` are the files the chart looks for. Passwords have any name
  you like; `config` says where they are, e.g.
  `password_file: /etc/flwrs/secrets-store/postgres-password`.
  The same goes for an [OpenTelemetry collector's headers](configuration.md#telemetryotlp) (`header_files`).
- **If the vault can't be read, the pod doesn't start.** `kubectl describe pod`
  says why. Pods that run already aren't affected.
- **Secrets are read at the start.** After changing one, restart the pods
  (`kubectl rollout restart`), also where the driver updates mounted files.
  A new `cluster-secret` needs all instances to restart: those with the old
  one and those with the new one don't talk to each other.
- **Another CSI driver,** one without a `SecretProviderClass`: its name in
  `driver` and what it needs in `volumeAttributes`.
- **With the operator,** a `FlwrsCluster` has
  [`secretsStore`](../operator/README.md#secrets-from-a-vault) too, with the
  same `driver`, `provider`, `parameters`, `secretProviderClass` and
  `volumeAttributes` (and no `enabled`). The API's key and the admin token
  stay in the Secret `<name>-keys`, because the operator uses them to reach
  the cluster.
- **Without Helm:** swap the `secrets` volume of
  [`deploy/kubernetes/`](../deploy/kubernetes/) for a CSI one.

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
- **Load:** small. Each instance writes a heartbeat, which also renews its
  leases, every `lease_renew_every`, its status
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
  statements). Tested with 1.26.
- **ProxySQL** for MySQL and MariaDB, with one writer in the hostgroup and no
  read/write split. Tested with 3.1, on MySQL 8.4 and MariaDB 11.4.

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
  `max_prepared_statements` above 0. Tested with 1.26.
- **ProxySQL** for MySQL and MariaDB. Tested with 3.1. After an insert into
  a table with an `AUTO_INCREMENT` column it keeps the connection to that
  client for up to 10 s; the plugins don't need that:
  `mysql-auto_increment_delay_multiplex = 0`, unless other clients read
  `LAST_INSERT_ID()`.

## Remote plugins

Every instance has a hub. Give remote plugins an address any instance
answers at (a DNS name listing them all, a load balancer), one instance's,
or a list of several (`--host a,b,c`, with one `--port` for all or one per
host; [protocol](protocol.md#3-processes-and-connections)): a plugin tries
them in turn, so it gets in while any of them is up. The instance it reaches
finds where the node's scene runs and, if the plugin offers the
`REDIRECT` capability ([protocol](protocol.md#21-redirects-capability-redirect);
every Rust SDK plugin does), sends it there; otherwise it passes the
plugin's connection through (*Passing through*, below). The redirect is for that one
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

## Sizing

- **Three instances or more.** Two work, but while one is being upgraded
  or drained the other carries everything with no spare; with three, one
  can be down for maintenance and another can still fail.
- **Room for one missing:** size each instance so the others can run its
  scenes: with N instances, plan each for about (N−1)/N of its capacity.
  Placement and [rebalancing](cluster-placement.md#rebalancing) go by load, but nothing keeps
  an instance from being given more than its capacity when all are full,
  and scenes pinned by their local state don't move to even things out.
- **Give each instance its real capacity.** In a container, check the
  figures it logs at start-up ([load and capacity](cluster-placement.md#load-and-capacity)):
  with neither a request nor a limit known, it takes the whole machine's,
  and instances sharing a machine each count all of it.
- **Keep state where it can move** (`state.backend` `server` or
  `database`) for scenes that should fail over or be rebalanced without
  starting over.
- Scenes pinned to one machine (a device, a required label only one
  instance has) don't fail over; give them a second machine with the same
  device or label where that matters.
- The database server and the shared file store are the cluster's single
  points of failure: run them [highly available](#the-database-server), and back them up
  ([what's shared](cluster-how-it-works.md#how-a-cluster-is-laid-out)).

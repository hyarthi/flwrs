# flwrs documentation

flwrs is a server for event workflows built from plugins, from a Raspberry Pi to a cluster. New here? Do the [quickstart](../README.md#quickstart), then read the [concepts](concepts.md).

## Using flwrs

| | |
|---|---|
| [Concepts](concepts.md) | The words and the parts, on one page |
| [How flwrs compares](comparison.md) | Next to Node-RED, n8n, NiFi, eKuiper and MediaPipe |
| [Installing and running](running.md) | Downloads, containers, access, installing plugins |
| [System requirements](system-requirements.md) | Which hardware for which load |
| [Scenes](scenes.md) | Building workflows: nodes, settings, groups, drafts, tunnels, errors, export and import |
| [Mappings](mappings.md) | Changing and filtering events between nodes, with conditions, templates and Lua |
| [Event delivery](delivery.md) | Queues, acknowledgements, durability, duplicates |
| [Plugins](plugins.md) | Every plugin that comes with flwrs |

## Running it for real

| | |
|---|---|
| [Configuration](configuration.md) | Every setting, with its default, and [sample configs](configuration.md#sample-files) |
| [Storage](storage.md) | SQLite, PostgreSQL, MySQL and MariaDB, message brokers |
| [Operations](operations.md) | Probes, status, metrics, traces, logs, backups |
| [Managed scenes](managed-scenes.md) | Scenes kept as files and put on the server by a script |
| [In a container](../release/image/README.md) | The Docker images |
| [Helm chart](../deploy/helm/flwrs/README.md) | On Kubernetes: one server or a cluster |
| [Operator](../operator/README.md), [the operator's chart](../deploy/helm/flwrs-operator/README.md) | On Kubernetes: clusters, scenes and plugins as resources |
| [Deployment examples](../deploy/README.md) | Kubernetes without Helm, systemd |

## Clusters

| | |
|---|---|
| [Clusters](cluster.md) | Several servers as one: what it is and how to turn it on |
| [Hot and cool scenes](hot-and-cool-scenes.md) | The ways a scene can run in a cluster, and which one to use |
| [Where scenes run](cluster-placement.md) | Placement rules, load, rebalancing, moving a scene by hand |
| [Failover and moves](cluster-failover.md) | How long a scene is down, what a move keeps and loses |
| [Deploying a cluster](cluster-deploying.md) | Kubernetes, systemd, cloud roles, the database server, remote plugins, sizing |
| [Operating a cluster](cluster-operations.md) | Watching it, draining, upgrades |
| [How a cluster works](cluster-how-it-works.md) | What's kept where, leases, the assigner |

## Building on flwrs

| | |
|---|---|
| [Writing a plugin](writing-a-plugin.md) | From an empty folder to a plugin in a scene |
| [Plugin protocol](protocol.md) | The contract between server and plugin, for any language |
| [Plugin specification](plugin-spec.md) | Packages, manifests, settings, launching |
| [flwrs-plugin](../plugin/README.md) | The Rust SDK |
| [flwrs-trellis](../trellis/README.md) | The toolkit: package, audit, test, benchmark |
| [Example plugins](../examples/plugins/README.md) | Python, Go, TypeScript, Java |
| [Probes](probes.md) | Telling the server what a machine can do |
| [Serial packet schema](serial-packet-schema.md) | Describing a serial device's messages |
| [API overview](api.md) | The REST API |

## The project

| | |
|---|---|
| [Roadmap](roadmap.md) | What's planned after 0.1.0, by area |
| [Contributing](../CONTRIBUTING.md) | Reporting, changing, testing |
| [Building](building.md) | The server and plugins from source |
| [Release builds](../release/README.md) | How the artefacts are made and checked |
| [Benchmarks](../bench/README.md) | Results, and running the suite |
| [Security policy](../SECURITY.md) | Reporting a vulnerability |

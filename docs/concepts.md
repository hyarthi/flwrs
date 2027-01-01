# Concepts

The words flwrs uses, and how the parts fit together.

```mermaid
flowchart LR
  subgraph server["flwrs server"]
    api["web UI and API"] --> director
    director -- "routes events through queues" --- hub
  end
  subgraph plugins["plugins, each a process of its own"]
    source["source"]
    transform["transform"]
    sink["sink"]
  end
  source <-- "TCP, protobuf" --> hub
  transform <--> hub
  sink <--> hub
```

## Workflows

- **Scene:** a stored workflow, a graph of nodes and edges. It's enabled or disabled, and runs on its own from then on. More: [Scenes](scenes.md).
- **Node:** one use of a plugin in a scene, with its settings.
- **Edge:** the way from one node to another. It can change or filter the events on it with a **[mapping](mappings.md)**.
- **Event:** what moves along the edges. It has a typed payload, an id, and a trace id that stays the same through the scene.
- **Schema:** the fields a plugin takes or gives, with their types: strings, numbers, booleans, datetimes, bytes, arrays, maps, objects. Mappings are checked against both ends' schemas when they're saved.
- **Draft:** a copy of a scene to edit in peace, submitted in one step.
- **Group:** nodes with a shared policy, such as a core budget.
- **Tunnel:** a pair of built-in nodes that carry events from one scene to others.

## Plugins

Everything that touches the outside world, or does real work on an event, is a **plugin**: an executable of its own, in any language. The server starts it, and it connects back over TCP and exchanges protobuf messages. There are three types:

- A **source** emits events: a schedule, an HTTP request, a camera.
- A **transform** takes events and emits others: a script, a decoder, a database lookup.
- A **sink** takes events: a request, a file, a message to a broker.

What follows from plugins being processes:

- **A crash stays in its node.** The server restarts the plugin and delivers unacknowledged events again.
- **Any language works.** The contract is the [protocol](protocol.md), not a library.
- **A plugin can run elsewhere.** A **remote plugin** runs on another machine and connects to the hub over TLS.
- **It costs memory and a trip over loopback.** Each plugin process takes 4–18 MB in our [benchmarks](../bench/README.md#results-so-far). For steps that only move fields around, mappings do the work inside the server.

A plugin comes as a **package**, a ZIP with a manifest. The ones that come with flwrs are listed in [Plugins](plugins.md); to make one, see [Writing a plugin](writing-a-plugin.md).

## The server

- **Hub:** where plugins connect.
- **Director:** runs the enabled scenes: starts their nodes and routes events between them.
- **Supervisor:** starts, watches and restarts plugin processes.
- **Queue:** every node that receives events has one, in memory, spilling to disk, or durable. More: [Event delivery](delivery.md).
- **Store:** where data lives: SQLite files, PostgreSQL, MySQL or MariaDB, and brokers for some queues. More: [Storage](storage.md).
- **Reservation:** something one node uses alone, like a camera or a serial port.

## Clusters

- **Instance:** one server of a cluster. Instances share a database and a file store, and spread the scenes among them.
- **Assigner:** the instance that currently decides which scene runs where.
- **Hot scene:** runs whole on one instance, or split by key over several. It moves when its instance goes away. This is the default.
- **Cool scene:** its nodes run as replicas on several instances that share each node's queue.

More: [Hot and cool scenes](hot-and-cool-scenes.md), [Clusters](cluster.md).

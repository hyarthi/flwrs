# Idea: one plugin process for several nodes

Status: idea, not scheduled. Measured with a prototype: for small native plugins it saves little. Worth it for plugins that are heavy per process (Python, Node.js, Java, loaded models).

## The idea

Today every node is a process of its own. A plugin that allows it could serve many nodes from one process, in one scene or across scenes.

## What it saves

A chain of 18 script transforms between an MQTT source and sink (`bench/compare`, flow `chain`, Apple M2, 3 cores), mean of two rounds. All three use one thread per process:

| | Memory, idle | CPU at 1,000/s | Highest rate |
|---|---|---|---|
| A process per node, started by the server | 79–91 MB | 1.33 cores | 4,900/s |
| A process per node, the prototype | 85 MB | 1.38 cores | 4,740/s |
| One process for the 18 nodes, the prototype (3 threads) | 79 MB | 1.32 cores | 4,740/s |

- **Memory: about 6 MB of 85.** Linux already shares the program's pages between processes. A script transform's process has only 0.9 MB of its own (8 MB resident), the MQTT sink 3 MB.
- **CPU: about 4 %.** The cost is handing events over: each still goes through the hub and two sockets, whoever is at the other end. About half the CPU time in the chain is spent in the kernel.
- **Other languages save more.** A bare interpreter, before any plugin code, has 8 MB (Node.js) or 11 MB (Python) of its own per process, and it grows with every library.
- **Models save most** (not measured). Two nodes running the same vision model each load it. One process could load it once.

## Sketch

- **The protocol stays as it is:** the process opens one connection per node, each with its own id and token. The hub sees nodes as today.
- **The launch contract gets a second form:** the plugin's manifest says it can serve several nodes; the server starts it once and tells it over a control channel which nodes to add and remove, with each one's settings, token and folder.
- **Sharing is chosen, not automatic:** off by default, by a setting on the node or a group of nodes. Nodes share only when plugin, version, user and environment are the same.

## What it costs

- **Isolation**, the main reason for processes: a crash, a leak or a stuck thread hits every node in the process, across scenes if they share. A restart redelivers for all of them.
- Settings delivered as environment variables or arguments, the working folder and `config/`, and the core count are per process today, so they would need another way in. Secrets of several scenes would sit in one process.
- Logs (the SDK's logger is one per process), stdout and CPU / memory figures would have to be told apart per node.
- Changing the settings of one node must not restart the others.
- In a cluster, scenes sharing a process may be placed on different instances: sharing is per instance only.

## What was done instead

The cheaper things came first, and they gained more: small plugins ask for one thread, and hub and SDK read and write several frames at a time ([batching-and-compression.md](batching-and-compression.md)). The same chain now takes 1.15 cores at 1,000/s and reaches 8,200/s. The figures above are from before that.

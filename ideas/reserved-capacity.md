# Idea: reserved capacity on a single server

Status: idea, not scheduled. Noted while comparing flwrs with other tools (Dec 2026).

## Problem

A critical workflow should keep its latency whatever runs next to it. **A cluster has an answer:** [taints and tolerations](../docs/cluster-placement.md#placement-rules) keep instances for critical scenes, and under Kubernetes each instance is a pod with CPU and memory of its own. This note is about a single server, such as an edge box, where there's no other machine to move the noise to. There, flwrs can limit the noisy side, but guarantees nothing to the critical one:

- **Core budgets** (`resources` groups) cover nodes of one scene, not several scenes. They're advisory: they set how many threads each plugin is told to use, and only where the plugin takes a thread count.
- **`execution` groups** apply inside one plugin's graph (the vision source's models), not to nodes.

What it costs, from `bench/compare` (Apple M2, 3 cores, a heavy analysis next to a small workflow at 100 messages/s): while the heavy step worked on two messages at once, the small workflow's p99 was 1.6 ms. With three, so every core busy, it was 8.4 ms.

## Idea

Named capacity classes on the server, for example `critical`, `normal` and `background`. A scene picks one, and a node may override it. Each class has:

- **a guarantee:** its share of the CPU when there isn't enough for everyone. Idle capacity stays usable by the others.
- **optionally a limit:** the most it gets, even when the machine is idle.
- **optionally memory:** an amount protected from being reclaimed, and a maximum.

```toml
[capacity.critical]
cpu_guarantee = 2.0        # cores
memory_guarantee = "512MiB"

[capacity.background]
cpu_limit = 1.0
```

The names and keys are only a sketch. Scenes would use a new setting in their `defaults`, so `resources` groups keep their meaning: they divide threads inside a scene, and a class decides what the processes really get.

## How the systems could enforce it

| System | Means | What it gives |
|---|---|---|
| Linux | cgroup v2: a group per class, plugins started in it. `cpu.weight` for shares, `cpu.max` for limits, `memory.low` and `memory.max` | Guarantee and limit |
| Linux, without access to cgroups | A higher nice value for background plugins | A priority only |
| Windows | Job objects (each plugin is in one already): CPU rate control, by weight or as a hard cap | To be tried; more code in the `unsafe` exception (ask first) |
| macOS, the BSDs, illumos | A higher nice value | A priority only |

- **`cpu.weight` is a share, not a number of cores.** A guarantee in cores has to be turned into weights over what the server may use, and guarantees that add up to more than that must be refused. Pinning classes to cores (`cpuset`) would be stricter, but leaves idle cores unused.
- **The server needs a part of the cgroup tree to manage.** Under systemd that's `Delegate=yes` in the unit. In a container the cgroup files are usually read-only, so there it may only work with extra rights, or not at all. Two containers, each a server with its own limits, are the simpler way there.
- **Say what's in force.** The status and the scene's check must show whether a guarantee is enforced, only a priority, or not available. A setting that silently does nothing is worse than none.

## The server's own share

Every event passes through the server process, so protecting the plugins isn't enough:

- **CPU:** the server needs a class of its own, above the others.
- **Inside the server,** all scenes share its worker threads. Routing, mappings and Lua of a noisy scene can delay a critical one. Options: a separate runtime for critical scenes, or a limit on how much a scene's router does before it gives way.
- **Queue memory:** `[hub] max_inflight_bytes` is one budget for all scenes. A class could keep a part of it, so a noisy scene can't fill it.
- **Shared stores:** durable queues and state in one database or on one disk still compete. Classes don't cover that; separate stores do.

## In a cluster

Placement rules stay the way to do it, so classes needn't take part in placement. An instance could still use them for the scenes it runs, as a single server does.

## Steps

1. **Measure first:** the benchmark above with cgroups set by hand, to see how much of the 8.4 ms goes away, and how much is the server's own share.
2. Classes on Linux with cgroup v2: CPU shares and limits, the server's own class, the status.
3. The server's inside: runtime and queue memory per class.
4. Memory, Windows, priorities elsewhere.

## Open questions

- Classes defined in the server's config (an operator decides), or in the UI? Who may put a scene in `critical`?
- Remote plugins run on machines the server doesn't manage. Is saying "not covered" enough?
- GPUs and other accelerators, which matter once more ML/AI plugins come: cgroups don't divide them.

## Related

- [plugin-user-isolation.md](plugin-user-isolation.md): the same place in the code, where plugins are started.
- [shared-plugin-instances.md](shared-plugin-instances.md): nodes sharing a process would have to be in the same class.
- Groups in [docs/scenes.md](../docs/scenes.md#groups).

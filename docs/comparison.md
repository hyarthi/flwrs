# How flwrs compares

flwrs brings together things that usually take several tools: a visual workflow editor, delivery guarantees, steps isolated from each other in any language, and clustering, in one small native server that's free in full. This page shows how that compares with the tools it's most often weighed against, and when one of them fits better.

Facts about other projects come from their own documentation, checked in December 2026 ([sources](#sources)). If something is wrong or out of date, please [open an issue](https://github.com/hyarthi/flwrs/issues).

## What flwrs is good at

- **Steps can't take each other down.** Every plugin node is a process of its own. If one crashes, the server restarts it and delivers its unacknowledged events again, while the rest keeps running.
- **One workflow, many devices.** A node's plugin can run on [another machine](scenes.md#remote-nodes): the server sits on a central box, and each device runs only the small plugins it needs, not a workflow server of its own. It's still one scene, with the same typed mappings, queues, acknowledgements and live view, and the links can be encrypted with TLS.
- **Any language, one contract.** A plugin is any program that speaks an open [protocol](protocol.md). [Trellis](../trellis/README.md) checks, tests, benchmarks and packages plugins, whatever they're written in.
- **Delivery you can choose, per node.** Acknowledgements, redelivery and flow control from end to end, with queues in memory, spilling to disk, or [durable](delivery.md#durable-queues) through a power cut. The script and window plugins keep their state exactly once.
- **Mistakes show up before they run.** Payloads are typed, and mappings are checked against both ends when they're saved. Changes are made in a draft and submitted in one step, and only the nodes that changed restart.
- **From a Raspberry Pi to a cluster.** The server is one native program that idles at 33–37 MB, with no runtime to install. The same scenes run on a [cluster](cluster.md) that places them by load, fails over and hands over durable queues.
- **ML/AI is part of the workflow.** Models run as steps next to your devices, brokers and databases, set up in the same editor. The first plugin is the [vision source](../plugins/cv_source/README.md): it runs graphs of ONNX models on a camera, tracks what they see and turns it into events with rules. It's the start of a wider set of ML/AI plugins.
- **Nothing is held back.** Clusters, the Kubernetes operator, metrics and tracing are all in the Apache 2.0 project. There's no paid edition.

## At a glance

| | flwrs | Node-RED | n8n | Apache NiFi | eKuiper | MediaPipe |
|---|---|---|---|---|---|---|
| **What it is** | Event workflow server | Event workflow server | Business and app automation | Data flow platform | Edge stream processor | ML pipeline library |
| **Written in** | Rust | JavaScript | TypeScript | Java | Go | C++ |
| **Needs to run** | Nothing extra | Node.js | Node.js | Java 21 | Nothing extra | Your application |
| **Steps run in** | A process per node | The server's process | The server's or a worker's process | The JVM | The server's process; plugins may be processes | Your process |
| **Steps of one workflow on other devices** | Yes: any node, as a remote plugin | No; FlowFuse links separate flows | No: workers take whole executions | No; MiNiFi agents run flows of their own | Functions, as network services | No |
| **Extend it in** | Any language (protobuf over TCP) | JavaScript | TypeScript / JavaScript | Java; Python (beta) | Go, Python | C++ |
| **Build workflows with** | Visual editor, API, Kubernetes | Visual editor | Visual editor | Visual editor | SQL rules, visual editor | Code, graph files |
| **Payloads** | Typed, checked when saved | JavaScript objects | JSON items | Bytes with attributes | Rows, optional schemas | Typed C++ packets |
| **Waiting events survive a crash** | Yes, with durable queues | Not built in | Executions, in queue mode | Yes | From checkpoints, with a rewindable source | No |
| **Several servers** | Yes, included | Through FlowFuse | Workers; several mains need a licence | Yes | None documented | Not applicable |
| **License** | Apache 2.0 | Apache 2.0 | Sustainable Use License | Apache 2.0 | Apache 2.0 | Apache 2.0 |

## Footprint

The same three workflows in each tool, each alone in a container with 3 cores and 3 GB on an Apple M2. Messages come from an MQTT broker, and the results go back to it.

**Heavy work: vibration monitoring**, which means spotting a machine's faults from how it shakes. Each message has 1,024 samples for each of three axes. Every axis gets a Fourier transform and is compared with 500 known fault signatures, about 770,000 multiplications per message, and the machine gets a score. A small workflow (the next one below, at 100 messages/s) runs next to it.

| | Highest rate | CPU then | Memory then | The small workflow's latency next to it, p50 / p99 |
|---|---|---|---|---|
| **flwrs**, a Rust plugin, three messages at once | 2,820/s | 3 cores | 92 MB | 0.7 / 8.4 ms |
| **flwrs**, the same, two at once | 2,610/s | 2.7 cores | 91 MB | 0.4 / 1.6 ms |
| **flwrs**, the same, one at a time | 1,380/s | 1.4 cores | 92 MB | 0.3 / 0.7 ms |
| **Apache NiFi**, a Groovy script, three at once | 1,570–2,150/s | 3 cores | 1,364 MB | 12 / 25 ms |
| **Node-RED**, a function node | 345/s | 1 core | 150 MB | 40 / 51 ms |
| **flwrs**, Lua scripts | 52/s | 3 cores | 107 MB | 0.4 / 4.7 ms |
| **n8n**, a Code node | 30/s | 1.6 cores | 648 MB | 193 / 337 ms |

eKuiper isn't in it: its SQL has no Fourier transform, and its standard image no script functions, so it would take a plugin.

**One calculation** (Celsius to Fahrenheit):

| | Memory, idle → busiest | CPU at 1,000/s | Latency at 1,000/s, p50 / p99 | Highest rate |
|---|---|---|---|---|
| **flwrs** | 66 → 67 MB | 0.27 cores | 0.5 / 1.2 ms | 47,800/s |
| **Node-RED** | 108 → 192 MB | 0.28 cores | 1.1 / 2.1 ms | 47,200/s |
| **eKuiper** | 48 → 52 MB | 0.25 cores | 0.4 / 0.8 ms | 13,800/s |
| **Apache NiFi** | 1,177 → 1,322 MB | 0.66 cores | 12 / 22 ms | 8,300/s |
| **n8n** | 513 → 825 MB | – | 6 / 54 ms at 100/s | 140/s |

**A chain of 18 tiny steps**, each adding 1 to a number. This is the hardest case for flwrs: every step is a process, and all the work is handing over.

| | Memory, idle → busiest | CPU at 1,000/s | Latency at 1,000/s, p50 / p99 | Highest rate |
|---|---|---|---|---|
| **flwrs** | 88 → 106 MB | 1.15 cores | 1.6 / 2.3 ms | 8,200/s |
| **Node-RED** | 111 → 192 MB | 0.50 cores | 1.4 / 3.4 ms | 7,300/s |
| **eKuiper** | 50 → 57 MB | 0.46 cores | 0.6 / 43 ms | 10,700/s |
| **Apache NiFi** | 1,185 → 1,353 MB | 1.10 cores | 132 / 399 ms | 5,900/s |
| **n8n** | 515 → 1,016 MB | – | didn't reach 100/s | 84/s |

What to take from it:

- **Heavy work suits flwrs, as a plugin.** On one message at a time, compiled code does four times what Node-RED's JavaScript does here, and a node can work on several at once. With two it did more than NiFi with three, in a fifteenth of the memory.
- **Heavy work doesn't slow the rest.** As long as a core stays free, the small workflow answers within 2 ms next to the heavy one, where the others' median was 12 to 193 ms. With every core taken, it's 8 ms at p99. You decide how much heavy work may take: a [core budget](scenes.md#groups) tells a group of nodes how many threads to use, which leaves cores free for critical workflows. In a cluster, [placement rules](cluster-placement.md#placement-rules) can keep whole machines for them.
- **Lua is for small logic.** Its scripts were 27 times slower than the plugin on one message at a time. Put heavy maths into [a plugin](writing-a-plugin.md).
- **Many tiny steps cost CPU.** The chain took flwrs more than twice the CPU of Node-RED, and its highest rate all three cores, where Node-RED uses one. Put small calculations into a [mapping](mappings.md) or one script, and keep nodes for work worth isolating.
- **Memory stays small and flat**, even with 21 plugin processes. Only eKuiper was smaller.

Figures are from two rounds: the highest rate reached, and the slower round's latency. For the heavy work, each tool is shown in the form that was fastest for it: one step for the plugin, NiFi, Node-RED and n8n, and three parallel steps for Lua. With three parallel steps and a join, the plugin version reached 1,530/s on 3 cores, and the small workflow's p99 was 18 ms. flwrs was built from source before the 0.1.0 release, with the release's settings. The [set-up and raw results](../bench/compare/README.md) are in the repository, to check or run again.

## Node-RED and FlowFuse

flwrs is inspired by [Node-RED](https://nodered.org), and the two feel alike: draw a flow, deploy it, watch it run.

**Where flwrs goes further:**

- **Isolation.** In Node-RED, nodes are JavaScript inside one Node.js process, and an exception a node doesn't catch can take the whole runtime down. In flwrs a crash stays in its node.
- **Heavy steps.** Node-RED passes messages through one event loop, so a slow calculation holds up every flow. flwrs' steps run side by side on all cores, and can be compiled code: [four to eight times the rate](#footprint) for a heavy analysis, with the workflow next to it hardly disturbed. For small steps the two reach similar rates, and a long chain of them costs Node-RED less CPU.
- **Delivery.** Acknowledgements, redelivery and durable queues are part of the server, not something to build into each flow.
- **Distributed workflows.** A Node-RED flow runs inside one Node-RED. To span devices, each gets its own Node-RED and its own flow, joined over MQTT or, with FlowFuse, its project nodes. In flwrs a sensor on one board, a camera on another and the logic on a central box are nodes of one scene. A board runs only its plugins, with no Node.js and no second workflow to keep in step, and events for a board that's offline wait in its node's queue, up to the queue's limits.
- **Languages.** Steps can be written in Rust, Python, Go, Java or anything else, not only JavaScript.

The price of isolation is handing events between processes: a long chain of tiny steps costs more CPU than in Node-RED. The [footprint](#footprint) section has the figures.

[FlowFuse](https://flowfuse.com) adds what teams need around Node-RED: managing many instances, deployment pipelines, access control. Its core is open source, and further features need a commercial license. Its high availability mode runs two copies of the same flows behind a load balancer, which don't share state. A flwrs cluster spreads the workflows over all its servers instead, moves them when one goes away and hands over their durable queues, and it's part of the free project.

**Choose flwrs** when workflows have to keep running: in production, under load, with events that matter, or with steps in several languages. **Choose Node-RED** for its huge library of community nodes, or to stay in JavaScript, and **FlowFuse** to manage it for a team.

## n8n

[n8n](https://n8n.io) automates business processes between apps: when a form is submitted, look up the customer, ask a model, post to a chat. It has over 400 integrations, and signing in to them is taken care of.

**Where flwrs goes further:**

- **Streams, not runs.** n8n runs a workflow once per trigger, from start to end, and keeps a record of each execution. flwrs' nodes stay up and events stream through them, which suits sensors, message brokers, database change streams and cameras.
- **Devices and the edge.** Serial ports and cameras, on hardware as small as a Raspberry Pi 3.
- **Scaling.** n8n hands executions to workers through Redis, and more than one main server needs an Enterprise license. A flwrs cluster needs a database and shared file storage, and no license.
- **Freedom.** n8n's source is available, but its license restricts offering it to others. flwrs is Apache 2.0: use it, embed it, sell what you build on it.

**Choose flwrs** for continuous events, devices, the edge, or as part of a product. **Choose n8n** to connect SaaS apps, which its 400 ready-made integrations are made for.

## Apache NiFi

[NiFi](https://nifi.apache.org) moves and transforms data between systems in large organisations. It's mature, with a visual editor, guaranteed delivery through write-ahead logs, back pressure, a record of where each piece of data came from (provenance), fine-grained access control and clustering.

**Where flwrs goes further:**

- **Footprint.** NiFi needs Java and took [about 1.2 GB](#footprint) idle where flwrs took 66–88 MB; for the edge there's a separate agent, MiNiFi. flwrs is the same small program on a Raspberry Pi and in a cluster, with the same editor and scenes.
- **Edge devices in the same flow.** A MiNiFi agent runs a flow of its own and hands its data to NiFi. In flwrs, a device's steps are nodes of the central scene.
- **Isolation and languages.** NiFi's Java processors share its JVM (Python ones are in beta). flwrs' steps are processes of their own, in any language.
- **Typed events.** NiFi moves content with attributes. flwrs' events have typed fields that mappings are checked against.
- **Placement.** Every node of a NiFi cluster runs the same flow on different data. flwrs places each workflow where it fits (by load, devices or labels), and can also spread one over several servers.

**Choose flwrs** for one tool from edge to data centre, or steps outside the JVM. **Choose NiFi** where data provenance, fine-grained access control and a long track record in enterprises come first.

## eKuiper

[LF Edge eKuiper](https://ekuiper.org) is a small stream processor for IoT gateways: about 10 MB of memory for the core. Its rules are SQL queries over streams, with windows, joins and aggregates.

**Where flwrs goes further:**

- **Whole workflows.** Branches, devices, files, databases and code of your own, drawn as a graph with a mapping on every edge, rather than queries over streams.
- **Clusters.** Workflows spread over several servers, with failover.
- **Delivery per node.** Durable queues between any two steps, where eKuiper recovers from checkpoints and a source that can rewind.

**Choose flwrs** when analytics is one step among many: its [accumulator](../plugins/accumulator/README.md) does windows and aggregates. **Choose eKuiper** when the job is analytics alone, SQL says it best, or every megabyte counts.

## MediaPipe

[MediaPipe](https://github.com/google-ai-edge/mediapipe) is a library, not a server. It runs ML pipelines for video, audio and text inside your app, on phones, in browsers and on desktops, with packets synchronised by their timestamps.

**Where flwrs goes further:** MediaPipe gives your program hand landmarks, and the rest is up to your code. flwrs' [vision source](../plugins/cv_source/README.md) takes it from the camera to a decision: it runs a graph of ONNX models, tracks what they see and applies rules, and the scene sends the result to a broker, a database or a web page. It reads the outputs of several MediaPipe models (faces, hands, gestures), so the two work well together.

**Choose flwrs** when a camera is part of an automated system. **Choose MediaPipe** to put vision inside a mobile or web app.

## Others worth a look

- **[Redpanda Connect](https://github.com/redpanda-data/connect)** (formerly Benthos): stream pipelines as YAML in one Go binary, with a large connector catalogue, some of it under an enterprise license. A strong choice if you don't need a visual editor.
- **[Kestra](https://github.com/kestra-io/kestra)**: orchestrates scheduled and event-driven jobs from YAML. For batch work, rather than streams of events.

## Good to know

flwrs is a young project: 0.1.0 is its first official release. Its 37 plugins cover protocols, databases, files and devices rather than SaaS apps, there's one administrator account for now, remote plugins are installed and started on their devices by you (the server doesn't deploy them), and Rust is the only SDK, with [examples](../examples/plugins/README.md) to start from in four other languages.

## Sources

- Node-RED: [about](https://nodered.org/about/), [message passing](https://nodered.org/blog/2019/08/16/going-async), [handling errors](https://nodered.org/docs/user-guide/handling-errors), [context](https://nodered.org/docs/user-guide/context), [creating nodes](https://nodered.org/docs/creating-nodes/)
- FlowFuse: [license](https://github.com/FlowFuse/flowfuse/blob/main/LICENSE), [high availability](https://flowfuse.com/docs/user/high-availability/), [project nodes](https://flowfuse.com/docs/user/projectnodes/), [device agent](https://flowfuse.com/docs/device-agent/introduction/), [plans](https://flowfuse.com/pricing)
- n8n: [Sustainable Use License](https://docs.n8n.io/sustainable-use-license/), [queue mode](https://docs.n8n.io/hosting/scaling/queue-mode/), [queue mode settings](https://docs.n8n.io/deploy/host-n8n/configure-n8n/basic-configuration/use-environment-variables/queue-mode), [creating nodes](https://docs.n8n.io/integrations/creating-nodes/overview/), [repository](https://github.com/n8n-io/n8n)
- Apache NiFi: [overview](https://nifi.apache.org/nifi-docs/overview.html), [administration guide](https://nifi.apache.org/nifi-docs/administration-guide.html), [MiNiFi](https://nifi.apache.org/projects/minifi/)
- eKuiper: [README](https://github.com/lf-edge/ekuiper), [state and fault tolerance](https://github.com/lf-edge/ekuiper/blob/master/docs/en_US/guide/rules/state_and_fault_tolerance.md), [portable plugins](https://github.com/lf-edge/ekuiper/blob/master/docs/en_US/extension/portable/overview.md), [external functions](https://github.com/lf-edge/ekuiper/blob/master/docs/en_US/extension/external/external_func.md)
- MediaPipe: [framework concepts](https://developers.google.com/edge/mediapipe/framework/framework_concepts/overview), [real-time streams](https://developers.google.com/edge/mediapipe/framework/framework_concepts/realtime_streams), [FAQ](https://developers.google.com/edge/mediapipe/framework/getting_started/faq)
- Redpanda Connect: [README](https://github.com/redpanda-data/connect), [licensing](https://docs.redpanda.com/redpanda-connect/get-started/licensing/). Kestra: [README](https://github.com/kestra-io/kestra)

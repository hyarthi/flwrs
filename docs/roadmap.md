# Roadmap

Where flwrs is going after 0.1.0, by area. **The order means nothing:** the areas move side by side, and what comes first depends on what people need. Nothing here is a promise or has a date.

- [Users and access](#users-and-access)
- [ML/AI](#mlai)
- [Industry standards](#industry-standards)
- [Data and messaging](#data-and-messaging)
- [SaaS integrations](#saas-integrations)
- [Plumbing upgrades](#plumbing-upgrades)
- [SDKs and ecosystem](#sdks-and-ecosystem)

Missing something, or want to build one of these? [Tell us](#have-a-say).

## Users and access

**Today:** one administrator with one [secret key](running.md#access-keys-and-tokens), and one [draft](scenes.md) per scene.

- **Users and basic controls:** accounts of their own, and a say in who may look, edit, and run scenes or install plugins.
- **Drafts for several users:** each works on a draft of their own, and changes to the same scene are brought together when they're submitted.
- **Sign-in through the provider you have:** single sign-on with the usual identity providers, for example over OpenID Connect.
- **Credentials for machines:** scripts, pipelines and AI agents get keys of their own instead of sharing the administrator's, each with only the rights it needs, and revocable one by one. An agent could then build and change scenes itself, within those limits.

## ML/AI

**Today:** the [vision source](../plugins/cv_source/README.md) runs a graph of models on a camera or video, with tracking and rules.

The aim is a full set of plugins, so that models become ordinary steps of a workflow:

- **Your own models:** ONNX inference on any event, not only on camera frames.
- **Language models:** calls to hosted ones (Anthropic, OpenAI, Gemini) and local ones (Ollama, vLLM).
- **Decision models:** [Jev](https://vercel.com/ai-gateway/models/jev.md) and the like, which pick from options you give them and say how sure they are, instead of writing text. That suits sorting, scoring and routing events.
- **Agents:** steps that use tools, within limits you set, and a client for MCP servers, so their tools work in a scene.
- **Answers from your own data (RAG):** splitting documents into passages, embedding text and images, keeping them in vector stores such as pgvector, Qdrant and Chroma, then finding and ranking the passages that fit a question, for a language model to answer from. Each is a step of its own, so a store or a model can be swapped, and file and database sources can keep the index current as things change.
- **Audio:** speech to text and back, and recognising sounds, from a microphone, a file or a stream.
- **Documents:** reading scans, invoices and forms.
- **More vision:** [further steps for the vision source](../ideas/vision-later.md).

## Industry standards

**Today:** [MQTT](../plugins/mqtt_source/README.md), and [serial devices](serial-packet-schema.md) whose messages you describe in a schema.

Plugins for the protocols each industry already speaks. Candidates:

| Industry | For example |
|---|---|
| Manufacturing | OPC UA, Modbus (TCP and RTU), Siemens S7, EtherNet/IP, Sparkplug B |
| Sensors and boards | LoRaWAN, Zigbee, Bluetooth LE, GPIO, I²C |
| Homes | Home Assistant |
| Buildings | BACnet, KNX |
| Energy | IEC 60870-5-104, IEC 61850, DNP3 |
| Vehicles and machines | CAN bus, J1939 |
| Healthcare | HL7, FHIR |

To go with them: sinks for time-series databases, such as InfluxDB, TimescaleDB and QuestDB.

## Data and messaging

**Today:** Kafka, NATS and MQTT, SQL databases and their change streams, Redis as a key-value store, and files on disk or in object stores: see the [plugin list](plugins.md).

- **Message queues:** RabbitMQ (AMQP), and the clouds' own: AWS SQS and SNS, Google Pub/Sub, Azure Service Bus.
- **Databases:** MongoDB with its change streams, and DuckDB for analysis on local files.
- **Search and logs:** Elasticsearch and OpenSearch.
- **Redis as a messenger:** publish / subscribe and streams.
- **File exchange:** SFTP and FTP.

## SaaS integrations

**Today:** requests to any web API through the [HTTP sink](../plugins/http_sink/README.md), though without passing on the answer, and webhooks through the [HTTP source](../plugins/http_source/README.md).

- **Plugins for popular services,** where a ready-made step beats an HTTP request put together by hand:
  - messages: Slack, Microsoft Teams, Telegram, Twilio, email
  - business systems: ERPs and CRMs
  - everyday tools: Google Sheets, Notion, GitHub, Stripe
  - alerts: PagerDuty, ntfy
- **The groundwork they share:** signing in with OAuth 2, and keeping credentials in one place for several nodes.
- **Webhooks that need more than a "received":** answering the handshake some services check a new address with (Slack, WhatsApp), checking signatures before the sender gets its answer, and replies made by the scene itself.
- **The long tail:** a client that turns any service's OpenAPI document into typed steps, answers included, so that not every service needs a plugin of its own.

## Plumbing upgrades

What keeps the server running well, fast and easy to look after.

**Running flwrs:**

- **Autoscaling on Kubernetes:** the [operator](../operator/README.md) adds and removes instances of a cluster as the load changes. Today that takes a HorizontalPodAutoscaler you set up yourself; only the nodes of [cool scenes](hot-and-cool-scenes.md) scale on their own.
- **Groups of instances on Kubernetes:** one cluster made of several groups, each with its own size, hardware and configuration, for different scenes or tasks. Today all instances of a cluster are set up alike.
- **Moving a server's data between stores,** for example from SQLite to PostgreSQL when it has outgrown one machine. Today only scenes can be moved, by [export and import](scenes.md#moving-scenes-between-servers).
- **Settings that apply without a restart** ([note](../ideas/live-config.md)).
- **A scene's history,** with who changed what, and a way back to an earlier version.

**Speed and footprint:** how flwrs does today is in the [comparison](comparison.md#footprint) and the [benchmarks](../bench/README.md). Each of these ideas is measured before it's adopted, and dropped if it doesn't pay:

- **Several events at once, in order per key,** in the script transform and the accumulator, which use one core per node today ([note](../ideas/keyed-parallelism.md)).
- **One process for several nodes,** for plugins that are heavy per process, such as Python ones or those with large models ([note](../ideas/shared-plugin-instances.md)).
- **Batches on the wire** between server and plugins, and perhaps compression ([note](../ideas/batching-and-compression.md)).
- **Less waiting in durable queues** when there's little traffic ([note](../ideas/adaptive-queue-batching.md)).
- **Reserved capacity on a single server,** so that critical workflows keep their speed next to heavy ones ([note](../ideas/reserved-capacity.md)). In a cluster, [placement rules](cluster-placement.md) do this already.

## SDKs and ecosystem

**Today:** a plugin can be written [in any language](writing-a-plugin.md#in-other-languages), and [trellis](../trellis/README.md) tests and packages them all. Only Rust has an [SDK](../plugin/README.md), though: elsewhere you write the connection yourself.

- **SDKs for the main languages,** written natively or as wrappers around the Rust one:
  - C and C++
  - C# / .NET
  - Go
  - Java
  - JavaScript and TypeScript
  - Python
- **Finding and sharing plugins:** installing packages from other places than your own disk or bucket, with a way to tell who made one and that nobody changed it.

## Have a say

- **Say what you need** in [Discussions](https://github.com/hyarthi/flwrs/discussions) or on [Discord](https://discord.gg/ZfpreDMgAn). A real use case moves things up.
- **Build it:** [CONTRIBUTING](../CONTRIBUTING.md#suggesting-a-change) says how to start. Plugins don't need to live in this repository.
- **Read further:** [`ideas/`](../ideas) has design notes on single topics, each with its status.

# Operations

Watching a running server: probes, status, metrics, traces and logs. The web UI's overview and each scene's *Stats* tab show the same figures live.

- [Health probes](#health-probes)
- [Status](#status)
- [Metrics](#metrics): OpenTelemetry, Prometheus, local files
- [Traces](#traces)
- [Logs](#logs)
- [Backing up](#backing-up)

## Health probes

Two probes answer without a key, for load balancers and orchestrators:

- `GET /api/health/live`: 200 while the process answers.
- `GET /api/health/ready`: 200 when the server can do its work, else 503 naming the checks that failed ([details](configuration.md#http)).

## Status

- **`GET /api/scenes/by-id/{id}/status`**: the scene's `state` (`RUNNING`, `STOPPED`, `WAITING` while a pre-flight check runs or waits out retryable problems (`preflight`, `preflight_retry`), or `FAILED` with `errors`), `failed_update` when a running scene kept its previous graph because a change failed its checks, its hop limit, and per node:
  - the plugin's state (`LAUNCHING`, `WAITING`, `RUNNING`, `DISCONNECTED`, `UNHEALTHY`, `STOPPING`, `STOPPED`, `FAILED`), its pid, launches and last error;
  - `counters`: `emitted` (events the plugin produced), `received` (events delivered to it), `dropped`, `mapping_errors`, `restarts`;
  - the inbound `queue`: depth in events and bytes, drops by reason, time producers spent blocked (`blocked_ms`), delivery (`in_flight`, `redelivered`, `nacked`, `dead_lettered`), and disk details (`spill`, `durable`, on disk, written, refilled, whether the free-space guard is holding writes);
  - the plugin's `link`, for spotting slow links and setup problems: `heartbeats` (`last_rtt_ms`, the latest round trip of the hub's `PING`; `answered`; `missed`, not answered within three heartbeat intervals; `unexpected`, `PONG`s with a nonce the hub didn't send) and `connections` (`accepted`; `rejected`, declarations that don't match the node; `replaced` by a newer connection, e.g. two plugins started with the same id; and lost ones by cause: `closed_by_plugin` without `Exit`, `timed_out`, `io_errors` such as resets, `protocol_violations`). Closes the hub asks for (stop, reload, token renewal) aren't counted.
- **`GET /api/status`**: the server at a glance: every scene the director has handled since it started (state, node counts, its nodes' `emitted` / `received` / `dropped` counters added up), the hub's address and `hub_connections` (open now, still in their handshake, closed at once for the pending limits, handshakes that failed before reaching a node: bad or late `Initialize`, TLS, unknown id, wrong credentials), and memory and disk in use against their limits (the hub-wide queue budget, spill memory, spool files).

Counters start at zero when a node starts: when its scene starts, or when a reload restarts that node. Nodes a reload leaves running keep counting.

In a cluster, any instance answers for all of them ([clusters](cluster-operations.md#seeing-the-cluster)).

## Metrics

The same figures can be exported continuously. Sinks are configured in `[telemetry]`, and are all optional:

- **OpenTelemetry** (`[telemetry.otlp]`, the `otel` feature): exports to an OpenTelemetry collector or backend over **OTLP/HTTP (protobuf)**, every 60 s by default.

  ```toml
  [telemetry.otlp]
  endpoint = "http://collector:4318/v1/metrics"   # default: OTEL_EXPORTER_OTLP_(METRICS_)ENDPOINT, else localhost:4318
  headers = { authorization = "Bearer …" }       # values are never logged
  # header_files = { authorization = "/run/secrets/otlp" }   # or from a file
  # interval_ms = 60000; timeout_ms = 10000; temporality = "cumulative"  # or "delta"
  # service_name = "flwrs"; service_instance_id = "plant-7"; resource = { "deployment.environment" = "edge" }
  ```

  Unset keys fall back to the standard `OTEL_*` environment variables (`OTEL_EXPORTER_OTLP_ENDPOINT`, `…_HEADERS`, `…_TIMEOUT`, `OTEL_METRIC_EXPORT_INTERVAL`, `OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE`, `OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES`). Metrics are named `flwrs.node.events.emitted`, `flwrs.node.queue.depth`, `flwrs.node.heartbeat.rtt`, `flwrs.node.connections.lost.timed_out`, `flwrs.hub.connections.open`, `flwrs.hub.queued_memory.usage` and so on (the full list is `ALL` in `app/src/modules/telemetry/samples.rs`), labelled `scene.id`, `node.id`, `plugin.id`, `plugin.version`; counters are monotonic sums, gauges are gauges. A collector that's unreachable only produces warnings; the server keeps running. gRPC isn't supported (use the collector's HTTP port, 4318).
- **Prometheus** (`[telemetry.prometheus]`, every build): `GET /metrics` on the server's HTTP port, the same metrics under their Prometheus names (`flwrs_node_events_emitted_total`), open to the API's clients and to a token of its own: see [configuration](configuration.md#telemetryprometheus).
- **Local files** (`[[telemetry.file]]`, the `telemetry-file` feature): stats written to a folder, one file per time partition (a day by default), in a format that common tools read. Add one entry per format you want; several formats can share a folder.

  ```toml
  [[telemetry.file]]
  format = "sqlite"            # otlp-json | sqlite | influx | openmetrics
  dir = "/var/lib/flwrs/telemetry"
  # interval_ms = 10000        # how often stats are collected
  # flush_interval_ms = 60000  # how often they're written (a crash loses at most this much)
  # partition = "1d"           # length of one file: 30m, 1h, 6h, 1d, 1w, …; aligned to UTC
  # max_files = 30             # files kept, the current one included (default: a month of daily files)
  # max_bytes = 1073741824     # total size of this entry's files (default 1 GiB)
  # max_age = "90d"            # optional: also delete files older than this
  # compress = true            # gzip closed files of the text formats

  [[telemetry.file]]
  format = "otlp-json"
  dir = "/var/lib/flwrs/telemetry"
  ```

  | `format` | Files | Read by |
  |---|---|---|
  | `otlp-json` (needs `otel` too) | `.jsonl` → `.jsonl.gz`: one OTLP `MetricsData` per line, the OpenTelemetry file exporter's format | The OpenTelemetry Collector's `otlpjsonfile` receiver (replays into any backend), DuckDB's `otlp` extension, jq |
  | `sqlite` | `.db`, the schema below | Grafana (SQLite data source), Datasette, DuckDB, any SQL client |
  | `influx` | `.lp` → `.lp.gz`: InfluxDB line protocol, a line per node per collection (`flwrs_node,scene_id=…,node_id=…,plugin_id=…,plugin_version=… events_received=42i,queue_depth=0i,… <ns>`) | Telegraf (`inputs.file` / `inputs.tail`), `influx write`, InfluxDB, VictoriaMetrics, QuestDB |
  | `openmetrics` | `.om.d/` (open) → `.om.gz`: OpenMetrics text, assembled when the partition closes (`flwrs_node_events_received_total{…} 42 1793923200.000`) | `promtool tsdb create-blocks-from openmetrics` (backfill into Prometheus), VictoriaMetrics |

  Files are named `flwrs-metrics.<UTC start, e.g. 20261106T000000Z>.<extension>`. The current partition is appended to at every flush (and after a restart within it); when it ends, it's closed (gzipped, or assembled for OpenMetrics; a partition left open by a stopped server is closed at the next start), and the oldest files are deleted while there are more than `max_files` or they take more than `max_bytes` together (or are older than `max_age`), so the disk can't fill up. `0` turns `max_files` or `max_bytes` off, e.g. on a large network share. The current file is never deleted.

  **SQLite schema** (version 1, in `meta`):

  ```sql
  meta    (key TEXT PRIMARY KEY, value TEXT)  -- schema_version, partition_start, partition_end (RFC 3339), writer
  series  (id INTEGER PRIMARY KEY, metric TEXT, type TEXT,  -- 'counter' | 'gauge'
           unit TEXT, description TEXT,
           scene_id TEXT, node_id TEXT, plugin_id TEXT, plugin_version TEXT)  -- '' where a label doesn't apply
  samples (time INTEGER,                    -- Unix time, seconds
           series_id INTEGER REFERENCES series (id), value REAL,
           PRIMARY KEY (series_id, time))
  metrics -- view: time, metric, type, unit, scene_id, node_id, plugin_id, plugin_version, value
  ```

  For example `SELECT datetime(time, 'unixepoch'), value FROM metrics WHERE metric = 'flwrs.node.queue.depth' AND node_id = '…' ORDER BY time`. Counters restart at zero when their scene restarts.

## Traces

A trace follows one event: which nodes it went through, how long it waited and took, and what failed, with the plugins' own steps inside. Traces go to an OpenTelemetry collector with `[telemetry.traces]`, for a sample of the events, and continue a caller's W3C `traceparent`: see [configuration](configuration.md#telemetrytraces).

## Logs

The server logs to the console, to rotating files or to syslog ([`[logging]`](configuration.md#logging)). What plugins log, and what they write to stdout and stderr, goes into the same log, tagged with their scene and node. A node's last 500 records are also in its *Logs* tab.

## Backing up

With SQLite stores, everything the server keeps is in files: the main database (`[db.main] filename`), uploads (`[director] files_dir`), plugin packages (`[plugins] dir`), nodes' folders with their plugins' state (`nodes_dir`) and queue files (`spool_dir`). Stop the server and copy them, together with its config. With a database, use its own backup tools, and copy the folders.

Single scenes are easier to keep as [exported files](scenes.md#moving-scenes-between-servers).

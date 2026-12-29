// One scene in the management API: what the scene view shows (its stream's
// events) and the draft calls the Layout tab makes. Every edit goes to the
// scene's draft (started on the first edit); submit commits it to live.

import type { Partitioning, Replicas, SceneMode, SlotFigures, SlotHost, SlotRange } from './slots';
import { idBatches, type Paged } from './paging';
import { api } from './api';
import type { NodeDevice, NodeThreads, SceneGroup } from './groups';
import type { SceneState } from './scenes';

export type NodeType = 'SOURCE' | 'TRANSFORM' | 'SINK';
export type Change = 'unchanged' | 'added' | 'changed' | 'removed';
export type Conflict = 'changed_both' | 'removed_live' | 'changed_live';

export interface Position {
  x: number;
  y: number;
}

export interface SceneDefaults {
  durable?: boolean;
  /** The store node queues keep their events in, unless one is set for their kind. */
  queue_store?: string;
  /** Spill queues' store (a database or file store). */
  spill_queue_store?: string;
  /** Durable queues' store (hot scenes). */
  durable_queue_store?: string;
  /** Cool scenes' shared queues' store. */
  cool_queue_store?: string;
  remote_auth?: 'token' | 'mtls';
  require_tls?: boolean;
  /** Cluster mode: automatic rebalancing may move the scene when a move loses what nodes keep in their folders. */
  allow_lossy_moves?: boolean;
  /** Cluster mode: how long a drain-move waits for the scene's queues to empty (`30s`, `5m`). */
  drain_timeout?: string;
  /** The share of new traces recorded, 0 to 1 (`[telemetry.traces]`). */
  trace_sample_rate?: number;
  /** Cluster mode: names other scenes' placement groups refer to. */
  tags?: string[];
  /** Cluster mode: how the scene runs: whole on its hosts (`hot`), or each node as replicas (`cool`). */
  mode?: SceneMode;
  /** Cluster mode, a cool scene: its nodes' replicas, for nodes that don't set theirs. */
  replicas?: Replicas;
  /** Cluster mode: its events hashed into slots spread over several hosts. */
  partitioning?: Partitioning;
  /** Kept as they are (not edited in the settings dialog). */
  [other: string]: unknown;
}

export interface Scene {
  id: string;
  name: string;
  enabled: boolean;
  max_hops: number | null;
  defaults: SceneDefaults;
  /** Left out by servers without groups. */
  groups?: SceneGroup[];
  /** Who keeps the scene from outside (e.g. `kubernetes:apps/orders`): it can't be changed here. */
  managed_by?: string;
  revision: number;
  create_time: number;
  update_time: number;
}

/** A node (`Node` on the server). */
export interface GraphNode {
  id: string;
  scene_id: string;
  name: string | null;
  type: NodeType;
  plugin_id: string;
  plugin_version: string | null;
  config: Record<string, unknown>;
  has_token: boolean;
  launch_args_secrets: Record<string, boolean>;
  position: Position | null;
  /** Where the inner nodes of its graph settings sit: setting → inner node → position. */
  inner_layout?: Record<string, Record<string, Position>>;
  create_time: number;
  update_time: number;
  /** On a save: what it has to say about the change (e.g. the node's state starting over elsewhere). */
  warnings?: string[];
}

/** An edge mapping (`MappingSpec` on the server). */
export interface Mapping {
  /** Only events meeting it go along the edge (checked before the filter). */
  when?: Condition;
  mode?: 'merge' | 'replace';
  /** Lua returning whether the event goes on. */
  filter?: { lua: string };
  rules?: MappingRule[];
  /** Lua returning the whole output (instead of rules). */
  script?: { lua: string };
  /** Limits for the mapping's Lua. */
  lua?: { max_instructions?: number; timeout_ms?: number; max_memory_bytes?: number };
}

export type ConditionOp =
  | 'eq'
  | 'ne'
  | 'gt'
  | 'gte'
  | 'lt'
  | 'lte'
  | 'in'
  | 'not_in'
  | 'contains'
  | 'starts_with'
  | 'ends_with'
  | 'matches'
  | 'exists'
  | 'missing';

/** A mapping's condition: exactly one of all / any / not, or a comparison. */
export interface Condition {
  all?: Condition[];
  any?: Condition[];
  not?: Condition;
  field?: string;
  op?: ConditionOp;
  value?: unknown;
}

/** A data format of a decode / encode rule (JSON and the text encodings of bytes always; the rest need the server's `mapping-formats` feature). */
export type Codec = 'json' | 'yaml' | 'msgpack' | 'csv' | 'xml' | 'base64' | 'base64url' | 'hex';

/** A copy rule's hash. */
export type HashAlgorithm = 'sha256' | 'sha384' | 'sha512' | 'crc32' | 'xxh64' | 'xxh3_64';

/** One rule: a `target` path and exactly one of source / value / lua / template / delete (copies may decode or encode). */
export interface MappingRule {
  template?: string;
  target: string;
  source?: string;
  value?: unknown;
  lua?: string;
  delete?: boolean;
  decode?: Codec;
  encode?: Codec;
  /** With a source: its digest (STRING target: hex unless `encode` is base64 / base64url / hex; BYTES: the digest; an integer: a checksum). */
  hash?: HashAlgorithm;
}

/** A payload schema field, as the mapping test returns it. */
export interface SchemaField {
  key: string;
  type: string;
  description?: string;
  content_type?: string;
  element?: SchemaField;
  fields?: SchemaField[];
}

export type TestOutcome =
  | { outcome: 'output'; payload: Record<string, unknown> }
  | { outcome: 'filtered' }
  | { outcome: 'error'; message: string };

export interface MappingTest {
  source: SchemaField[] | null;
  target: SchemaField[] | null;
  problems: string[];
  result: TestOutcome | null;
}

/** An edge (`Edge` on the server). */
export interface GraphEdge {
  id: string;
  scene_id: string;
  name: string | null;
  source_node_id: string;
  target_node_id: string;
  mapping: Mapping | null;
  /** Where the edge's box sits (the point it passes through); `null` = routed by the editor. */
  via: Position | null;
  create_time: number;
  update_time: number;
}

export type WhenFull = 'block' | 'drop_newest' | 'drop_oldest';

/** A receiving node's inbound queue, as the director sets it up. */
export interface NodeQueue {
  kind: 'memory' | 'spill' | 'durable' | 'shared';
  when_full: WhenFull;
}

export interface DraftNode extends GraphNode {
  change: Change;
  conflict: Conflict | null;
  /** What differs from live: `name`, `plugin`, `config.<key>`, `uploads`. */
  parts: string[];
  uploads: Upload[];
}

export interface DraftEdge extends GraphEdge {
  change: Change;
  conflict: Conflict | null;
  parts: string[];
}

export interface Draft {
  scene_id: string;
  base_revision: number;
  live_revision: number;
  behind: boolean;
  has_changes: boolean;
  settings: {
    name: string;
    max_hops: number | null;
    defaults: SceneDefaults;
    groups?: SceneGroup[];
    change: Change;
    conflict: Conflict | null;
  };
  nodes: DraftNode[];
  edges: DraftEdge[];
  conflicts: string[];
  /** What undo would take back / redo make again; `null` = nothing. */
  undo: string | null;
  redo: string | null;
  /** A submit its pre-flight check held back; live is unchanged. */
  submit: DraftSubmit | null;
  create_time: number;
  update_time: number;
}

export interface DraftSubmit {
  state: 'WAITING' | 'FAILED';
  message: string | null;
  problems: PreflightIssue[];
  submit_time: number | null;
  retry: { attempt: number; max_attempts: number; next_attempt_time: number | null } | null;
}

export interface Check {
  launchable: boolean;
  problems: string[];
  warnings: string[];
  /** By node id: the core count each local node that takes one gets, and from where. */
  threads?: Record<string, NodeThreads>;
  /** By node id: the devices each local node claims. */
  devices?: Record<string, NodeDevice[]>;
  /** By node id: what each node's settings reserve (resolved; left out by older servers). */
  reservations?: Record<string, DeclaredResource[]>;
}

/** A resource a node holds exclusively: a device, a local path (absolute) or a remote location (a URL). */
export interface Resource {
  type: 'device' | 'path' | 'location';
  /** Devices: what sort (`camera`). */
  class?: string;
  key: string;
}

/** A resource a node's settings reserve, and the setting it comes from. */
export interface DeclaredResource extends Resource {
  field: string;
}

/** `camera "default"`, `path /data/in`. */
export function describeResource(r: Resource): string {
  return r.type === 'device' ? `${r.class ?? 'device'} "${r.key}"` : r.key;
}

/** The `scene` event. */
export interface SceneView {
  scene: Scene;
  nodes: GraphNode[];
  edges: GraphEdge[];
  check: Check;
  draft: Draft | null;
  draft_check: Check | null;
  /** Receiving nodes' queues (live graph), by node id. */
  queues: Record<string, NodeQueue>;
  draft_queues: Record<string, NodeQueue> | null;
}

export type NodeState =
  | 'LAUNCHING'
  | 'WAITING'
  | 'RUNNING'
  | 'DISCONNECTED'
  | 'UNHEALTHY'
  | 'STOPPING'
  | 'STOPPED'
  | 'FAILED';

/** One replica of a cool scene's node, as its instance reports it. */
export interface ReplicaReport {
  instance_id: string;
  status: NodeReport['status'];
  counters: NodeReport['counters'];
}

export interface NodeReport {
  node_id: string;
  plugin_id: string;
  plugin_version: string;
  status: { state: NodeState; launches: number; failed_launches: number; pid: number | null; last_error: string | null };
  /** `injected`: events injected as the node's (left out by older servers). */
  counters: {
    emitted: number;
    received: number;
    dropped: number;
    mapping_errors: number;
    restarts: number;
    injected?: number;
    /** Events not queued for the node: it had their idempotency key before. */
    deduplicated?: number;
    /** Bytes of the events produced / handed to the plugin (encoded event bodies). */
    emitted_bytes?: number;
    received_bytes?: number;
  };
  /** A local node's plugin process tree, as last sampled (cores' worth of CPU, resident memory). */
  usage?: { cpu_cores: number; memory_bytes: number } | null;
  queue: QueueStats | null;
  dropped_hops: number;
  mapping_errors: number;
  /** What the node holds: from its settings, and asked for while running (left out by older servers). */
  reservations?: { declared: DeclaredResource[]; requested: Resource[] };
  /** The node's event log, while its plugin runs with one (a debug sink). */
  event_log?: { text_search: boolean } | null;
  /** A tunnel end's id and counters (a sink's: published, nobody listening, sources running). */
  tunnel?: TunnelReport | null;
  /** A cool scene's node in a cluster: each instance's replica (`status` is the first running one's, `counters` theirs added up). */
  replicas?: ReplicaReport[];
  /** A cool scene's node in a cluster: the replicas placed for it (autoscaling's choice; more than run while it scales up). */
  replicas_wanted?: number;
  link: {
    heartbeats: { last_rtt_ms: number | null; answered: number; missed: number; unexpected: number };
    connections: {
      accepted: number;
      rejected: number;
      replaced: number;
      closed_by_plugin: number;
      timed_out: number;
      io_errors: number;
      protocol_violations: number;
    };
  };
}

export interface QueueStats {
  len: number;
  bytes: number;
  queued: number;
  delivered: number;
  dropped_oversized: number;
  dropped_full: number;
  dropped_timeout: number;
  dropped_budget: number;
  evicted: number;
  spill: boolean;
  durable: boolean;
  /** A cool scene's node in a cluster: the queue its replicas share (`len`: every replica's waiting events). */
  shared?: boolean;
  spilling: boolean;
  disk_len: number;
  disk_bytes: number;
  dropped_disk_error: number;
  blocked_ms: number;
  in_flight: number;
  redelivered: number;
  nacked: number;
  dead_lettered: number;
}

/** The `status` event. */
export interface SceneStatusEvent {
  time: number;
  state: SceneState;
  errors: string[];
  max_hops: number | null;
  nodes: NodeReport[];
  /** The last pre-flight check's problems (`WAITING`, `FAILED`). */
  preflight: PreflightIssue[];
  /** Where the retries stand (`WAITING`). */
  preflight_retry: { attempt: number; max_attempts: number; next_attempt_time: number | null } | null;
  /** An update the running scene couldn't take: it keeps its previous graph. */
  failed_update: { errors: string[]; problems: PreflightIssue[]; fail_time: number } | null;
  /** Cluster mode: leaving this instance by a drain-move (ingest stopped while its queues empty). */
  drain?: { start_time: number; deadline_time: number; pending: number };
  /** A partitioned scene: its slots on the instance that answered, and events forwarded between its hosts. */
  partition?: {
    slots: number;
    here: SlotRange[];
    /** Slots being handed over to their next hosts now. */
    handing_over: SlotRange[];
    /** Ranges handed over, and how many of those at their timeout. */
    handovers: number;
    handover_timeouts: number;
    forwarded: number;
    arrived: number;
    /** Its slots here, slot by slot. */
    figures?: SlotFigures;
  };
  /** Cluster mode: the instance running the scene, which answered. */
  answered_by?: string | null;
  /** A partitioned scene: its slots on each host (in cluster mode as each last reported them). */
  slot_hosts?: SlotHost[];
}

export interface PreflightIssue {
  node_id: string;
  message: string;
  retryable: boolean;
}

/** `POST …/preflight`: what the nodes' checks found on this machine. */
export interface PreflightRun {
  ok: boolean;
  permanent: boolean;
  nodes: {
    node_id: string;
    plugin_id: string;
    checked: boolean;
    skipped: string | null;
    problems: { message: string; retryable: boolean }[];
    warnings: string[];
  }[];
}

/** Runs the scene's pre-flight checks (of its draft, if asked); starts nothing. */
export function runPreflight(sceneId: string, draft: boolean): Promise<PreflightRun> {
  const query = draft ? '?draft=true' : '';
  return api<PreflightRun>(`/scenes/by-id/${encodeURIComponent(sceneId)}/preflight${query}`, { method: 'POST' });
}

/** A registered plugin (`PluginInfo`). */
export interface Plugin {
  id: string;
  name: string;
  version: string;
  type: NodeType;
  description: string | null;
  ui: { icon: boolean; categories: string[]; color: string | null; docs: boolean } | null;
  /** Launch args the plugin's configurator sets (local nodes). */
  configured_fields: string[];
  /** Whether a node's `runtime.threads` reaches the plugin. */
  takes_threads: boolean;
  /** Where a source's nodes run in a scene spread over instances when they don't say. */
  partitioning: 'one_host' | 'every_host' | 'filtered';
  /** With `filtered`: the kinds of key it can filter by. */
  filter_keys?: ('fields' | 'template')[];
  /**
   * What a node gets for each run-time setting it leaves out, shaped like a
   * node's `runtime` (manifest, else built-in, else the server's). Absent:
   * `queue.when_full` (block; drop newest on a cycle), `queue.durable` (the
   * scene's default, else off), `max_restarts` (5 until a critical or just-updated node first runs, otherwise no limit; -1 = try forever), `threads` (the
   * plugin decides).
   */
  node_defaults: Record<string, unknown>;
  has_launch_args_schema: boolean;
  /** A remote plugin definition: nothing runs here, its nodes are remote. */
  remote_only: boolean;
  installed: boolean;
}

export interface Upload {
  name: string;
  sha256: string;
  size: number;
  create_time: number;
}

const scene = (id: string) => `/scenes/by-id/${encodeURIComponent(id)}`;
const draft = (id: string) => `${scene(id)}/draft`;
const part = (s: string) => encodeURIComponent(s);

/** A page of the plugins (`offset`, `limit`, `q`): the palette's. */
export const pluginPage = (params: string) => api<{ plugins: Plugin[] } & Paged>(`/plugins?${params}`);
/** The plugins named (the ones there are): the canvas' nodes'. */
export async function pluginsByIds(ids: string[]): Promise<Plugin[]> {
  const pages = await Promise.all(idBatches(ids).map((b) => api<{ plugins: Plugin[] }>(`/plugins?ids=${b.map(encodeURIComponent).join(',')}`)));
  return pages.flatMap((p) => p.plugins);
}
export const pluginIconUrl = (id: string) => `/api/plugins/by-id/${part(id)}/ui/icon`;

/** A package file the launch-args schema names (text), cached per plugin version; `null` if it can't be had. */
const schemaFileCache = new Map<string, Promise<string | null>>();
function getSchemaFile(kind: 'definitions' | 'templates' | 'graph-catalogs', pluginId: string, version: string, path: string): Promise<string | null> {
  const key = `${kind}:${pluginId}@${version}:${path}`;
  if (!schemaFileCache.has(key)) {
    const url = `/api/plugins/by-id/${part(pluginId)}/${kind}/${path.split('/').map(part).join('/')}`;
    schemaFileCache.set(
      key,
      fetch(url, { credentials: 'same-origin' })
        .then((r) => (r.ok ? r.text() : null))
        .catch(() => null),
    );
  }
  return schemaFileCache.get(key)!;
}

/** A code field's LuaCATS definitions file (`x-flwrs-code` `definitions`). */
export const getDefinitions = (pluginId: string, version: string, path: string) => getSchemaFile('definitions', pluginId, version, path);

/** A field's template (`x-flwrs-template`): what an empty field is filled with. */
export const getTemplate = (pluginId: string, version: string, path: string) => getSchemaFile('templates', pluginId, version, path);

/** A graph setting's catalog (`x-flwrs-graph`), as text. */
export const getGraphCatalog = (pluginId: string, version: string, path: string) => getSchemaFile('graph-catalogs', pluginId, version, path);

/** The payload schemas a node of the plugin has with these launch args. */
export const getNodeSchemas = (pluginId: string, launchArgs: unknown) =>
  api<{ in: SchemaField[] | null; out: SchemaField[] | null }>(`/plugins/by-id/${part(pluginId)}/node-schemas`, {
    method: 'POST',
    json: { launch_args: launchArgs ?? {} },
  });

export const getPlugin = (id: string) => api<Plugin>(`/plugins/by-id/${part(id)}`);
export const getLaunchArgsSchema = (id: string) => api<Record<string, unknown>>(`/plugins/by-id/${part(id)}/launch-args-schema`);

/** Replaces a node in the draft (its secrets: left out = kept, `null` = cleared). */
export const updateDraftNode = (
  id: string,
  nodeId: string,
  body: { name: string | null; plugin_id: string; config: Record<string, unknown> },
  group?: UndoGroup,
) => api<GraphNode>(`${draft(id)}/nodes/by-id/${part(nodeId)}`, { method: 'PUT', json: body, headers: undoHeaders(group) });

/** A node's uploads: the draft's (if the scene has one) or live's. */
export const listUploads = (id: string, nodeId: string, inDraft: boolean) =>
  api<Upload[]>(`${inDraft ? draft(id) : scene(id)}/nodes/by-id/${part(nodeId)}/uploads`);
export const putUpload = (id: string, nodeId: string, name: string, file: Blob) =>
  api<Upload>(`${draft(id)}/nodes/by-id/${part(nodeId)}/uploads/${part(name)}`, {
    method: 'PUT',
    body: file,
    headers: { 'Content-Type': 'application/octet-stream' },
  });
export const deleteUpload = (id: string, nodeId: string, name: string) =>
  api<null>(`${draft(id)}/nodes/by-id/${part(nodeId)}/uploads/${part(name)}`, { method: 'DELETE' });
export const uploadContentUrl = (id: string, nodeId: string, name: string, inDraft: boolean) =>
  `/api${inDraft ? draft(id) : scene(id)}/nodes/by-id/${part(nodeId)}/uploads/${part(name)}/content`;

/** Requests in one undo group are one undo step (named by `label`). */
export interface UndoGroup {
  group: string;
  label?: string;
}
const undoHeaders = (g?: UndoGroup): Record<string, string> =>
  g ? { 'X-Flwrs-Undo-Group': g.group, ...(g.label ? { 'X-Flwrs-Undo-Label': g.label } : {}) } : {};

export const createDraftNode = (
  id: string,
  body: { plugin_id: string; name?: string | null; position: Position; config?: Record<string, unknown> },
  group?: UndoGroup,
) => api<GraphNode>(`${draft(id)}/nodes`, { method: 'POST', json: body, headers: undoHeaders(group) });

export const undoDraft = (id: string) => api<{ step: string; draft: Draft }>(`${draft(id)}/undo`, { method: 'POST' });
export const redoDraft = (id: string) => api<{ step: string; draft: Draft }>(`${draft(id)}/redo`, { method: 'POST' });
/** Runs a draft node's configurator again (on its settings as saved). */
export const configureDraftNode = (id: string, nodeId: string) =>
  api<GraphNode>(`${draft(id)}/nodes/by-id/${part(nodeId)}/configure`, { method: 'POST' });

export const removeDraftNode = (id: string, nodeId: string) =>
  api<null>(`${draft(id)}/nodes/by-id/${part(nodeId)}`, { method: 'DELETE' });
export const restoreDraftNode = (id: string, nodeId: string) =>
  api<unknown>(`${draft(id)}/nodes/by-id/${part(nodeId)}/restore`, { method: 'POST' });

export const createDraftEdge = (
  id: string,
  source: string,
  target: string,
  extra: { name?: string | null; mapping?: Mapping | null } = {},
  group?: UndoGroup,
) =>
  api<GraphEdge>(`${draft(id)}/edges`, {
    method: 'POST',
    json: { source_node_id: source, target_node_id: target, ...extra },
    headers: undoHeaders(group),
  });
export const removeDraftEdge = (id: string, edgeId: string) =>
  api<null>(`${draft(id)}/edges/by-id/${part(edgeId)}`, { method: 'DELETE' });
export const restoreDraftEdge = (id: string, edgeId: string) =>
  api<unknown>(`${draft(id)}/edges/by-id/${part(edgeId)}/restore`, { method: 'POST' });

/** The scene's settings in the draft; `groups` left out = kept. */
export const updateDraftSettings = (
  id: string,
  body: { name: string; max_hops: number | null; defaults: SceneDefaults; groups?: SceneGroup[] },
  group?: UndoGroup,
) => api<Draft>(`${draft(id)}/settings`, { method: 'PUT', json: body, headers: undoHeaders(group) });
export const discardDraft = (id: string) => api<null>(draft(id), { method: 'DELETE' });
export const rebaseDraft = (id: string) =>
  api<{ taken_live: string[]; conflicts: string[]; dropped_edges: string[] }>(`${draft(id)}/rebase`, { method: 'POST' });
export const resolveConflict = (id: string, target: 'settings' | 'node' | 'edge', rowId: string | null, keep: 'draft' | 'live') =>
  api<unknown>(`${draft(id)}/resolve`, { method: 'POST', json: { target, id: rowId, keep } });
export const submitDraft = (id: string, baseRevision: number, disable: boolean) =>
  api<Scene>(`${draft(id)}/submit`, { method: 'POST', json: { base_revision: baseRevision, disable } });

/** Places nodes and edge boxes (live and draft alike; layout isn't a change). */
export const setLayout = (id: string, nodes: Record<string, Position | null>, edges: Record<string, Position | null> = {}) =>
  api<null>(`${scene(id)}/layout`, { method: 'PATCH', json: { nodes, edges } });

/** Places a graph setting's inner nodes (`null` forgets one). Layout: nothing else changes. */
export const setInnerLayout = (id: string, nodeId: string, field: string, places: Record<string, Position | null>) =>
  api<null>(`${scene(id)}/layout`, { method: 'PATCH', json: { inner: { [nodeId]: { [field]: places } } } });

/** What a node's configurator says about the uploads these launch args name; nothing is stored. */
export const describeNode = (id: string, nodeId: string, draft: boolean, launchArgs: Record<string, unknown>) =>
  api<{ values: Record<string, unknown> | null }>(`${scene(id)}/nodes/by-id/${part(nodeId)}/describe?draft=${draft}`, {
    method: 'POST',
    json: { launch_args: launchArgs },
  });

/** Replaces an edge in the draft. */
export const updateDraftEdge = (
  id: string,
  edgeId: string,
  body: { name: string | null; source_node_id: string; target_node_id: string; mapping: Mapping | null },
) => api<GraphEdge>(`${draft(id)}/edges/by-id/${part(edgeId)}`, { method: 'PUT', json: body });

/** Tries a mapping between two nodes (the draft's, else live's) on a sample payload. */
export const testMapping = (
  id: string,
  body: { source_node_id: string; target_node_id: string; mapping: Mapping | null; payload?: Record<string, unknown> },
) => api<MappingTest>(`${scene(id)}/mapping/test`, { method: 'POST', json: body });

/** Drops every queued event of the scene's nodes, or of one node. */
export const purgeSpool = (id: string, nodeId?: string) =>
  api<{ purged_events: number }>(nodeId ? `${scene(id)}/nodes/by-id/${part(nodeId)}/spool` : `${scene(id)}/spool`, { method: 'DELETE' });

/** A check's messages that name a node (`node <id>`) or an edge's ends. */
export function messagesFor(messages: string[], nodeId: string): string[] {
  return messages.filter((m) => m.includes(`node ${nodeId}`));
}

export function edgeMessages(messages: string[], source: string, target: string): string[] {
  return messages.filter((m) => m.startsWith(`edge ${source} → ${target}`));
}

// ---- inject: events sent into the running scene as a node's ----

/** When a preset repeats: `every_ms`, or `cron` (+ `timezone`, default the server's). */
export interface InjectRepeat {
  every_ms?: number;
  cron?: string;
  timezone?: string;
  /** Off: kept, nothing sent. Default on. */
  enabled?: boolean;
}

/** A saved inject (`config.inject[]`): set values (`payload`) or a script (`lua`). */
export interface InjectPreset {
  name: string;
  payload?: Record<string, unknown>;
  lua?: string;
  repeat?: InjectRepeat;
}

/** How an injected event was routed, edge by edge. */
export interface InjectReport {
  payload: Record<string, unknown>;
  targets: number;
  queued: number;
  filtered: number;
  /** Targets that had an event with its idempotency key before. */
  duplicates?: number;
  dropped: number;
  mapping_errors: number;
  stored: boolean;
}

/** Sends an event into the running scene as `nodeId`'s: one of `payload`, `lua`, `preset`. */
export const injectEvent = (
  id: string,
  nodeId: string,
  body: { payload: Record<string, unknown> } | { lua: string } | { preset: string },
) => api<InjectReport>(`${scene(id)}/nodes/by-id/${part(nodeId)}/inject`, { method: 'POST', json: body });

/** A node's saved presets. */
export function presetsOf(config: Record<string, unknown> | undefined): InjectPreset[] {
  const list = config?.inject;
  return Array.isArray(list) ? (list as InjectPreset[]) : [];
}

/** Whether a node has a preset that repeats now (its canvas mark). */
export const repeats = (config: Record<string, unknown> | undefined) =>
  presetsOf(config).some((p) => p.repeat && p.repeat.enabled !== false);

/** A repeat in words. */
export function describeRepeat(r: InjectRepeat): string {
  if (r.every_ms !== undefined) {
    const ms = r.every_ms;
    const every = ms % 60_000 === 0 ? `${ms / 60_000} min` : ms % 1000 === 0 ? `${ms / 1000} s` : `${ms} ms`;
    return `every ${every}`;
  }
  return `cron ${r.cron ?? '?'}${r.timezone ? ` (${r.timezone})` : ''}`;
}

/** A tunnel node's report (`NodeReport.tunnel`). */
export interface TunnelReport {
  broadcast_id: string;
  /** `push` or `log`. */
  transport: string;
  /** A push sink's sources running here. */
  subscribers: number;
  /** A sink's: handed on, or appended to its log. */
  published: number;
  /** A push sink's: with nobody listening. */
  unsubscribed: number;
  /** A log's newest event (a sink's: appended; a source's: seen). */
  last_seq?: number;
  /** A log source's place: the last event it routed and confirmed. */
  position?: number;
  /** A log source's: events the log dropped (retention) before it read them. */
  skipped: number;
  /** A push sink in a cluster: subscribers not running here, with what waits for each. */
  held?: { scene_id: string; node_id: string; instance_id?: string; queued: number; sent: number }[];
}

// Cluster mode in the web UI: whether this server is a cluster instance
// (read once from `/server/info`), the instances feed's types
// (`GET /api/cluster/stream`) and draining.

import type { HostSlots, SceneMode, SlotRange } from './slots';
import { api } from './api';
import { getInfo } from './server';
import type { Capacity, InstanceLoad } from './load';
import type { InstanceOverview, Rates } from './overview';
import type { Paged } from './paging';
import type { Taint } from './placement';

/** `instanceId`: this instance's id in cluster mode, else null (or not known yet). */
export const cluster = $state<{ instanceId: string | null; known: boolean }>({ instanceId: null, known: false });

let loading: Promise<void> | null = null;

/** Reads whether this is a cluster instance, once. */
export function loadCluster(): Promise<void> {
  loading ??= getInfo()
    .then((info) => {
      cluster.instanceId = info.instance_id;
      cluster.known = true;
    })
    .catch(() => {
      // Asked again next time.
      loading = null;
    });
  return loading;
}

export type MemberState = 'starting' | 'waiting' | 'active' | 'draining' | 'leaving' | 'left';

/** This instance as it sees itself. */
export interface ClusterStatus {
  instance_id: string;
  incarnation: string;
  state: MemberState;
  backbone_ok: boolean;
  assigner: boolean;
  assigner_epoch: number | null;
  scenes: number;
  members_alive: number;
  waiting_on: string | null;
}

export interface Issue {
  /** Its id, for closing it. */
  id: number;
  instance_id: string;
  incarnation: string;
  kind: string;
  message: string;
  first_time: string;
  last_time: string;
  count: number;
  resolve_time: string | null;
}

export interface Instance {
  id: string;
  incarnation: string;
  /** `joining`, `active`, `draining` or `left`. */
  state: string;
  alive: boolean;
  addresses: Record<string, string>;
  labels: Record<string, string>;
  capabilities: Record<string, unknown>;
  join_time: string;
  heartbeat_time: string;
  heartbeat_age_ms: number;
  assigner: boolean;
  issues: Issue[];
  /** Scenes the assigner placed on it. */
  scenes_assigned: number;
  /** Scenes whose lease it holds (it runs them). */
  scenes_running: number;
  /** What it runs against its capacity (null: gone, or it advertises none). */
  load: InstanceLoad | null;
  /** How old its last status report is (ms; instances write one every 10 s); absent before its first. */
  report_age_ms?: number;
  /** Its taints in effect, and whether they were set through the API or come from its config. */
  taints: Taint[];
  taints_from: 'set' | 'config';
}

/** The capacity an instance advertises. */
export const capacityOf = (i: Instance) => (i.capabilities.capacity as Capacity | undefined) ?? null;

/** An instance's page. */
export const instancePath = (id: string) => `/cluster/instances/by-id/${encodeURIComponent(id)}`;

/** An instance's state as a badge. */
export function stateOf(i: Instance): { label: string; tone: string } {
  if (i.state === 'left') return { label: 'left', tone: '' };
  if (!i.alive) return { label: 'not responding', tone: 'danger' };
  if (i.state === 'draining') return { label: 'draining', tone: 'warn' };
  if (i.state === 'active') return { label: 'active', tone: 'ok' };
  return { label: i.state, tone: '' };
}

/** How long ago, in words. */
export function age(ms: number): string {
  if (ms < 1000) return 'just now';
  const s = Math.round(ms / 1000);
  if (s < 120) return `${s} s ago`;
  const m = Math.round(s / 60);
  return m < 120 ? `${m} min ago` : `${Math.round(m / 60)} h ago`;
}

export interface Holder {
  owner: string;
  incarnation: string;
  epoch: number;
  expire_in_ms: number;
}

/** Where a scene is placed and where it runs (`GET /api/cluster/placements`). */
export interface Placement {
  scene_id: string;
  scene_name: string | null;
  /** Enabled: the assigner has a row for it; false: only its lease is left, while its owner stops it. */
  assigned: boolean;
  instance_id: string | null;
  problem: string | null;
  assign_time: string | null;
  running_on: string | null;
  /** Where an operator pinned it (kept there while it can run there). */
  pin?: Target | null;
  /** The pin holds it: while its target can't run it, it runs nowhere. */
  pin_held?: boolean;
  /** What it costs, and that against the capacity of the instance running it (null until measured). */
  load: InstanceLoad | null;
  /** What moving it would lose, as its last check found (absent until checked). */
  mobility?: SceneMobility | null;
  /** How it runs (null when the server doesn't know the scene). */
  mode?: SceneMode | null;
  /** The slot map: the instances running it and their slots. */
  hosts?: HostSlots[];
  /** A cool scene: where each node's replicas run (a keyed node's partitions too). */
  replicas?: NodeReplicas[];
}

/** Where a cool scene's node runs its replicas. */
export interface NodeReplicas {
  node_id: string;
  instances: string[];
  partitions?: HostSlots[];
  /** A tunnel node: on one instance at a time. */
  single?: boolean;
}

/** Where an operator sends a scene: an instance, or any instance meeting `requires` (exactly one of the two). */
export interface Target {
  instance?: string;
  requires?: Requires;
}

/** What a group's instances must have (a plugin target's `requires`). */
export interface Requires {
  labels?: Record<string, string>;
  accelerators?: Record<string, string>;
  libraries?: Record<string, string>;
  os?: string;
  arch?: string;
  libc?: { name: string; min?: string };
  cpu_features?: string[];
}

/** A target as text: `node-2`, or `zone=a, cuda 12`. */
export function describeTarget(t: Target): string {
  if (t.instance) return t.instance;
  const r = t.requires ?? {};
  const versions = Object.entries({ ...r.accelerators, ...r.libraries }).map(([k, v]) => (v === '*' ? k : `${k} ${v}`));
  return [
    ...Object.entries(r.labels ?? {}).map(([k, v]) => `${k}=${v}`),
    ...versions,
    ...[r.os, r.arch, r.libc && [r.libc.name, r.libc.min].filter(Boolean).join(' ')].filter((x): x is string => !!x),
    ...(r.cpu_features ?? []),
  ].join(', ');
}

/** What moving a scene to another instance would lose (`scene/mobility.rs`). */
export interface SceneMobility {
  /** lossless; drainable: delivered first by a drain-move; lossy: state in node folders. */
  mobility: 'lossless' | 'drainable' | 'lossy';
  /** Automatic rebalancing may move it (nothing lossy, or allowed). */
  may_rebalance: boolean;
  nodes?: { node_id: string; name?: string; mobility: 'drainable' | 'lossy'; reasons: string[]; allowed: boolean }[];
}

/** A scene's mobility as one line: what a move would lose, by node. */
export function describeMobility(m: SceneMobility): string {
  const nodes = (m.nodes ?? []).map((n) => `${n.name ?? n.node_id}: ${n.reasons.join('; ')}${n.mobility === 'lossy' ? (n.allowed ? ' (allowed)' : ' (not allowed)') : ''}`);
  return nodes.length ? nodes.join('\n') : 'A move loses nothing.';
}

export interface LocationRow {
  scene_id: string;
  node_id: string;
  location: string;
  requested: boolean;
  instance_id: string;
}

/** The `instances` event: a page of them (`GET /api/cluster/instances`). */
export interface Instances extends Paged {
  self: ClusterStatus;
  version: number;
  assigner: Holder | null;
  instances: Instance[];
}

/** The `placements` event (`GET /api/cluster/placements`). */
export interface Placements extends Paged {
  placements: Placement[];
}

/** The `issues` event (`GET /api/cluster/issues`). */
export interface Issues extends Paged {
  issues: Issue[];
}

/** One of an instance's scenes: its placement, and its state as the instance reports it. */
export interface InstanceScene extends Placement {
  state: 'RUNNING' | 'WAITING' | 'FAILED' | 'STOPPED' | null;
  nodes: number;
  running_nodes: number;
}

/** The `instance` event (`GET /api/cluster/instances/by-id/{id}/stream`). */
export interface InstanceView {
  /** When its figures were taken: its last report's time (Unix ms). */
  time: number;
  instance: Instance;
  /** As it last reported itself (null: it hasn't). */
  overview: InstanceOverview | null;
  counts: { running: number; waiting: number; failed: number };
  /** Between its last two reports. */
  rates: Rates | null;
  scenes: { rows: InstanceScene[] } & Paged;
  planned: Move[];
  /** Newest first. */
  recent: Move[];
  scene_names: Record<string, string>;
}

const drainPath = (id: string) => `/cluster/instances/by-id/${encodeURIComponent(id)}/drain`;

export interface Drained {
  instance_id: string;
  state: string;
  scenes: number;
}

/** Drains an instance (its scenes move elsewhere), or takes it back. */
export const setDraining = (id: string, draining: boolean) =>
  api<Drained>(drainPath(id), { method: draining ? 'POST' : 'DELETE' });

/** An instance's taints now: set through the API, or its config's. */
export interface Tainted {
  instance_id: string;
  taints: Taint[];
  taints_from: 'set' | 'config';
}

/** Replaces an instance's taints (`null`: drops them, so its config's apply again). */
export const setTaints = (id: string, taints: Taint[] | null) =>
  api<Tainted>(`/cluster/instances/by-id/${encodeURIComponent(id)}/taints`, taints === null ? { method: 'DELETE' } : { method: 'PUT', json: { taints } });

/** Closes an open issue (someone dealt with it); its kind's next occurrence opens a new one. */
/** A refresh's outcome: the instances asked, and those that couldn't with why. */
export interface Refreshed {
  asked: string[];
  failed: Record<string, string>;
}

/**
 * Has an instance write its status now (instances write it every 10 s, and
 * what's shown of the others is read from the cluster database).
 */
export const refreshInstance = (id: string) =>
  api<Refreshed>(`/cluster/instances/by-id/${encodeURIComponent(id)}/refresh`, { method: 'POST' });

/** The same for every instance running a scene. */
export const refreshScene = (id: string) =>
  api<Refreshed>(`/cluster/scenes/by-id/${encodeURIComponent(id)}/refresh`, { method: 'POST' });

export const closeIssue = (id: number) =>
  api<{ id: number }>(`/cluster/issues/by-id/${id}/close`, { method: 'POST' });

/** `GET /cluster/instances`. */
/** A page of the instances (`offset`, `limit`, `q`, `alive`). */
export const getInstances = (params = '') => api<Instances>(`/cluster/instances${params ? `?${params}` : ''}`);

/** What an order to move a scene does (or would do: `dry_run`). */
export interface Ordered {
  scene_id: string;
  from: string | null;
  /** The same as `from`: it's there already. */
  to: string;
  pinned: boolean;
  held?: boolean;
  drains: boolean;
  warnings: string[];
  dry_run: boolean;
}

const scenePath = (id: string) => `/cluster/scenes/by-id/${encodeURIComponent(id)}`;

/** Orders a scene moved (kept there with `pin`, and only there with `hold`); `dryRun`: only says what would happen. */
export const moveScene = (id: string, target: Target, pin: boolean, dryRun = false, hold = false) =>
  api<Ordered>(`${scenePath(id)}/move`, { method: 'POST', json: { target, pin: pin || hold, hold, dry_run: dryRun } });

/** Drops a scene's pin; it stays where it runs. */
export const unpinScene = (id: string) => api<{ was_pinned: boolean }>(`${scenePath(id)}/pin`, { method: 'DELETE' });

/** What a rebalancing pass does (or would do: `dry_run`). */
export interface RebalancePass {
  moves: Move[];
  imbalance: Imbalance | null;
  threshold: number;
  dry_run: boolean;
  /** The moved scenes' names, by id. */
  scene_names: Record<string, string>;
}

/** One rebalancing pass now, its waits lifted; `dryRun`: only works the moves out. */
export const rebalanceNow = (dryRun: boolean) =>
  api<RebalancePass>(`/cluster/rebalance${dryRun ? '?dry_run=true' : ''}`, { method: 'POST' });

/** A move made or worked out: scenes and both instances' loads (largest shares) before and after. */
export interface Move {
  scenes: string[];
  /** Why: to even the load out, an operator's order, or back to where it's pinned. */
  cause: 'rebalance' | 'manual' | 'pin';
  from: string;
  to: string;
  from_before: number;
  from_after: number;
  to_before: number;
  to_after: number;
  /** It drains first. */
  drains: boolean;
  /** Given up if its drain runs out of time. */
  abandonable: boolean;
  /** Unix ms, for moves made. */
  time?: number;
  /** A partitioned scene's slots moving between two of its hosts; none: the whole scene. */
  slots?: SlotRange[];
}

export interface Imbalance {
  highest: string;
  highest_share: number;
  lowest: string;
  lowest_share: number;
  spread: number;
}

export interface RebalanceState {
  mode: 'auto' | 'suggest' | 'off';
  threshold: number;
  sustain_ms: number;
  cooldown_ms: number;
  max_moves: number;
  imbalance: Imbalance | null;
  over_since: number | null;
  sustained: boolean;
  planned: Move[];
  recent: Move[];
}

/** The rebalancer as the assigner last wrote it (`state` null before that). */
export interface RebalanceView {
  state: RebalanceState | null;
  age_ms: number | null;
  /** The names of the scenes in its moves, by id. */
  scene_names: Record<string, string>;
}

export const getRebalance = () => api<RebalanceView>('/cluster/rebalance');

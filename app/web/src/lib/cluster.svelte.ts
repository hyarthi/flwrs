// Cluster mode in the web UI: whether this server is a cluster instance
// (read once from `/server/info`), the instances feed's types
// (`GET /api/cluster/stream`) and draining.

import { api } from './api';
import { getInfo } from './server';
import type { Paged } from './paging';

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

const drainPath = (id: string) => `/cluster/instances/by-id/${encodeURIComponent(id)}/drain`;

export interface Drained {
  instance_id: string;
  state: string;
  scenes: number;
}

/** Drains an instance (its scenes move elsewhere), or takes it back. */
export const setDraining = (id: string, draining: boolean) =>
  api<Drained>(drainPath(id), { method: draining ? 'POST' : 'DELETE' });

/** Closes an open issue (someone dealt with it); its kind's next occurrence opens a new one. */
export const closeIssue = (id: number) =>
  api<{ id: number }>(`/cluster/issues/by-id/${id}/close`, { method: 'POST' });

/** `GET /cluster/instances`. */
/** A page of the instances (`offset`, `limit`, `q`, `alive`). */
export const getInstances = (params = '') => api<Instances>(`/cluster/instances${params ? `?${params}` : ''}`);

// Nodes' event logs (plugins such as the debug sink keep the events they
// receive): pages and streams, per node or merged across a scene.

import { api } from './api';

export interface EventEntry {
  node_id: string;
  log_seq: number;
  receive_time: number | null;
  event_id: string;
  trace_id: string;
  origin_node_id: string;
  hops: number;
  create_time: number | null;
  attempt: number;
  size: number;
  payload: unknown;
  payload_omitted: boolean;
}

export interface EventsPage {
  log_id: string;
  entries: EventEntry[];
  more: boolean;
}

export interface EventLogNode {
  node_id: string;
  name: string | null;
  text_search: boolean;
}

export interface SceneEventsPage {
  nodes: EventLogNode[];
  entries: EventEntry[];
  more: boolean;
  cursor: string | null;
  problems: string[];
}

export interface StreamEntries {
  node_id: string;
  log_id: string;
  entries: EventEntry[];
  missed: number;
}

export interface StreamNode {
  node_id: string;
  connected: boolean;
  log_id: string | null;
  text_search: boolean;
}

export interface StreamGap {
  node_id: string;
  after_seq: number;
}

/** Filters shared by pages and streams. */
export interface EventsFilter {
  text?: string;
  trace_id?: string;
  /** Scene-wide: only these nodes. */
  node_id?: string;
}

export interface PageQuery extends EventsFilter {
  order?: 'newest' | 'oldest';
  limit?: number;
  before_seq?: number;
  cursor?: string;
}

function query(params: object): string {
  const search = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) {
    if (v !== undefined && v !== null && v !== '') search.set(k, String(v));
  }
  const text = search.toString();
  return text ? `?${text}` : '';
}

const scene = (id: string) => `/scenes/by-id/${encodeURIComponent(id)}`;
const node = (id: string, nodeId: string) => `${scene(id)}/nodes/by-id/${encodeURIComponent(nodeId)}`;

export const nodeEvents = (sceneId: string, nodeId: string, q: PageQuery = {}) =>
  api<EventsPage>(`${node(sceneId, nodeId)}/events${query(q)}`);

export const sceneEvents = (sceneId: string, q: PageQuery = {}) => api<SceneEventsPage>(`${scene(sceneId)}/events${query(q)}`);

/** The stream's path (for `openStream`): a node's, or the scene's. */
export const eventsStreamPath = (sceneId: string, nodeId: string | null, f: EventsFilter = {}) =>
  `${nodeId ? node(sceneId, nodeId) : scene(sceneId)}/events/stream${query(f)}`;

/** An entry's key, unique across a scene's logs. */
export const entryKey = (e: EventEntry) => `${e.node_id}:${e.log_seq}`;

/** The payload as one line, cut. */
export function preview(e: EventEntry, max = 240): string {
  if (e.payload_omitted) return `(payload not kept, ${e.size} bytes)`;
  const text = JSON.stringify(e.payload);
  return text.length > max ? `${text.slice(0, max)}…` : text;
}

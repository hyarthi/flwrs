// Scene tunnels (`GET /api/tunnels`): the built-in tunnel sink and source,
// which carry events between scenes (or within one) by a broadcast id.
import { api } from './api';

export const TUNNEL_SINK = 'flwrs.tunnel-sink';
export const TUNNEL_SOURCE = 'flwrs.tunnel-source';

/** A node type built into the server (tunnels, the error catch): nothing to install, nothing remote. */
export const isBuiltin = (pluginId: string) => pluginId.startsWith('flwrs.');

export const isTunnel = (pluginId: string) => pluginId === TUNNEL_SINK || pluginId === TUNNEL_SOURCE;

export type TunnelEnd = {
  scene_id: string;
  scene_name: string;
  scene_enabled: boolean;
  node_id: string;
  node_name: string | null;
};

export type TunnelInfo = { broadcast_id: string; sinks: TunnelEnd[]; sources: TunnelEnd[] };

export const listTunnels = () => api<TunnelInfo[]>('/tunnels');

export const nodePath = (end: TunnelEnd) => `/scenes/by-id/${end.scene_id}/nodes/by-id/${end.node_id}`;

export const endLabel = (end: TunnelEnd) => `${end.node_name ?? end.node_id} in ${end.scene_name}`;

/** A broadcast id generated in the browser: a ULID (time-sortable, unique). */
export function newBroadcastId(): string {
  const alphabet = '0123456789ABCDEFGHJKMNPQRSTVWXYZ';
  let time = Date.now();
  let head = '';
  for (let i = 0; i < 10; i++) {
    head = alphabet[time % 32] + head;
    time = Math.floor(time / 32);
  }
  const random = crypto.getRandomValues(new Uint8Array(16));
  let tail = '';
  for (const b of random) tail += alphabet[b % 32];
  return head + tail;
}

/** The broadcast id a tunnel node's config names. */
export function broadcastIdOf(config: unknown): string | null {
  const args = (config as { launch_args?: { broadcast_id?: unknown } } | null)?.launch_args;
  return typeof args?.broadcast_id === 'string' && args.broadcast_id ? args.broadcast_id : null;
}

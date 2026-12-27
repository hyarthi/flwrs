// Which store a node's queue goes to, as the server picks it
// (`director/queue/picks.rs`): the setting for its kind of queue at the
// node, the scene, the server; else the umbrella `queue_store` at the node,
// the scene, the server.

/** A kind of queue that keeps its events in a store. */
export type StoreRole = 'spill' | 'durable' | 'cool';

/** The stores named at one level (a node, a scene, the server). */
export interface StorePicks {
  /** `queue_store`: the umbrella. */
  any?: string | null;
  spill?: string | null;
  durable?: string | null;
  cool?: string | null;
}

/** Backends that are message brokers: never a spill queue's store. */
export const BROKERS = ['nats', 'kafka'];

export const ROLES: { role: StoreRole; label: string; hint: string }[] = [
  { role: 'spill', label: 'Spill queues', hint: 'events past the memory limit (a database or file store, never a message broker)' },
  { role: 'durable', label: 'Durable queues', hint: 'events kept across restarts (a database, file store or message broker)' },
  { role: 'cool', label: 'Cool scenes’ shared queues', hint: 'cluster mode: a cool scene’s node queue, shared by its replicas (a database or message broker)' },
];

/** The store a queue of `role` uses. */
export function pickStore(role: StoreRole, node: StorePicks, scene: StorePicks, server: StorePicks): string {
  return node[role] || scene[role] || server[role] || node.any || scene.any || server.any || 'sqlite';
}

/** Whether a store may hold queues of `role` (by its backend). */
export function fits(role: StoreRole, backend: string): boolean {
  return role !== 'spill' || !BROKERS.includes(backend);
}

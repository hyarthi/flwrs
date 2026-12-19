// Loads in cluster mode: what scenes cost, and what share of an instance's
// capacity that is, per dimension (the server works both out).

export type Dimension = 'scenes' | 'nodes' | 'events' | 'bytes' | 'cpu' | 'memory';

/** What a scene costs, or several summed. */
export interface Load {
  nodes: number;
  events_per_second: number;
  bytes_per_second: number;
  cpu_cores: number;
  memory_bytes: number;
}

/** A load against an instance's capacity. */
export interface InstanceLoad {
  scenes: number;
  total: Load;
  /** 1 = full; only dimensions with a capacity. */
  shares: Partial<Record<Dimension, number>>;
  /** The largest share: the load. */
  dominant: number;
  dimension: Dimension | null;
}

/** What an instance may use (`capabilities.capacity`). */
export interface Capacity {
  cores: number;
  memory_bytes: number;
  events_per_second: number;
  bytes_per_second: number;
  max_scenes: number | null;
  max_nodes: number | null;
  /** Where each figure came from: `config`, `cgroup`, `machine`, … */
  sources?: Record<string, string>;
}

/** In the order they're shown. */
export const DIMENSIONS: { id: Dimension; label: string }[] = [
  { id: 'cpu', label: 'CPU' },
  { id: 'memory', label: 'Memory' },
  { id: 'events', label: 'Events' },
  { id: 'bytes', label: 'Bytes' },
  { id: 'scenes', label: 'Scenes' },
  { id: 'nodes', label: 'Nodes' },
];

/** A share as a percentage: `0 %`, `<1 %`, `42 %`. */
export function percent(share: number): string {
  if (share <= 0) return '0 %';
  return share < 0.01 ? '<1 %' : `${Math.round(share * 100)} %`;
}

/** The dimensions that have a share, the largest marked. */
export function shareRows(load: InstanceLoad): { id: Dimension; label: string; share: number; dominant: boolean }[] {
  return DIMENSIONS.flatMap(({ id, label }) => {
    const share = load.shares[id];
    return share === undefined ? [] : [{ id, label, share, dominant: id === load.dimension }];
  });
}

/** One dimension of a load, its limit and where the limit comes from. */
export function figureOf(id: Dimension, load: InstanceLoad, capacity?: Capacity | null): { used: number; limit: number | null; source: string | null } {
  const [used, key] = (
    {
      cpu: [load.total.cpu_cores, 'cores'],
      memory: [load.total.memory_bytes, 'memory_bytes'],
      events: [load.total.events_per_second, 'events_per_second'],
      bytes: [load.total.bytes_per_second, 'bytes_per_second'],
      scenes: [load.scenes, 'max_scenes'],
      nodes: [load.total.nodes, 'max_nodes'],
    } as const
  )[id];
  return { used, limit: capacity?.[key] || null, source: capacity?.sources?.[key] ?? null };
}

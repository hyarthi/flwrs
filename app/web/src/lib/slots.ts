/** How a scene runs in a cluster (`defaults.mode`): hot = whole on its hosts; cool = each node on its own, as replicas sharing its queue. */
export type SceneMode = 'hot' | 'cool';

export function modeLabel(mode: SceneMode): string {
  return mode === 'cool'
    ? 'Cool scene: each node runs as replicas on several instances, sharing its queue'
    : 'Hot scene: runs whole on its hosts, each running every node for its slots';
}

/** A cool scene's or node's `replicas`: at least `min`; with a `max` above it, scaled by the backlog against `target_backlog` per replica. */
export interface Replicas {
  min: number;
  max?: number;
  target_backlog?: number;
}

/** The highest replica count. */
export const MAX_REPLICAS = 64;

/** `replicas` as typed in a form. */
export interface ReplicaForm {
  min: string;
  max: string;
  target: string;
}

export function toReplicaForm(r: Replicas | undefined | null): ReplicaForm {
  return {
    min: r ? String(r.min) : '',
    max: r?.max !== undefined ? String(r.max) : '',
    target: r?.target_backlog !== undefined ? String(r.target_backlog) : '',
  };
}

/** The form read: `null` when all empty, else the value or its problems. */
export function readReplicas(form: ReplicaForm): { value: Replicas | null; problems: string[] } {
  const problems: string[] = [];
  const num = (text: string, label: string, low: number, high: number): number | undefined => {
    const t = text.trim();
    if (!t) return undefined;
    const n = Number(t);
    if (!Number.isInteger(n) || n < low || n > high) {
      problems.push(`${label}: a whole number from ${low} to ${high}`);
      return undefined;
    }
    return n;
  };
  const min = num(form.min, 'Replicas', 1, MAX_REPLICAS);
  const max = num(form.max, 'At most', 1, MAX_REPLICAS);
  const target = num(form.target, 'Target backlog', 1, Number.MAX_SAFE_INTEGER);
  if (min === undefined && max === undefined && target === undefined) return { value: null, problems };
  if (max !== undefined && max < (min ?? 1)) problems.push(`At most: at least ${min ?? 1}`);
  if (problems.length) return { value: null, problems };
  return {
    value: { min: min ?? 1, ...(max !== undefined ? { max } : {}), ...(target !== undefined ? { target_backlog: target } : {}) },
    problems,
  };
}

/** `defaults.partitioning`. */
export interface Partitioning {
  slots?: number;
  hosts?: { min?: number; max?: number };
}

export const MAX_SLOTS = 4096;
export const DEFAULT_SLOTS = 256;
export const MAX_HOSTS = 256;

/** Slots `[from, to)`. */
export type SlotRange = [number, number];

/** One host's slots in a scene's slot map. */
export interface HostSlots {
  instance_id: string;
  slots: SlotRange[];
}

/** `0–63, 128–191` (inclusive ends, as people count). */
export function describeSlots(ranges: SlotRange[]): string {
  return ranges.map(([from, to]) => (to - from === 1 ? `${from}` : `${from}–${to - 1}`)).join(', ');
}

export function slotCount(ranges: SlotRange[]): number {
  return ranges.reduce((n, [from, to]) => n + (to - from), 0);
}

/** The settings form's fields as text. */
export interface PartitioningForm {
  enabled: boolean;
  slots: string;
  min: string;
  max: string;
}

export function toPartitioningForm(p: Partitioning | undefined): PartitioningForm {
  return {
    enabled: p !== undefined,
    slots: p?.slots !== undefined ? String(p.slots) : '',
    min: p?.hosts?.min !== undefined ? String(p.hosts.min) : '',
    max: p?.hosts?.max !== undefined ? String(p.hosts.max) : '',
  };
}

function whole(text: string, label: string, lo: number, hi: number, problems: string[]): number | undefined {
  const t = text.trim();
  if (t === '') return undefined;
  const n = Number(t);
  if (!Number.isInteger(n) || n < lo || n > hi) {
    problems.push(`${label}: a whole number from ${lo} to ${hi}`);
    return undefined;
  }
  return n;
}

/** The form back as `defaults.partitioning` (none when off), with every problem. */
export function fromPartitioningForm(f: PartitioningForm): { value?: Partitioning; problems: string[] } {
  if (!f.enabled) return { problems: [] };
  const problems: string[] = [];
  const slots = whole(f.slots, 'Slots', 1, MAX_SLOTS, problems);
  const min = whole(f.min, 'Hosts, at least', 1, MAX_HOSTS, problems);
  const max = whole(f.max, 'Hosts, at most', 1, MAX_HOSTS, problems);
  if (min !== undefined && max !== undefined && max < min) problems.push('Hosts, at most: not below at least');
  if (min !== undefined && min > (slots ?? DEFAULT_SLOTS)) problems.push('Hosts, at least: not above the slots');
  const value: Partitioning = {};
  if (slots !== undefined) value.slots = slots;
  if (min !== undefined || max !== undefined) {
    value.hosts = {};
    if (min !== undefined) value.hosts.min = min;
    if (max !== undefined) value.hosts.max = max;
  }
  return { value, problems };
}

/** A range of slots a host holds, at its lease's epoch (0 on a single server). */
export interface HeldSlots {
  range: SlotRange;
  epoch: number;
}

/** A partitioned scene's slots on one host: `events`, `bytes` and `queued` per held slot, in `held`'s order. */
export interface SlotFigures {
  slots: number;
  held: HeldSlots[];
  /** Routed here since the scene started on this host (rates come from successive samples). */
  events: number[];
  bytes: number[];
  /** In its queues now (scenes on several hosts). */
  queued: number[];
}

/** One host's slots as it last reported them (`SceneStatusEvent.slot_hosts`). */
export interface SlotHost {
  /** Cluster mode: the instance. */
  instance_id?: string | null;
  /** Unix ms the figures were taken. */
  sample_time: number;
  stale?: boolean;
  figures: SlotFigures;
}

/** One slot, as the strip shows it. */
export interface SlotRow {
  slot: number;
  /** Index of its host in the hosts' order (for its colour). */
  host: number;
  instance_id: string | null;
  epoch: number;
  /** `null` until two samples of this host held it. */
  events_per_second: number | null;
  bytes_per_second: number | null;
  queued: number;
}

/** One host, as the table shows it. */
export interface SlotHostRow {
  instance_id: string | null;
  ranges: SlotRange[];
  slots: number;
  epochs: number[];
  events_per_second: number;
  bytes_per_second: number;
  /** Its share of the scene's events per second (0–1). */
  share: number;
  queued: number;
  stale: boolean;
}

/** Each held slot of a host, in order: (slot, epoch, events, bytes, queued). */
function eachSlot(f: SlotFigures): [number, number, number, number, number][] {
  const out: [number, number, number, number, number][] = [];
  let i = 0;
  for (const h of f.held) {
    for (let slot = h.range[0]; slot < Math.min(h.range[1], f.slots); slot++, i++) {
      out.push([slot, h.epoch, f.events[i] ?? 0, f.bytes[i] ?? 0, f.queued[i] ?? 0]);
    }
  }
  return out;
}

/** Per slot rates from successive `slot_hosts` samples, each host by its own sample time (a counter that went down, or a slot new on its host, starts over). */
export class SlotRates {
  #last = new Map<string, { time: number; counts: Map<number, [number, number]> }>();
  #rates = new Map<string, Map<number, [number, number]>>();

  /** Takes a sample in; the same sample again changes nothing. */
  observe(hosts: SlotHost[]): void {
    const seen = new Set<string>();
    for (const h of hosts) {
      const key = h.instance_id ?? '';
      seen.add(key);
      const before = this.#last.get(key);
      if (before && h.sample_time <= before.time) continue;
      const counts = new Map<number, [number, number]>();
      const rates = new Map<number, [number, number]>();
      for (const [slot, , events, bytes] of eachSlot(h.figures)) {
        counts.set(slot, [events, bytes]);
        const prev = before?.counts.get(slot);
        if (before && prev && events >= prev[0] && bytes >= prev[1]) {
          const dt = (h.sample_time - before.time) / 1000;
          rates.set(slot, [(events - prev[0]) / dt, (bytes - prev[1]) / dt]);
        }
      }
      this.#last.set(key, { time: h.sample_time, counts });
      this.#rates.set(key, rates);
    }
    for (const key of [...this.#last.keys()]) {
      if (!seen.has(key)) {
        this.#last.delete(key);
        this.#rates.delete(key);
      }
    }
  }

  /** Every slot held somewhere, lowest first. */
  slots(hosts: SlotHost[]): SlotRow[] {
    const rows: SlotRow[] = [];
    hosts.forEach((h, host) => {
      const rates = this.#rates.get(h.instance_id ?? '');
      for (const [slot, epoch, , , queued] of eachSlot(h.figures)) {
        const r = rates?.get(slot);
        rows.push({
          slot,
          host,
          instance_id: h.instance_id ?? null,
          epoch,
          events_per_second: r ? r[0] : null,
          bytes_per_second: r ? r[1] : null,
          queued,
        });
      }
    });
    return rows.sort((a, b) => a.slot - b.slot);
  }

  /** Each host's slots summed. */
  hosts(hosts: SlotHost[]): SlotHostRow[] {
    const rows = hosts.map((h) => {
      const rates = this.#rates.get(h.instance_id ?? '');
      let events = 0;
      let bytes = 0;
      let queued = 0;
      for (const [slot, , , , q] of eachSlot(h.figures)) {
        const r = rates?.get(slot);
        events += r?.[0] ?? 0;
        bytes += r?.[1] ?? 0;
        queued += q;
      }
      return {
        instance_id: h.instance_id ?? null,
        ranges: h.figures.held.map((x) => x.range),
        slots: slotCount(h.figures.held.map((x) => x.range)),
        epochs: [...new Set(h.figures.held.map((x) => x.epoch))].sort((a, b) => a - b),
        events_per_second: events,
        bytes_per_second: bytes,
        share: 0,
        queued,
        stale: h.stale ?? false,
      };
    });
    const total = rows.reduce((n, r) => n + r.events_per_second, 0);
    for (const r of rows) r.share = total > 0 ? r.events_per_second / total : 0;
    return rows;
  }
}

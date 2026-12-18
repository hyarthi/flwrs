// The overview page's data: `GET /api/status/stream`'s `overview` events
// (figures and pages the server works out: counts, rates, what needs
// attention, instances), and the history the browser keeps of them while
// the page is open (no server-side history).

import type { Paged } from './paging';

export interface Usage {
  used_bytes: number;
  limit_bytes: number;
}

export interface HubConnections {
  connected: number;
  pending: number;
  refused_busy: number;
  failed_handshakes: number;
}

/** Cluster mode: one instance's part of the overview, as it last reported it. */
export interface InstanceOverview {
  instance_id: string;
  /** Milliseconds since it reported (0: the instance answering). */
  age_ms: number;
  stale: boolean;
  hub_address: string;
  hub_connections: HubConnections;
  queued_memory: Usage;
  spill_memory: Usage;
  spill_disk: Usage;
  scenes: number;
}

/** Scenes by state. */
export interface SceneCounts {
  total: number;
  running: number;
  waiting: number;
  failed: number;
  /** Enabled, but not running. */
  not_running: number;
  disabled: number;
}

/** Events per second over every scene. */
export interface Rates {
  produced: number;
  delivered: number;
  dropped: number;
}

/** Something about a scene that needs a look. */
export interface Attention {
  scene_id: string;
  scene_name: string;
  level: 'danger' | 'warn';
  reason: string;
  /** Cluster mode: the instance that reported it, if one did. */
  instance_id?: string;
}

/** An `overview` event. */
export interface OverviewEvent {
  time: number;
  hub_address: string;
  hub_connections: HubConnections;
  queued_memory: Usage;
  spill_memory: Usage;
  spill_disk: Usage;
  counts: SceneCounts;
  /** Since the stream's previous event (null in its first). */
  rates: Rates | null;
  /** A page of what needs attention: errors first, then by name. */
  attention: { rows: Attention[] } & Paged;
  /** Cluster mode: a page of the live instances. */
  instances?: { rows: InstanceOverview[] } & Paged;
}

/** One point of the history. */
export interface Sample {
  time: number;
  /** Events per second, all scenes. */
  produced: number;
  delivered: number;
  dropped: number;
  /** Percent of each limit. */
  queued: number;
  spillMemory: number;
  spillDisk: number;
}

/** How much history the page keeps: the longest window. */
export const WINDOW_MS = 60 * 60 * 1000;

/** The windows the page offers. */
export const WINDOWS = [
  { id: '1m', label: '1 min', ms: 60_000 },
  { id: '5m', label: '5 min', ms: 5 * 60_000 },
  { id: '15m', label: '15 min', ms: 15 * 60_000 },
  { id: '30m', label: '30 min', ms: 30 * 60_000 },
  { id: '1h', label: '1 hour', ms: 60 * 60_000 },
] as const;
export type WindowId = (typeof WINDOWS)[number]['id'];

/** The narrowest zoom. */
export const MIN_ZOOM_MS = 30_000;

const percent = (u: Usage) => (u.limit_bytes > 0 ? (100 * u.used_bytes) / u.limit_bytes : 0);

/** The samples of the last `WINDOW_MS`, from successive overview events. */
export class History {
  samples: Sample[] = [];

  /** Adds an event; returns its sample (none for an event without rates: a stream's first). */
  add(event: OverviewEvent): Sample | null {
    const last = this.samples.at(-1);
    if (!event.rates || (last && event.time <= last.time)) return null;
    const sample: Sample = {
      time: event.time,
      ...event.rates,
      queued: percent(event.queued_memory),
      spillMemory: percent(event.spill_memory),
      spillDisk: percent(event.spill_disk),
    };
    this.samples.push(sample);
    const from = event.time - WINDOW_MS;
    let cut = 0;
    while (cut < this.samples.length && this.samples[cut].time < from) cut++;
    if (cut) this.samples.splice(0, cut);
    return sample;
  }
}

/** A round axis maximum at or above `value` (1, 2, 2.5, 5 × 10ⁿ). */
export function niceMax(value: number): number {
  if (!(value > 0)) return 1;
  const exp = 10 ** Math.floor(Math.log10(value));
  for (const step of [1, 2, 2.5, 5, 10]) if (step * exp >= value) return step * exp;
  return 10 * exp;
}

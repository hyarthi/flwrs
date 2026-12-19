<script lang="ts" module>
  import { formatRate } from '../../lib/scenes';
  import { formatShare } from '../../lib/overview';
  import type { Series } from './TimeChart.svelte';

  export interface Chart {
    title: string;
    series: Series[];
    format: (v: number) => string;
    /** The highest y-axis maximum. */
    cap?: number;
  }

  export const RATE_CHART: Chart = {
    title: 'Event rates',
    series: [
      { key: 'produced', label: 'Produced', color: '--series-1' },
      { key: 'delivered', label: 'Delivered', color: '--series-3' },
      { key: 'dropped', label: 'Dropped', color: '--series-2' },
    ],
    format: (v) => formatRate(v),
  };

  export const USE_CHART: Chart = {
    title: 'Memory and disk (share of each limit)',
    series: [
      { key: 'queued', label: 'Queue budget', color: '--series-1' },
      { key: 'spillMemory', label: 'Spill memory', color: '--series-2' },
      { key: 'spillDisk', label: 'Spool disk', color: '--series-3' },
    ],
    format: formatShare,
    cap: 100,
  };

  /** An instance's load against its capacity (may pass 100 %). */
  export const LOAD_CHART: Chart = {
    title: 'Load (share of its capacity)',
    series: [
      { key: 'load', label: 'Load', color: '--series-1' },
      { key: 'cpu', label: 'CPU', color: '--series-2' },
      { key: 'memory', label: 'Memory', color: '--series-3' },
    ],
    format: formatShare,
  };
</script>

<script lang="ts">
  // Time charts over one time domain: a window ending now (remembered), or a
  // zoom that all of them follow.
  import ZoomOut from '@lucide/svelte/icons/zoom-out';
  import { WINDOWS, type Sample, type WindowId } from '../../lib/overview';
  import TimeChart from './TimeChart.svelte';

  let { samples, charts }: { samples: Sample[]; charts: Chart[] } = $props();

  const WINDOW_KEY = 'flwrs.overview.window';
  function storedWindow(): WindowId {
    try {
      const id = localStorage.getItem(WINDOW_KEY);
      if (WINDOWS.some((w) => w.id === id)) return id as WindowId;
    } catch {
      // storage unavailable: the default
    }
    return '15m';
  }
  let windowId = $state<WindowId>(storedWindow());
  function pickWindow(id: WindowId) {
    windowId = id;
    zoom = null;
    try {
      localStorage.setItem(WINDOW_KEY, id);
    } catch {
      // not remembered
    }
  }
  const win = $derived(WINDOWS.find((w) => w.id === windowId) ?? WINDOWS[2]);
  /** A zoomed span (both charts), fixed while samples keep arriving. */
  let zoom = $state<{ from: number; to: number } | null>(null);
  const domain = $derived.by(() => {
    if (zoom) return zoom;
    const now = samples[samples.length - 1]?.time ?? Date.now();
    return { from: now - win.ms, to: now };
  });
  const clock = (t: number) => new Date(t).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', second: '2-digit' });
  const chart = $derived({
    from: domain.from,
    to: domain.to,
    live: zoom === null,
    windowLabel: win.label,
    onzoom: (from: number, to: number) => (zoom = { from, to }),
    onreset: () => (zoom = null),
  });
</script>

<div class="chart-bar">
  <div class="seg" role="group" aria-label="Time window">
    {#each WINDOWS as w (w.id)}
      <button type="button" class="btn ghost small" class:active={w.id === windowId && !zoom} aria-pressed={w.id === windowId && !zoom} onclick={() => pickWindow(w.id)}>{w.id}</button>
    {/each}
  </div>
  {#if zoom}
    <span class="muted small mono">{clock(zoom.from)} – {clock(zoom.to)}</span>
    <button type="button" class="btn ghost small" onclick={() => (zoom = null)}><ZoomOut size={14} strokeWidth={1.75} />Reset zoom</button>
  {:else}
    <span class="muted small">Drag across a chart to zoom in (down to 30 s); samples are kept for an hour while this page is open.</span>
  {/if}
</div>

<div class="charts">
  {#each charts as c (c.title)}
    <TimeChart title={c.title} {samples} series={c.series} format={c.format} cap={c.cap} {...chart} />
  {/each}
</div>

<style>
  .chart-bar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-3);
  }

  .seg {
    display: flex;
    gap: 2px;
    padding: 2px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--surface);
  }

  .seg .active {
    background: var(--accent-soft);
    color: var(--accent);
  }

  .small {
    font-size: var(--text-sm);
  }

  .charts {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(420px, 1fr));
    gap: var(--space-3);
  }

  @media (max-width: 520px) {
    .charts {
      grid-template-columns: 1fr;
    }
  }
</style>

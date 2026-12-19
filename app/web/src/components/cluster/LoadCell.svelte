<script lang="ts" module>
  import { formatBytes } from '../node/uploads';
  import { formatRate } from '../../lib/scenes';
  import { DIMENSIONS, figureOf, percent, type Capacity, type Dimension, type InstanceLoad } from '../../lib/load';

  const FORMAT: Record<Dimension, (v: number) => string> = {
    cpu: (v) => `${v < 10 ? v.toFixed(2) : v.toFixed(1)} cores`,
    memory: formatBytes,
    events: formatRate,
    bytes: (v) => `${formatBytes(Math.round(v))}/s`,
    scenes: (v) => String(v),
    nodes: (v) => String(Math.round(v)),
  };

  /** One dimension in absolute terms: `0.42 cores of 8.00 cores (cgroup)`. */
  export function absolute(id: Dimension, load: InstanceLoad, capacity?: Capacity | null): string {
    const { used, limit, source } = figureOf(id, load, capacity);
    return `${FORMAT[id](used)}${limit ? ` of ${FORMAT[id](limit)}${source ? ` (${source})` : ''}` : ''}`;
  }

  /** Every dimension in absolute terms, a line each (a tooltip). */
  export const absolutes = (load: InstanceLoad, capacity?: Capacity | null) =>
    DIMENSIONS.map(({ id, label }) => `${label}: ${absolute(id, load, capacity)}`).join('\n');
</script>

<script lang="ts">
  // A load relative to capacity: the largest share as a bar, then each
  // dimension's, the largest marked. The absolute figures are the tooltip.
  import { shareRows } from '../../lib/load';

  let { load, capacity = null, brief = false }: { load: InstanceLoad; capacity?: Capacity | null; /** The largest share only. */ brief?: boolean } = $props();

  const rows = $derived(shareRows(load));
  const name = $derived(DIMENSIONS.find((d) => d.id === load.dimension)?.label);
</script>

<div class="load" title={absolutes(load, capacity)}>
  {#if load.dimension}
    <div class="top">
      <span class="bar" role="meter" aria-label="Load" aria-valuemin="0" aria-valuemax="100" aria-valuenow={Math.round(Math.min(1, load.dominant) * 100)}>
        <span class="fill" class:warn={load.dominant >= 0.75} class:bad={load.dominant >= 0.9} style:width={`${Math.min(100, load.dominant * 100)}%`}></span>
      </span>
      <span class="num">{percent(load.dominant)}</span>
      {#if brief}<span class="muted">{name}</span>{/if}
    </div>
    {#if !brief}
      <div class="dims">
        {#each rows as r (r.id)}<span class:dominant={r.dominant}>{r.label} {percent(r.share)}</span>{/each}
      </div>
    {/if}
  {:else}
    <span class="muted">measured, capacity unknown</span>
  {/if}
</div>

<style>
  .load {
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-width: 150px;
    max-width: 320px;
    font-size: var(--text-sm);
  }

  .top {
    display: flex;
    align-items: center;
    gap: var(--space-2);
  }

  .bar {
    flex: 0 0 72px;
    height: 6px;
    border-radius: 3px;
    background: var(--border);
    overflow: hidden;
  }

  .fill {
    display: block;
    height: 100%;
    min-width: 2px;
    background: var(--accent);
  }

  .fill.warn {
    background: var(--warn);
  }

  .fill.bad {
    background: var(--danger);
  }

  .num {
    font-variant-numeric: tabular-nums;
  }

  .dims {
    display: flex;
    flex-wrap: wrap;
    gap: 0 var(--space-2);
    color: var(--text-muted);
    font-size: var(--text-xs);
    font-variant-numeric: tabular-nums;
  }

  .dims .dominant {
    color: var(--text);
    font-weight: 600;
  }
</style>

<script lang="ts">
  // The queue budget, spill memory and spool disk, each against its limit.
  import { formatShare, share, type Usage } from '../../lib/overview';
  import { formatBytes } from '../node/uploads';

  let { queued, spillMemory, spillDisk }: { queued: Usage; spillMemory: Usage; spillDisk: Usage } = $props();
</script>

<div class="card usage">
  {#each [{ label: 'Queue budget', hint: '[hub] max_inflight_bytes', u: queued }, { label: 'Spill memory', hint: '[director] memory_soft_inflight_bytes (soft)', u: spillMemory }, { label: 'Spool disk', hint: '[director] spill_max_bytes', u: spillDisk }] as m (m.label)}
    {@const p = share(m.u)}
    <div class="meter" title={m.hint}>
      <div class="meter-head">
        <span>{m.label}</span>
        <span class="mono muted">{formatBytes(m.u.used_bytes)} of {formatBytes(m.u.limit_bytes)} · {formatShare(p)}</span>
      </div>
      <div class="bar" role="meter" aria-label={m.label} aria-valuemin="0" aria-valuemax="100" aria-valuenow={Math.round(p)}>
        <span class="fill" class:warn={p >= 75} class:bad={p >= 90} style:width={`${p}%`}></span>
      </div>
    </div>
  {/each}
</div>

<style>
  .usage {
    padding: var(--space-4);
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(240px, 1fr));
    gap: var(--space-4);
  }

  .meter {
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
    font-size: var(--text-sm);
  }

  .meter-head {
    display: flex;
    justify-content: space-between;
    gap: var(--space-2);
  }

  .bar {
    height: 8px;
    border-radius: 4px;
    background: var(--surface-2);
    overflow: hidden;
  }

  .fill {
    display: block;
    height: 100%;
    min-width: 2px;
    border-radius: 4px;
    background: var(--accent);
  }

  .fill.warn {
    background: var(--warn);
  }

  .fill.bad {
    background: var(--danger);
  }
</style>

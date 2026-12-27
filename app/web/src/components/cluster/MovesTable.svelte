<script lang="ts">
  // Moves between instances: worked out (`planned`) or made, with why.
  import { instancePath, type Move } from '../../lib/cluster.svelte';
  import { percent } from '../../lib/load';
  import { describeSlots } from '../../lib/slots';

  let { moves, names, planned = false, self = null }: { moves: Move[]; /** Scene names by id. */ names: Record<string, string>; planned?: boolean; /** The instance the page is about: not a link. */ self?: string | null } = $props();

  const causes = { rebalance: 'evens the load', manual: 'ordered', pin: 'back to its pin' };
</script>

{#snippet instance(id: string, before: number, after: number)}
  {#if id === self}<span class="mono">{id}</span>{:else}<a class="mono" href={instancePath(id)}>{id}</a>{/if}
  <span class="muted small" title="Its load before and after">{percent(before)} → {percent(after)}</span>
{/snippet}

<table class="table">
  <thead><tr><th>Scene</th><th>From</th><th>To</th><th>Why and how</th>{#if !planned}<th>When</th>{/if}</tr></thead>
  <tbody>
    {#each moves as m, i (i)}
      <tr>
        <td>
          {#each m.scenes as s, j (s)}{#if j}, {/if}<a href={`/scenes/by-id/${encodeURIComponent(s)}`}>{names[s] ?? s}</a>{/each}
        </td>
        <td>{@render instance(m.from, m.from_before, m.from_after)}</td>
        <td>{@render instance(m.to, m.to_before, m.to_after)}</td>
        <td>
          <span class="badge">{causes[m.cause] ?? m.cause}</span>
          {#if m.slots?.length}<span class="badge" title="These slots move to another of the scene's hosts; the scene stays where it runs">slots {describeSlots(m.slots)}</span>{/if}
          {#if m.drains}<span class="badge" title="Its queues empty before it stops">drained first</span>{/if}
          {#if m.abandonable}<span class="badge" title="Kept where it is if its queues don’t empty in time">may be given up</span>{/if}
        </td>
        {#if !planned}<td class="small">{m.time ? new Date(m.time).toLocaleString() : '—'}</td>{/if}
      </tr>
    {/each}
  </tbody>
</table>

<style>
  .small {
    font-size: var(--text-sm);
  }

  .badge {
    margin-right: var(--space-1);
  }
</style>

<script lang="ts">
  // Open issues, each closed by hand once dealt with. A closed one is hidden
  // until the next read leaves it out; a failed close shows it again with
  // the reason.
  import Check from '@lucide/svelte/icons/check';
  import { closeIssue, instancePath, type Issue } from '../../lib/cluster.svelte';

  let { issues, showInstance = true }: { issues: Issue[]; showInstance?: boolean } = $props();

  let closing = $state<Set<number>>(new Set());
  let closeError = $state<string | null>(null);
  const shown = $derived(issues.filter((x) => !closing.has(x.id)));

  async function close(x: Issue) {
    closeError = null;
    closing = new Set(closing).add(x.id);
    try {
      await closeIssue(x.id);
    } catch (e) {
      const rest = new Set(closing);
      rest.delete(x.id);
      closing = rest;
      closeError = `Couldn’t close the ${x.kind} issue of ${x.instance_id}: ${e instanceof Error ? e.message : e}`;
    }
  }

  // The new page no longer has the closed ones: forget them.
  $effect(() => {
    const ids = new Set(issues.map((x) => x.id));
    const kept = [...closing].filter((id) => ids.has(id));
    if (kept.length !== closing.size) closing = new Set(kept);
  });
</script>

{#if closeError}<div class="notice danger" role="alert">{closeError}</div>{/if}
<table class="table">
  <thead><tr>{#if showInstance}<th>Instance</th>{/if}<th>Kind</th><th>Message</th><th>Count</th><th>Last</th><th><span class="sr-only">Actions</span></th></tr></thead>
  <tbody>
    {#each shown as x (x.id)}
      <tr>
        {#if showInstance}<td class="mono"><a href={instancePath(x.instance_id)}>{x.instance_id}</a></td>{/if}
        <td><span class="badge">{x.kind}</span></td>
        <td class="small">{x.message}</td>
        <td>{x.count}</td>
        <td class="small muted">{x.last_time}</td>
        <td class="actions">
          <button class="btn ghost icon" type="button" title="Close" aria-label={`Close the ${x.kind} issue of ${x.instance_id}`} onclick={() => close(x)}>
            <Check size={16} aria-hidden="true" />
          </button>
        </td>
      </tr>
    {:else}
      <tr><td colspan={showInstance ? 6 : 5} class="muted">{issues.length ? 'Closing…' : 'No issue matches.'}</td></tr>
    {/each}
  </tbody>
</table>

<style>
  .notice {
    margin: var(--space-3) var(--space-4);
  }

  .small {
    font-size: var(--text-sm);
  }

  .actions {
    text-align: right;
  }
</style>

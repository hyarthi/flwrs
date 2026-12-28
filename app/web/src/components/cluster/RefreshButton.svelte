<!--
  Asks for fresh status (an instance's, or every instance running a scene):
  shown statuses come from the cluster database, written every 10 s. What
  the next stream event reads shows it; a failure is the button's tooltip.
-->
<script lang="ts">
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import type { Refreshed } from '../../lib/cluster.svelte';

  let { refresh, label }: { refresh: () => Promise<Refreshed>; label: string } = $props();

  let busy = $state(false);
  let problem = $state<string | null>(null);

  async function run() {
    busy = true;
    problem = null;
    try {
      const done = await refresh();
      const failed = Object.entries(done.failed);
      if (failed.length) problem = failed.map(([id, why]) => `${id}: ${why}`).join('\n');
    } catch (e) {
      problem = e instanceof Error ? e.message : String(e);
    } finally {
      busy = false;
    }
  }
</script>

<button
  class="btn ghost icon"
  class:failed={problem}
  type="button"
  aria-label={label}
  title={problem ? `Couldn't refresh:\n${problem}` : label}
  disabled={busy}
  onclick={run}
>
  {#if busy}<span class="spinner" aria-hidden="true"></span>{:else}<RefreshCw size={14} strokeWidth={1.75} />{/if}
</button>

<style>
  .btn.icon {
    padding: var(--space-1);
  }
  .failed {
    color: var(--warn);
  }
</style>

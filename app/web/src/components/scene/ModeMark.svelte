<script lang="ts">
  import Flame from '@lucide/svelte/icons/flame';
  import Snowflake from '@lucide/svelte/icons/snowflake';
  import { cluster } from '../../lib/cluster.svelte';
  import { modeLabel, type SceneMode } from '../../lib/slots';

  /** How the scene runs in a cluster: a flame for hot, a snowflake for cool (cluster mode only). */
  let { mode = 'hot', size = 14 }: { mode?: SceneMode | null; size?: number } = $props();

  const shown = $derived(cluster.instanceId !== null && mode !== null);
</script>

{#if shown}
  <span class="mark {mode}" title={modeLabel(mode ?? 'hot')} aria-label={modeLabel(mode ?? 'hot')} role="img">
    {#if mode === 'cool'}
      <Snowflake {size} aria-hidden="true" />
    {:else}
      <Flame {size} aria-hidden="true" />
    {/if}
  </span>
{/if}

<style>
  .mark {
    display: inline-flex;
    align-items: center;
    flex: none;
    vertical-align: middle;
  }
  .hot {
    color: var(--scene-hot);
  }
  .cool {
    color: var(--scene-cool);
  }
</style>

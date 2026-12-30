<script lang="ts">
  import Lock from '@lucide/svelte/icons/lock';

  /** A scene kept from outside: a badge naming its manager. */
  let { by }: { by: string } = $props();
</script>

<span class="badge mark" title={`Managed by ${by}: it can only be changed there`}><Lock size={12} strokeWidth={2} />Managed</span>

<style>
  .mark {
    display: inline-flex;
    align-items: center;
    gap: var(--space-1);
  }
</style>

<script lang="ts">
  // Asks before draining an instance, or taking it back.
  import ConfirmDialog from '../ConfirmDialog.svelte';
  import { setDraining } from '../../lib/cluster.svelte';

  let { id, drain, onclose }: { id: string; drain: boolean; onclose: () => void } = $props();
</script>

<ConfirmDialog
  title={drain ? `Drain ${id}?` : `Take ${id} back?`}
  confirm={drain ? 'Drain' : 'Take back'}
  danger={drain}
  onconfirm={async () => {
    await setDraining(id, drain);
  }}
  {onclose}
>
  {#if drain}
    <p>Its scenes move to other instances (each stops there first), and it takes no new ones until taken back. It stays up and ready.</p>
  {:else}
    <p>It may run scenes again. Pinned scenes go back to it; others may, as scenes are placed and rebalanced.</p>
  {/if}
</ConfirmDialog>

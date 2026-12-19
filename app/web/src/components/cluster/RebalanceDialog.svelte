<script lang="ts">
  // "Rebalance now": the moves one pass would make (a dry run), then the pass.
  import ConfirmDialog from '../ConfirmDialog.svelte';
  import { rebalanceNow, type RebalancePass } from '../../lib/cluster.svelte';

  let { onclose }: { onclose: () => void } = $props();

  let pass = $state<RebalancePass | null>(null);
  let failed = $state<string | null>(null);
  rebalanceNow(true)
    .then((p) => (pass = p))
    .catch((e) => (failed = e instanceof Error ? e.message : String(e)));

  const pct = (share: number) => `${Math.round(share * 100)} %`;
</script>

<ConfirmDialog
  title="Rebalance now?"
  confirm="Rebalance"
  onconfirm={async () => {
    await rebalanceNow(false);
  }}
  {onclose}
>
  <p>One pass, made at once: it doesn’t wait for the imbalance to last, and moves scenes placed recently too. Scenes a move would lose something of stay, and pinned ones keep to their pins.</p>
  {#if failed}
    <p class="notice danger" role="alert">{failed}</p>
  {:else if !pass}
    <p class="muted">Working out the moves…</p>
  {:else if pass.moves.length === 0}
    <p class="notice" role="status">
      {#if pass.imbalance && pass.imbalance.spread > pass.threshold}
        Nothing that may move would bring the loads closer ({pct(pass.imbalance.spread)} apart).
      {:else}
        Nothing to move: the loads are within {pct(pass.threshold)} of each other.
      {/if}
    </p>
  {:else}
    <ul>
      {#each pass.moves as m, i (i)}
        <li>{m.scenes.map((s) => pass?.scene_names[s] ?? s).join(', ')}: <span class="mono">{m.from}</span> → <span class="mono">{m.to}</span>{m.drains ? ' (drained first)' : ''}</li>
      {/each}
    </ul>
    <p class="muted">As things are now: the pass is worked out again when it’s made.</p>
  {/if}
</ConfirmDialog>

<style>
  ul {
    margin: 0;
    padding-left: var(--space-4);
  }
</style>

<script lang="ts">
  // An instance's taints: replaced, or dropped so its config's apply again.
  import Modal from '../Modal.svelte';
  import { ApiError } from '../../lib/api';
  import { setTaints, type Instance } from '../../lib/cluster.svelte';
  import { EFFECTS, formatTaints, parseTaints } from '../../lib/placement';

  let { instance, onclose }: { instance: Instance; onclose: () => void } = $props();

  // svelte-ignore state_referenced_locally
  let text = $state(formatTaints(instance.taints));
  const parsed = $derived(parseTaints(text));
  let busy = $state(false);
  let error = $state<ApiError | null>(null);

  async function save(taints: typeof parsed.taints | null) {
    busy = true;
    error = null;
    try {
      await setTaints(instance.id, taints);
      onclose();
    } catch (e) {
      error = e instanceof ApiError ? e : new ApiError(0, String(e));
    } finally {
      busy = false;
    }
  }
</script>

<Modal title={`Taints of ${instance.id}`} {onclose} size="sm">
  <div class="body">
    <p class="muted small">
      Only scenes whose placement groups tolerate a taint go there. <span class="mono">no_schedule</span>: scenes already there stay;
      <span class="mono">no_execute</span>: those that don’t tolerate it move off; <span class="mono">prefer_no_schedule</span>: it’s taken last.
    </p>
    <label class="field">
      Taints
      <input class="input mono" bind:value={text} placeholder="gpu=a100:no_schedule, maintenance:no_execute" />
      <span class="hint muted">key[=value]:effect, comma-separated; effects {EFFECTS.join(', ')}. Empty: none.</span>
      {#each parsed.problems as p, i (i)}<span class="hint error">{p}</span>{/each}
    </label>
    <p class="muted small">
      {instance.taints_from === 'set' ? 'Set through the API; kept across its restarts until dropped.' : 'From its config ([cluster] taints).'}
    </p>
    {#if error}
      <div class="notice danger" role="alert">
        <div>
          {error.message}
          {#if error.details.length}<ul>{#each error.details as d, i (i)}<li>{d}</li>{/each}</ul>{/if}
        </div>
      </div>
    {/if}
    <div class="actions">
      {#if instance.taints_from === 'set'}
        <button class="btn" type="button" disabled={busy} title="Its config’s taints apply again" onclick={() => save(null)}>Use the config’s</button>
      {/if}
      <span class="spacer"></span>
      <button class="btn" type="button" onclick={onclose}>Cancel</button>
      <button class="btn primary" type="button" disabled={busy || parsed.problems.length > 0} onclick={() => save(parsed.taints)}>Save</button>
    </div>
  </div>
</Modal>

<style>
  .body {
    display: flex;
    flex-direction: column;
    gap: var(--space-3);
  }

  .small,
  .hint {
    font-size: var(--text-xs);
  }

  .error {
    color: var(--danger);
  }

  .actions {
    display: flex;
    gap: var(--space-2);
  }

  .spacer {
    flex: 1;
  }

  ul {
    margin: var(--space-1) 0 0;
    padding-left: var(--space-4);
  }
</style>

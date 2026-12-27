<script lang="ts">
  // Moves a scene by hand: to an instance, or to the best of a group (the
  // instances with some labels, accelerators, libraries, OS, architecture),
  // optionally pinned there. Where it would go and what it would lose are
  // asked of the server as the target changes (a dry run).
  import Modal from '../Modal.svelte';
  import InstancePicker from '../server/InstancePicker.svelte';
  import { ApiError } from '../../lib/api';
  import { describeTarget, moveScene, type Ordered, type Placement, type Target } from '../../lib/cluster.svelte';
  import { parseTarget } from '../../lib/moveTarget';
  import { untrack } from 'svelte';

  let { scene, onclose }: { scene: Placement; onclose: () => void } = $props();

  const had = untrack(() => scene.pin ?? null);
  let mode = $state<'instance' | 'group'>(had?.requires ? 'group' : 'instance');
  let instance = $state<string | null>(had?.instance ?? null);
  const versions = (v?: Record<string, string>) =>
    Object.entries(v ?? {})
      .map(([k, min]) => (min === '*' ? k : `${k} ${min}`))
      .join(', ');
  let labels = $state(
    Object.entries(had?.requires?.labels ?? {})
      .map(([k, v]) => `${k}=${v}`)
      .join(', '),
  );
  let accelerators = $state(versions(had?.requires?.accelerators));
  let libraries = $state(versions(had?.requires?.libraries));
  let os = $state(had?.requires?.os ?? '');
  let arch = $state(had?.requires?.arch ?? '');
  let pin = $state(!!had);
  const wasHeld = untrack(() => scene.pin_held ?? false);
  let hold = $state(wasHeld);

  const parsed = $derived.by((): { target: Target | null; problem: string | null } => {
    if (mode === 'instance') return { target: instance ? { instance } : null, problem: null };
    return parseTarget({ labels, accelerators, libraries, os, arch });
  });

  let preview = $state<Ordered | null>(null);
  let refused = $state<string[] | null>(null);
  let busy = $state(false);

  const reasons = (e: unknown) =>
    e instanceof ApiError ? [e.message, ...e.details] : [e instanceof Error ? e.message : String(e)];

  // The dry run, once the target stops changing.
  $effect(() => {
    const target = parsed.target;
    preview = null;
    refused = null;
    if (!target) return;
    let stale = false;
    const timer = setTimeout(async () => {
      try {
        const answer = await moveScene(scene.scene_id, target, false, true);
        if (!stale) preview = answer;
      } catch (e) {
        if (!stale) refused = reasons(e);
      }
    }, 250);
    return () => {
      stale = true;
      clearTimeout(timer);
    };
  });

  const stays = $derived(!!preview && preview.from === preview.to);
  // Staying where it is only changes something when its pin changes.
  const same = $derived(stays && !pin && !had);

  async function run() {
    const target = parsed.target;
    if (!target) return;
    busy = true;
    try {
      await moveScene(scene.scene_id, target, pin, false, pin && hold);
      onclose();
    } catch (e) {
      refused = reasons(e);
    } finally {
      busy = false;
    }
  }
</script>

<Modal title={`Move ${scene.scene_name ?? scene.scene_id}`} {onclose}>
  <div class="fields">
    <p class="muted">
      {#if scene.instance_id}Placed on <span class="mono">{scene.instance_id}</span>.{:else}Placed nowhere: {scene.problem}{/if}
      {#if had}Pinned to <span class="mono">{describeTarget(had)}</span>.{/if}
    </p>
    <div class="modes" role="radiogroup" aria-label="Where to">
      <label><input type="radio" bind:group={mode} value="instance" /> An instance</label>
      <label><input type="radio" bind:group={mode} value="group" /> Any instance with…</label>
    </div>
    {#if mode === 'instance'}
      <InstancePicker inline selected={instance} onselect={(id) => (instance = id)} />
    {:else}
      <label class="field">
        <span>Labels</span>
        <input class="input mono" bind:value={labels} placeholder="zone=a, rack=r1" />
      </label>
      <label class="field">
        <span>Accelerators</span>
        <input class="input mono" bind:value={accelerators} placeholder="cuda 12, coreml" />
      </label>
      <label class="field">
        <span>Libraries</span>
        <input class="input mono" bind:value={libraries} placeholder="gstreamer-1.0 1.22" />
      </label>
      <div class="pair">
        <label class="field"><span>OS</span><input class="input mono" bind:value={os} placeholder="linux" /></label>
        <label class="field"><span>Architecture</span><input class="input mono" bind:value={arch} placeholder="aarch64" /></label>
      </div>
      <span class="muted small">It must have all of it; a version is the lowest that will do. The best placed of them takes the scene.</span>
      {#if parsed.problem}<span class="error">{parsed.problem}</span>{/if}
    {/if}

    <label class="check">
      <input type="checkbox" bind:checked={pin} />
      <span>
        Keep it there
        <span class="muted small block">It runs elsewhere only while it can’t run there, and goes back afterwards; rebalancing doesn’t take it away.</span>
      </span>
    </label>
    {#if pin}
      <label class="check indent">
        <input type="checkbox" bind:checked={hold} />
        <span>
          Never elsewhere
          <span class="muted small block">While no instance there can run it (gone, drained, tainted), it doesn’t run at all instead of failing over: for a scene tied to one machine, such as its camera.</span>
        </span>
      </label>
    {/if}
    {#if had && !pin}<p class="muted small">Its pin to <span class="mono">{describeTarget(had)}</span> is dropped.</p>{/if}

    {#if refused}
      <div class="notice danger" role="alert">
        <div>{#each refused as line, i (i)}<span class="block">{line}</span>{/each}</div>
      </div>
    {:else if preview}
      <div class="notice" class:warn={preview.warnings.length > 0} role="status">
        <div>
        {#if stays}
          It’s on <span class="mono">{preview.to}</span> already.
        {:else}
          It goes to <span class="mono">{preview.to}</span>{preview.drains ? ' once its queues are drained' : ''}.
          {#if preview.warnings.length}
            <ul>
              {#each preview.warnings as w, i (i)}<li>{w}</li>{/each}
            </ul>
          {:else}
            It loses nothing.
          {/if}
        {/if}
        </div>
      </div>
    {/if}
  </div>
  <div class="dialog-actions">
    <button class="btn" type="button" onclick={onclose} disabled={busy}>Cancel</button>
    <button class="btn primary" type="button" onclick={run} disabled={busy || !preview || same}>
      {stays && pin ? 'Pin' : stays && had && !pin ? 'Unpin' : 'Move'}
    </button>
  </div>
</Modal>

<style>
  .fields {
    display: flex;
    flex-direction: column;
    gap: var(--space-3);
  }

  .fields p {
    margin: 0;
  }

  .modes,
  .pair {
    display: flex;
    gap: var(--space-4);
  }

  .field {
    display: flex;
    flex: 1;
    flex-direction: column;
    gap: var(--space-1);
  }

  .check {
    display: flex;
    align-items: flex-start;
    gap: var(--space-2);
  }

  .indent {
    padding-left: var(--space-4);
  }

  .block {
    display: block;
  }

  .small {
    font-size: var(--text-sm);
  }

  .error {
    color: var(--danger);
  }

  ul {
    margin: var(--space-1) 0 0;
    padding-left: var(--space-4);
  }
</style>

<script lang="ts">
  // A tunnel node's settings: its broadcast id (typed, generated, or for a
  // source picked from the sinks on the server), a sink's payload schema, and
  // the other ends, as links.
  import Sparkles from '@lucide/svelte/icons/sparkles';
  import FieldRows from '../plugins/FieldRows.svelte';
  import { rowsToSchema, schemaToRows, type FieldRow } from '../../lib/remotePlugin';
  import { listTunnels, newBroadcastId, nodePath, endLabel, TUNNEL_SINK, type TunnelInfo } from '../../lib/tunnels';
  import { untrack } from 'svelte';

  let {
    pluginId,
    nodeId,
    args,
    errors,
    onchange,
  }: {
    pluginId: string;
    nodeId: string;
    args: Record<string, unknown>;
    errors: (key: string) => string[];
    onchange: (key: string, value: unknown) => void;
  } = $props();

  const sink = $derived(pluginId === TUNNEL_SINK);
  const id = $derived(typeof args.broadcast_id === 'string' ? args.broadcast_id : '');

  let tunnels = $state<TunnelInfo[] | null>(null);
  let loadError = $state<string | null>(null);
  listTunnels()
    .then((t) => (tunnels = t))
    .catch((e) => (loadError = e instanceof Error ? e.message : String(e)));

  const tunnel = $derived(tunnels?.find((t) => t.broadcast_id === id) ?? null);
  const otherSinks = $derived((tunnel?.sinks ?? []).filter((s) => s.node_id !== nodeId));
  const subscribers = $derived((tunnel?.sources ?? []).filter((s) => s.node_id !== nodeId));
  /** Ids with a sink, for a source's picker. */
  const sinkIds = $derived((tunnels ?? []).filter((t) => t.sinks.length > 0));

  let rows = $state<FieldRow[]>(untrack(() => schemaToRows(args.schema) ?? []));
  let lastSent = '';
  $effect(() => {
    if (!sink) return;
    const schema = rowsToSchema(rows);
    const text = JSON.stringify(schema);
    if (text === lastSent) return;
    const first = lastSent === '';
    lastSent = text;
    if (!first || !args.schema) untrack(() => onchange('schema', schema));
  });
</script>

<div class="fields">
  <div class="field">
    <label for="tunnel-id">Broadcast id *</label>
    <div class="row">
      {#if !sink && sinkIds.length}
        <select class="input" aria-label="Pick a tunnel sink" value={sinkIds.some((t) => t.broadcast_id === id) ? id : ''} onchange={(e) => e.currentTarget.value && onchange('broadcast_id', e.currentTarget.value)}>
          <option value="">Pick a sink…</option>
          {#each sinkIds as t (t.broadcast_id)}
            <option value={t.broadcast_id}>{t.broadcast_id} ({endLabel(t.sinks[0])})</option>
          {/each}
        </select>
      {/if}
      <input id="tunnel-id" class="input grow mono" value={id} maxlength="128" placeholder={sink ? 'e.g. plant/line-1:temps' : 'the sink’s id'} oninput={(e) => onchange('broadcast_id', e.currentTarget.value || undefined)} />
      {#if sink}
        <button class="btn" type="button" title="Generate a unique id (a ULID)" onclick={() => onchange('broadcast_id', newBroadcastId())}>
          <Sparkles size={14} strokeWidth={2} />Generate
        </button>
      {/if}
    </div>
    <span class="hint">
      {sink
        ? 'Names this tunnel: unique on the server. Tunnel sources with the same id, in any scene, receive what this sink takes in.'
        : 'The tunnel sink to receive from, in this scene or another.'}
      Letters, digits and <code>. _ - : /</code>.
    </span>
    {#each errors('broadcast_id') as e, i (i)}<span class="error">{e}</span>{/each}
  </div>

  {#if loadError}
    <p class="error">Couldn't list the tunnels: {loadError}</p>
  {:else if id && !tunnels}
    <p class="muted small loading" aria-live="polite"><span class="spinner" aria-hidden="true"></span>Looking for the other end…</p>
  {:else if id && tunnels}
    {#if sink}
      {#if otherSinks.length}
        <p class="error">
          Taken by another sink:
          {#each otherSinks as s, i (s.node_id)}{i ? ', ' : ''}<a href={nodePath(s)}>{endLabel(s)}</a>{/each}
        </p>
      {/if}
      <div class="field">
        <span>Received by</span>
        {#if subscribers.length}
          <ul class="ends">
            {#each subscribers as s (s.node_id)}
              <li><a href={nodePath(s)}>{endLabel(s)}</a>{#if !s.scene_enabled} <span class="muted small">(scene disabled)</span>{/if}</li>
            {/each}
          </ul>
        {:else}
          <span class="muted small">No tunnel source has this id yet (saved, live).</span>
        {/if}
      </div>
    {:else if tunnel?.sinks.length}
      <div class="field">
        <span>Sink</span>
        <span>
          <a href={nodePath(tunnel.sinks[0])}>{endLabel(tunnel.sinks[0])}</a>
          {#if !tunnel.sinks[0].scene_enabled}<span class="muted small">(scene disabled: nothing arrives until it runs)</span>{/if}
        </span>
      </div>
    {:else}
      <p class="notice warn">No tunnel sink with this id on the server (live). Events arrive once one exists and runs.</p>
    {/if}
  {/if}

  {#if sink}
    <div class="field">
      <span>Payload schema *</span>
      <span class="hint">The events’ shape: edges into this sink map to it, and edges after its tunnel sources start from it.</span>
      <FieldRows bind:rows />
      {#each errors('schema') as e, i (i)}<span class="error">{e}</span>{/each}
    </div>
  {:else}
    <p class="hint">Its events have its sink’s payload schema; the server keeps the copy up to date.</p>
  {/if}
</div>

<style>
  /* Its own: the settings form's styles are scoped to NodeSettings. */
  .fields {
    display: flex;
    flex-direction: column;
    gap: var(--space-3);
    padding: 0 var(--space-3) var(--space-3);
  }

  .fields > p {
    margin: 0;
  }

  .row {
    display: flex;
    align-items: center;
    gap: var(--space-2);
  }

  .grow {
    flex: 1;
    min-width: 0;
  }

  .hint {
    color: var(--text-muted);
    font-size: var(--text-xs);
    font-weight: 400;
  }

  .error {
    margin: 0;
    color: var(--danger);
    font-size: var(--text-xs);
    font-weight: 400;
  }

  .small {
    font-size: var(--text-sm);
  }

  .loading {
    display: inline-flex;
    align-items: center;
    gap: var(--space-2);
  }

  .ends {
    margin: 0;
    padding-left: var(--space-4, 1rem);
  }
</style>

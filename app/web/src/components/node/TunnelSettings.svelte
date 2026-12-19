<script lang="ts">
  // A tunnel node's settings: its broadcast id (typed, generated, or for a
  // source picked from the sinks on the server), a sink's payload schema and
  // transport (push, or a log: store, retention, size), a log source's
  // start, and the other ends, as links.
  import Sparkles from '@lucide/svelte/icons/sparkles';
  import FieldRows from '../plugins/FieldRows.svelte';
  import { rowsToSchema, schemaToRows, type FieldRow } from '../../lib/remotePlugin';
  import { listTunnels, newBroadcastId, nodePath, endLabel, TUNNEL_SINK, type TunnelInfo } from '../../lib/tunnels';
  import { untrack } from 'svelte';
  import { getInfo } from '../../lib/server';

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

  type Transport = { type?: string; store?: string; retention?: string; max_bytes?: number };
  const transport = $derived<Transport>(
    args.transport && typeof args.transport === 'object' ? (args.transport as Transport) : { type: 'push' },
  );
  const isLog = $derived(transport.type === 'log');
  /** Sets one transport key (left out when empty, so its default applies). */
  function setTransport(key: keyof Transport, value: unknown) {
    const next: Record<string, unknown> = { ...transport, [key]: value };
    if (value === '' || value === undefined || value === null) delete next[key];
    if (next.type !== 'log') for (const k of ['store', 'retention', 'max_bytes']) delete next[k];
    onchange('transport', next.type === 'push' && Object.keys(next).length === 1 ? undefined : next);
  }
  let stores = $state<{ name: string; backend: string }[]>([]);
  getInfo()
    .then((info) => (stores = info.stores))
    .catch(() => {});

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
      <label for="tunnel-transport">Transport</label>
      <select id="tunnel-transport" class="input" value={transport.type ?? 'push'} onchange={(e) => setTransport('type', e.currentTarget.value)}>
        <option value="push">Push: handed to the sources as they come</option>
        <option value="log">Log: kept in a store, read by each source at its own place</option>
      </select>
      <span class="hint">
        {isLog
          ? 'Events are kept for a while whether or not a source runs; a source reads on from where it stopped, on any instance.'
          : 'Sources get what comes while they run (in a cluster, held for a source that moves, within its queue’s limits).'}
      </span>
      {#each errors('transport') as e, i (i)}<span class="error">{e}</span>{/each}
    </div>
    {#if isLog}
      <div class="field">
        <label for="tunnel-store">Store</label>
        <select id="tunnel-store" class="input" value={transport.store ?? ''} onchange={(e) => setTransport('store', e.currentTarget.value)}>
          <option value="">Default (the server's tunnel store)</option>
          {#each stores as s (s.name)}
            <option value={s.name}>{s.name} ({s.backend})</option>
          {/each}
        </select>
      </div>
      <div class="field">
        <label for="tunnel-retention">Kept for</label>
        <input id="tunnel-retention" class="input mono" value={transport.retention ?? ''} placeholder="Default (1d)" oninput={(e) => setTransport('retention', e.currentTarget.value)} />
        <span class="hint">Like <code>30m</code>, <code>6h</code>, <code>7d</code>; at least a minute. Older events go, read or not.</span>
      </div>
      <div class="field">
        <label for="tunnel-bytes">At most (bytes)</label>
        <input id="tunnel-bytes" class="input mono" type="number" min="1048576" value={transport.max_bytes ?? ''} placeholder="Default (268435456: 256 MiB)" oninput={(e) => setTransport('max_bytes', e.currentTarget.value ? Number(e.currentTarget.value) : undefined)} />
        <span class="hint">Beyond it, the oldest events go. At least 1 MiB.</span>
      </div>
    {/if}
    <div class="field">
      <span>Payload schema *</span>
      <span class="hint">The events’ shape: edges into this sink map to it, and edges after its tunnel sources start from it.</span>
      <FieldRows bind:rows />
      {#each errors('schema') as e, i (i)}<span class="error">{e}</span>{/each}
    </div>
  {:else}
    <p class="hint">
      Its events have its sink’s payload schema, and come by its sink’s transport ({isLog ? 'a log' : 'push'}); the server keeps the copy up to date.
    </p>
    {#if isLog}
      <div class="field">
        <label for="tunnel-start">Starts from</label>
        <select id="tunnel-start" class="input" value={typeof args.start_from === 'string' ? args.start_from : 'latest'} onchange={(e) => onchange('start_from', e.currentTarget.value === 'latest' ? undefined : e.currentTarget.value)}>
          <option value="latest">Now: what comes after it first runs</option>
          <option value="earliest">The start of the log: everything it still keeps</option>
        </select>
        <span class="hint">Only for its first run: afterwards it reads on from its place.</span>
        {#each errors('start_from') as e, i (i)}<span class="error">{e}</span>{/each}
      </div>
    {/if}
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

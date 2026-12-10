<script lang="ts">
  // Events from nodes' event logs (a debug sink's, say): one node's, or a
  // scene's merged. A page of history (older pages on request), then new
  // entries live from the stream, newest first. Filters by text and trace
  // (and node, scene-wide); pause holds new entries back; a row opens to
  // the payload and the event's metadata.
  import Pause from '@lucide/svelte/icons/pause';
  import Play from '@lucide/svelte/icons/play';
  import Eraser from '@lucide/svelte/icons/eraser';
  import Copy from '@lucide/svelte/icons/copy';
  import X from '@lucide/svelte/icons/x';
  import { openStream } from '../../lib/stream.svelte';
  import {
    entryKey,
    eventsStreamPath,
    nodeEvents,
    preview,
    sceneEvents,
    type EventEntry,
    type EventsFilter,
    type StreamEntries,
    type StreamGap,
    type StreamNode,
  } from '../../lib/events';

  let {
    sceneId,
    nodeId = null,
    nodes = [],
    nameOf,
    textSearch,
  }: {
    sceneId: string;
    /** One node's log; null = the scene's, merged. */
    nodeId?: string | null;
    /** Scene-wide: the nodes with a log now (for the node filter). */
    nodes?: { id: string; name: string }[];
    /** A node's display name (for origins and, scene-wide, the log's node). */
    nameOf: (id: string) => string;
    /** Some log offers text search. */
    textSearch: boolean;
  } = $props();

  const PAGE = 100;
  /** Entries kept on screen; older ones drop off (load them again with "Older"). */
  const MAX = 2000;

  let entries = $state<EventEntry[]>([]);
  let more = $state(false);
  let cursor = $state<string | null>(null);
  let loading = $state(false);
  let error = $state<string | null>(null);
  let problems = $state<string[]>([]);
  let missed = $state(0);
  let gap = $state(false);
  let expanded = $state(new Set<string>());

  // ---- filters ----

  let textInput = $state('');
  let text = $state('');
  let trace = $state('');
  let onlyNode = $state('');
  let debounce: ReturnType<typeof setTimeout> | undefined;
  $effect(() => {
    const value = textInput.trim();
    clearTimeout(debounce);
    debounce = setTimeout(() => (text = value), 300);
    return () => clearTimeout(debounce);
  });
  const filter = $derived<EventsFilter>({
    text: text || undefined,
    trace_id: trace || undefined,
    node_id: nodeId ? undefined : onlyNode || undefined,
  });

  // ---- history ----

  let generation = 0;
  async function load(older = false) {
    const mine = older ? generation : ++generation;
    loading = true;
    error = null;
    try {
      if (nodeId) {
        const oldest = older ? entries.at(-1)?.log_seq : undefined;
        const page = await nodeEvents(sceneId, nodeId, { ...filter, limit: PAGE, before_seq: oldest });
        if (mine !== generation) return;
        entries = older ? merge(entries, page.entries) : page.entries;
        more = page.more;
        problems = [];
      } else {
        const page = await sceneEvents(sceneId, { ...filter, limit: PAGE, cursor: older ? (cursor ?? undefined) : undefined });
        if (mine !== generation) return;
        entries = older ? merge(entries, page.entries) : page.entries;
        more = page.more;
        cursor = page.cursor;
        problems = page.problems;
      }
      if (!older) {
        gap = false;
        missed = 0;
      }
    } catch (e) {
      if (mine === generation) error = e instanceof Error ? e.message : String(e);
    } finally {
      if (mine === generation) loading = false;
    }
  }

  /** Newest first, each entry once. */
  function merge(a: EventEntry[], b: EventEntry[]): EventEntry[] {
    const seen = new Set(a.map(entryKey));
    const all = [...a, ...b.filter((e) => !seen.has(entryKey(e)))];
    all.sort((x, y) => (y.receive_time ?? 0) - (x.receive_time ?? 0) || (x.node_id < y.node_id ? -1 : x.node_id > y.node_id ? 1 : 0) || y.log_seq - x.log_seq);
    return all;
  }

  // ---- live ----

  let paused = $state(false);
  let held = $state<EventEntry[]>([]);
  /** Nodes whose log came back after going away: what came between is read again. */
  let gone = new Set<string>();

  function arrived(batch: StreamEntries) {
    missed += batch.missed;
    if (!batch.entries.length) return;
    if (paused) {
      held = [...held, ...batch.entries].slice(-MAX);
      return;
    }
    entries = merge(entries, batch.entries).slice(0, MAX);
  }

  $effect(() => {
    const path = eventsStreamPath(sceneId, nodeId, filter);
    // A filter change starts over: history first, then what arrives.
    void load();
    gone = new Set();
    const stream = openStream(path, {
      entries: arrived,
      node: (n: StreamNode) => {
        if (!n.connected) gone.add(n.node_id);
        else if (gone.delete(n.node_id)) void load();
      },
      gap: (_g: StreamGap) => (gap = true),
      problem: (p: { message: string }) => {
        if (!problems.includes(p.message)) problems = [...problems, p.message];
      },
    });
    return () => stream.close();
  });

  function resume() {
    paused = false;
    entries = merge(entries, held).slice(0, MAX);
    held = [];
  }

  function clear() {
    entries = [];
    held = [];
    more = false;
    cursor = null;
    missed = 0;
    gap = false;
  }

  function toggle(key: string) {
    const next = new Set(expanded);
    if (!next.delete(key)) next.add(key);
    expanded = next;
  }

  const time = (ms: number | null) =>
    ms === null ? '' : new Date(ms).toLocaleTimeString(undefined, { hour12: false }) + `.${String(ms % 1000).padStart(3, '0')}`;
  const stamp = (ms: number | null) => (ms === null ? '—' : new Date(ms).toISOString());
  const short = (id: string) => (id.length > 8 ? `…${id.slice(-6)}` : id);

  function copy(e: EventEntry) {
    void navigator.clipboard?.writeText(JSON.stringify(e.payload, null, 2));
  }
</script>

<div class="events">
  <div class="bar">
    {#if !nodeId && nodes.length > 1}
      <select class="input" bind:value={onlyNode} aria-label="Node">
        <option value="">Every log</option>
        {#each nodes as n (n.id)}<option value={n.id}>{n.name}</option>{/each}
      </select>
    {/if}
    {#if textSearch}
      <input class="input grow" type="search" placeholder="Search the contents" bind:value={textInput} />
    {:else}
      <span class="grow muted small">No text search in {nodeId ? 'this log' : 'these logs'}.</span>
    {/if}
    {#if trace}
      <span class="chip" title={trace}>
        trace {short(trace)}
        <button class="btn ghost icon tiny" type="button" aria-label="Show every trace" onclick={() => (trace = '')}><X size={12} /></button>
      </span>
    {/if}
    {#if paused}
      <button class="btn" type="button" onclick={resume} title="Show what arrived meanwhile and follow again">
        <Play size={16} strokeWidth={1.75} />{held.length ? `${held.length} new` : 'Resume'}
      </button>
    {:else}
      <button class="btn ghost icon" type="button" title="Pause: hold new events back" aria-label="Pause" onclick={() => (paused = true)}>
        <Pause size={16} strokeWidth={1.75} />
      </button>
    {/if}
    <button class="btn ghost icon" type="button" title="Clear the view (the log keeps them)" aria-label="Clear the view" onclick={clear}>
      <Eraser size={16} strokeWidth={1.75} />
    </button>
  </div>

  {#if error}<p class="notice danger small">{error}</p>{/if}
  {#each problems as p (p)}<p class="muted small">{p}</p>{/each}
  {#if missed || gap}
    <p class="muted small">
      Some events came faster than shown{missed ? ` (${missed} skipped)` : ''}.
      <button class="btn ghost small" type="button" onclick={() => load()}>Reload</button>
    </p>
  {/if}

  <div class="list" role="log" aria-live="polite">
    {#each entries as e (entryKey(e))}
      {@const key = entryKey(e)}
      <div class="entry" class:open={expanded.has(key)}>
        <button class="row" class:scene={!nodeId} type="button" onclick={() => toggle(key)} aria-expanded={expanded.has(key)}>
          <span class="time">{time(e.receive_time)}</span>
          {#if !nodeId}<span class="node" title={e.node_id}>{nameOf(e.node_id)}</span>{/if}
          <span class="origin" title="From {e.origin_node_id}">{nameOf(e.origin_node_id)}</span>
          <span class="payload">{preview(e)}</span>
        </button>
        {#if expanded.has(key)}
          <div class="details">
            <dl>
              <dt>Trace</dt>
              <dd>
                <code>{e.trace_id}</code>
                {#if !trace}<button class="btn ghost small" type="button" onclick={() => (trace = e.trace_id)}>Only this trace</button>{/if}
              </dd>
              <dt>Event</dt><dd><code>{e.event_id}</code></dd>
              <dt>From</dt><dd>{nameOf(e.origin_node_id)} · {e.hops} hop{e.hops === 1 ? '' : 's'}</dd>
              <dt>Made</dt><dd>{stamp(e.create_time)}</dd>
              <dt>Received</dt><dd>{stamp(e.receive_time)}{e.attempt > 1 ? ` · attempt ${e.attempt}` : ''}</dd>
              <dt>Size</dt><dd>{e.size} bytes · #{e.log_seq}{nodeId ? '' : ` in ${nameOf(e.node_id)}`}</dd>
            </dl>
            {#if e.payload_omitted}
              <p class="muted small">The payload wasn’t kept (larger than the log keeps or shows).</p>
            {:else}
              <div class="json">
                <button class="btn ghost icon tiny copy" type="button" title="Copy the payload" aria-label="Copy the payload" onclick={() => copy(e)}>
                  <Copy size={14} strokeWidth={1.75} />
                </button>
                <pre>{JSON.stringify(e.payload, null, 2)}</pre>
              </div>
            {/if}
          </div>
        {/if}
      </div>
    {:else}
      <p class="muted small empty">
        {loading ? 'Loading…' : text || trace || onlyNode ? 'Nothing matches.' : 'No events yet. They appear here as the log receives them.'}
      </p>
    {/each}
    {#if more}
      <button class="btn older" type="button" disabled={loading} onclick={() => load(true)}>{loading ? 'Loading…' : 'Older events'}</button>
    {/if}
  </div>
</div>

<style>
  .events {
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
  }

  .bar {
    display: flex;
    align-items: center;
    gap: var(--space-2);
  }

  .bar select {
    width: auto;
  }

  .grow {
    flex: 1;
    min-width: 0;
  }

  .chip {
    display: inline-flex;
    align-items: center;
    gap: var(--space-1);
    padding: 0 var(--space-1) 0 var(--space-2);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    font-family: var(--font-mono);
    font-size: var(--text-xs);
    white-space: nowrap;
  }

  .tiny {
    padding: 2px;
  }

  .list {
    flex: 1;
    min-height: 120px;
    overflow: auto;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--surface-2);
    font-size: var(--text-xs);
  }

  .entry + .entry {
    border-top: 1px solid var(--border);
  }

  .row {
    display: grid;
    grid-template-columns: max-content minmax(4em, 10em) 1fr;
    gap: var(--space-2);
    width: 100%;
    padding: 2px var(--space-2);
    border: 0;
    background: none;
    color: inherit;
    font: inherit;
    text-align: left;
    cursor: pointer;
    line-height: 1.6;
  }

  .row.scene {
    grid-template-columns: max-content minmax(4em, 10em) minmax(4em, 10em) 1fr;
  }

  .row:hover,
  .entry.open .row {
    background: var(--surface-hover);
  }

  .time {
    color: var(--text-faint);
    font-family: var(--font-mono);
  }

  .node {
    color: var(--accent);
  }

  .node,
  .origin {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .origin {
    color: var(--text-muted);
  }

  .payload {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-family: var(--font-mono);
  }

  .details {
    padding: var(--space-2) var(--space-3);
    background: var(--surface);
  }

  dl {
    display: grid;
    grid-template-columns: max-content 1fr;
    gap: 2px var(--space-3);
    margin: 0 0 var(--space-2);
  }

  dt {
    color: var(--text-muted);
  }

  dd {
    margin: 0;
    overflow-wrap: anywhere;
  }

  .json {
    position: relative;
  }

  .copy {
    position: absolute;
    top: var(--space-1);
    right: var(--space-1);
  }

  pre {
    margin: 0;
    max-height: 24em;
    overflow: auto;
    padding: var(--space-2);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--surface-2);
    font-family: var(--font-mono);
    font-size: var(--text-xs);
  }

  .empty {
    padding: var(--space-3);
  }

  .older {
    display: block;
    margin: var(--space-2) auto;
  }
</style>

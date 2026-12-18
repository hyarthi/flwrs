<script lang="ts" module>
  /** The drag-and-drop type of a palette entry (its data: the plugin id). */
  export const PLUGIN_DRAG_TYPE = 'application/x-flwrs-plugin';
</script>

<script lang="ts">
  import { pluginIcon } from '../../lib/pluginIcon';
  // The installed plugins, a page at a time as the list scrolls (built-in
  // node types first, then by id; the search asks the server: id, name or
  // type): drag one onto the canvas (or click it) to add a node.
  import { tick, untrack } from 'svelte';
  import { SvelteSet } from 'svelte/reactivity';
  import { pluginIconUrl, pluginPage, type Plugin } from '../../lib/sceneView';

  let {
    disabled = false,
    onadd,
    onloaded,
  }: { disabled?: boolean; onadd: (plugin: Plugin) => void; onloaded?: (plugins: Plugin[]) => void } = $props();

  /** Plugins asked for at a time. */
  const PAGE = 50;

  let filter = $state('');
  /** The search as asked: `filter` once typing paused. */
  let sent = $state('');
  let timer: ReturnType<typeof setTimeout> | undefined;
  function typed(value: string) {
    filter = value;
    clearTimeout(timer);
    timer = setTimeout(() => (sent = value.trim()), 250);
  }

  let plugins = $state<Plugin[]>([]);
  /** How many match: null until the first answer. */
  let total = $state<number | null>(null);
  let loading = $state(false);
  let error = $state<string | null>(null);
  /** Bumped by each new search: answers to an older one are dropped. */
  let generation = 0;

  let search: HTMLInputElement;
  let list: HTMLDivElement;
  let sentinel = $state<HTMLDivElement>();

  /** Puts the cursor in the search box (the editor's `/` shortcut). */
  export function focusSearch() {
    search?.focus();
    search?.select();
  }
  const failedIcons = new SvelteSet<string>();

  const done = $derived(total !== null && plugins.length >= total);

  async function more() {
    if (loading || done) return;
    const gen = generation;
    loading = true;
    try {
      const params = new URLSearchParams({ offset: String(plugins.length), limit: String(PAGE) });
      if (sent) params.set('q', sent);
      const page = await pluginPage(params.toString());
      if (gen !== generation) return;
      const seen = new Set(plugins.map((p) => p.id));
      plugins = [...plugins, ...page.plugins.filter((p) => !seen.has(p.id))];
      total = page.total;
      error = null;
      onloaded?.(page.plugins);
    } catch (e) {
      if (gen === generation) error = `Couldn't load the plugins: ${e instanceof Error ? e.message : e}`;
      return;
    } finally {
      if (gen === generation) loading = false;
    }
    // The end of the list still in view: the next page at once.
    await tick();
    if (gen === generation && inView()) more();
  }

  function inView(): boolean {
    if (!sentinel || !list) return false;
    return sentinel.getBoundingClientRect().top < list.getBoundingClientRect().bottom + 200;
  }

  // A new search starts over.
  $effect(() => {
    void sent;
    untrack(() => {
      generation++;
      plugins = [];
      total = null;
      loading = false;
      error = null;
      more();
    });
  });

  // Scrolled near the end: the next page.
  $effect(() => {
    if (!sentinel) return;
    const observer = new IntersectionObserver((entries) => entries.some((e) => e.isIntersecting) && more(), {
      root: list,
      rootMargin: '0px 0px 200px 0px',
    });
    observer.observe(sentinel);
    return () => observer.disconnect();
  });
</script>

<aside class="palette" aria-label="Plugins">
  <input
    class="input"
    type="search"
    placeholder="Search plugins ( / )"
    aria-label="Search plugins by id, name or type"
    title="Search by id, name or type; / to get here, Esc to clear"
    bind:this={search}
    value={filter}
    oninput={(e) => typed(e.currentTarget.value)}
    onkeydown={(e) => {
      if (e.key === 'Escape' && filter) {
        e.stopPropagation();
        typed('');
      }
    }}
  />
  <div class="list" bind:this={list}>
    {#if total === 0 && !sent}
      <p class="muted small">No plugins installed yet. Install some on the <a href="/plugins">Plugins</a> page.</p>
    {:else if total === 0}
      <p class="muted small">No plugin matches “{sent}”.</p>
    {/if}
    {#each plugins as plugin (plugin.id)}
      {@const Icon = pluginIcon(plugin.id, plugin.type)}
      <button
        class="entry"
        type="button"
        draggable={!disabled && plugin.installed}
        disabled={disabled || !plugin.installed}
        style:--node-color={plugin.ui?.color ?? undefined}
        title={plugin.installed
          ? `${plugin.description ?? plugin.name}\n${plugin.id} ${plugin.version} · ${plugin.type.toLowerCase()}${plugin.ui?.categories.length ? ` · ${plugin.ui.categories.join(', ')}` : ''}\nDrag onto the canvas, or click to add`
          : `${plugin.id}: its files are missing on the server`}
        ondragstart={(e) => {
          e.dataTransfer?.setData(PLUGIN_DRAG_TYPE, plugin.id);
          if (e.dataTransfer) e.dataTransfer.effectAllowed = 'copy';
        }}
        onclick={() => onadd(plugin)}
      >
        <span class="icon" aria-hidden="true">
          {#if plugin.ui?.icon && !failedIcons.has(plugin.id)}
            <img src={pluginIconUrl(plugin.id)} alt="" width="16" height="16" onerror={() => failedIcons.add(plugin.id)} />
          {:else}
            <Icon size={14} strokeWidth={1.75} />
          {/if}
        </span>
        <span class="name">{plugin.name}</span>
        <span class="type">{plugin.type.slice(0, 1)}</span>
      </button>
    {/each}
    {#if error}
      <p class="muted small">{error} <button class="btn ghost small" type="button" onclick={more}>Retry</button></p>
    {:else if loading}
      <p class="muted small loading"><span class="spinner" aria-hidden="true"></span>Loading plugins…</p>
    {/if}
    {#if !done && !error}<div class="sentinel" bind:this={sentinel} aria-hidden="true"></div>{/if}
  </div>
</aside>

<style>
  .palette {
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
    width: 220px;
    min-height: 0;
    padding: var(--space-3);
    border-right: 1px solid var(--border);
    background: var(--surface);
  }

  .list {
    display: flex;
    flex-direction: column;
    gap: 0;
    min-height: 0;
    overflow: auto;
  }

  .small {
    font-size: var(--text-sm);
  }

  .loading {
    display: flex;
    align-items: center;
    gap: var(--space-2);
  }

  .sentinel {
    flex: none;
    height: 1px;
  }

  .entry {
    --node-color: var(--accent);
    display: flex;
    align-items: center;
    gap: var(--space-2);
    width: 100%;
    margin-bottom: 2px;
    padding: var(--space-1) var(--space-2);
    border: 1px solid var(--border);
    border-left: 3px solid var(--node-color);
    border-radius: var(--radius-sm);
    background: var(--surface);
    color: var(--text);
    font: inherit;
    font-size: var(--text-sm);
    text-align: left;
    cursor: grab;
  }

  .entry:hover:not(:disabled) {
    background: var(--surface-hover);
  }

  .entry:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .icon {
    display: grid;
    place-items: center;
    flex: none;
    width: 20px;
    height: 20px;
    color: var(--node-color);
  }

  .icon img {
    object-fit: contain;
  }

  .name {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .type {
    color: var(--text-faint);
    font-family: var(--font-mono);
    font-size: var(--text-xs);
  }
</style>

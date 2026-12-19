<script lang="ts">
  // Cluster mode: which instance the server page shows. A button naming the
  // chosen one; it opens a list of the live instances, a page at a time from
  // the server, searchable there (id, state, labels as `zone=a`; every word
  // must match); arrows move across pages, PageUp / PageDown jump.
  import ChevronDown from '@lucide/svelte/icons/chevron-down';
  import Search from '@lucide/svelte/icons/search';
  import { untrack } from 'svelte';
  import { getInstances, type Instance } from '../../lib/cluster.svelte';
  import { pageInfo } from '../../lib/paging';
  import Pager from '../Pager.svelte';

  const PAGE = 8;

  let {
    selected,
    onselect,
    inline = false,
  }: {
    selected: string | null;
    onselect: (id: string) => void;
    /** The list opens in the flow, below the button, not over the page (in a dialog, which would cut it off). */
    inline?: boolean;
  } = $props();

  let open = $state(false);
  let query = $state('');
  /** The search as asked: `query` once typing paused. */
  let sent = $state('');
  let timer: ReturnType<typeof setTimeout> | undefined;
  let pageNo = $state(0);
  /** Index of the highlighted row on the page. */
  let active = $state(0);
  let rows = $state<Instance[]>([]);
  let total = $state(0);
  let failed = $state<string | null>(null);
  /** The chosen one as last seen (its labels on the button). */
  let current = $state<Instance | null>(null);
  let root: HTMLDivElement;
  let input = $state<HTMLInputElement>();
  /** Answers to an older ask are dropped. */
  let asked = 0;

  const page = $derived(pageInfo(pageNo * PAGE, PAGE, total, rows.length));

  async function fetchPage(q: string, n: number, then?: 'first' | 'last') {
    const ask = ++asked;
    try {
      const params = new URLSearchParams({ alive: 'true', offset: String(n * PAGE), limit: String(PAGE) });
      if (q) params.set('q', q);
      const answer = await getInstances(params.toString());
      if (ask !== asked) return;
      rows = answer.instances;
      total = answer.total;
      failed = null;
      const mine = rows.find((i) => i.id === selected);
      if (mine) current = mine;
      if (then === 'last') active = Math.max(0, rows.length - 1);
      else if (then === 'first') active = 0;
      else active = Math.min(active, Math.max(0, rows.length - 1));
    } catch (e) {
      if (ask === asked) failed = e instanceof Error ? e.message : String(e);
    }
  }

  // The chosen one's labels, before the list is ever opened.
  $effect(() => {
    const id = selected;
    if (!id || current?.id === id) return;
    untrack(() => {
      getInstances(new URLSearchParams({ alive: 'true', q: id, limit: String(PAGE) }).toString())
        .then((answer) => (current = answer.instances.find((i) => i.id === id) ?? current))
        .catch(() => {});
    });
  });

  function typed() {
    clearTimeout(timer);
    timer = setTimeout(() => {
      sent = query.trim();
      pageNo = 0;
      fetchPage(sent, 0, 'first');
    }, 200);
  }

  function goTo(n: number, then?: 'first' | 'last') {
    pageNo = Math.max(0, Math.min(n, page.pages - 1));
    fetchPage(sent, pageNo, then);
  }

  function toggle() {
    open = !open;
    if (open) {
      query = '';
      sent = '';
      pageNo = 0;
      active = 0;
      fetchPage('', 0, 'first');
      queueMicrotask(() => input?.focus());
    }
  }

  function pick(id: string) {
    open = false;
    current = rows.find((i) => i.id === id) ?? current;
    if (id !== selected) onselect(id);
  }

  function key(e: KeyboardEvent) {
    if (e.key === 'Escape') {
      open = false;
    } else if (e.key === 'ArrowDown') {
      e.preventDefault();
      if (active < rows.length - 1) active++;
      else if (pageNo < page.pages - 1) goTo(pageNo + 1, 'first');
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      if (active > 0) active--;
      else if (pageNo > 0) goTo(pageNo - 1, 'last');
    } else if (e.key === 'PageDown') {
      e.preventDefault();
      if (pageNo < page.pages - 1) goTo(pageNo + 1, 'first');
    } else if (e.key === 'PageUp') {
      e.preventDefault();
      if (pageNo > 0) goTo(pageNo - 1, 'first');
    } else if (e.key === 'Enter' && rows[active]) {
      e.preventDefault();
      pick(rows[active].id);
    }
  }

  function outside(e: MouseEvent) {
    if (open && !root.contains(e.target as Node)) open = false;
  }
</script>

<svelte:window onclick={outside} />

<div class="picker" class:inline bind:this={root}>
  <span class="muted small">Instance</span>
  <button class="btn" type="button" aria-haspopup="listbox" aria-expanded={open} onclick={toggle}>
    <span class="mono">{selected ?? 'Choose…'}</span>
    {#if current}
      {#each Object.entries(current.labels).slice(0, 2) as [k, v] (k)}<span class="badge mono">{k}={v}</span>{/each}
    {/if}
    <ChevronDown size={14} strokeWidth={1.75} />
  </button>
  {#if open}
    <div class="card menu" class:inline>
      <label class="search">
        <Search size={14} strokeWidth={1.75} />
        <input
          bind:this={input}
          class="input"
          type="search"
          placeholder="Id, state or label (zone=a)"
          aria-label="Filter instances"
          bind:value={query}
          oninput={typed}
          onkeydown={key}
        />
      </label>
      <ul role="listbox" aria-label="Instances">
        {#each rows as i, n (i.id)}
          <li
            role="option"
            aria-selected={i.id === selected}
            class:active={n === active}
            onclick={() => pick(i.id)}
            onmouseenter={() => (active = n)}
            onkeydown={key}
          >
            <span class="mono">{i.id}</span>
            {#if i.state !== 'active'}<span class="badge warn">{i.state}</span>{/if}
            {#if i.assigner}<span class="badge">assigner</span>{/if}
            <span class="labels">
              {#each Object.entries(i.labels) as [k, v] (k)}<span class="badge mono">{k}={v}</span>{/each}
            </span>
          </li>
        {:else}
          <li class="muted none">{failed ?? (sent ? `No live instance matches “${sent}”.` : 'No live instance.')}</li>
        {/each}
      </ul>
      <Pager {page} onpage={(n) => goTo(n, 'first')} label="instances" />
    </div>
  {/if}
</div>

<style>
  .picker {
    position: relative;
    display: inline-flex;
    align-items: center;
    gap: var(--space-2);
  }

  .picker.inline {
    display: flex;
    flex-wrap: wrap;
  }

  .small {
    font-size: var(--text-sm);
  }

  .btn {
    display: inline-flex;
    align-items: center;
    gap: var(--space-2);
  }

  .menu {
    position: absolute;
    top: calc(100% + var(--space-1));
    right: 0;
    z-index: 20;
    min-width: 340px;
    max-width: 520px;
    padding: var(--space-2);
    box-shadow: var(--shadow);
  }

  .menu.inline {
    position: static;
    flex: 1 0 100%;
    max-width: none;
    box-shadow: none;
  }

  .search {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    padding: 0 var(--space-1) var(--space-2);
    color: var(--text-muted);
  }

  .search .input {
    flex: 1;
  }

  ul {
    list-style: none;
    margin: 0;
    padding: 0;
  }

  li {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-1) var(--space-2);
    padding: var(--space-2);
    border-radius: var(--radius-sm, 4px);
    cursor: pointer;
  }

  li.active {
    background: var(--surface-hover, var(--bg-muted));
  }

  li[aria-selected='true'] .mono:first-child {
    font-weight: 600;
  }

  li.none {
    cursor: default;
  }

  .labels {
    display: inline-flex;
    flex-wrap: wrap;
    gap: var(--space-1);
    margin-left: auto;
  }
</style>

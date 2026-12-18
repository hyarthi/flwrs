<script lang="ts">
  // A list's search box, bound to its `RemotePaging` (a new search starts at page 1).
  import Search from '@lucide/svelte/icons/search';
  import X from '@lucide/svelte/icons/x';
  import type { RemotePaging } from '../lib/paging.svelte';

  let { paging, placeholder = 'Search', label }: { paging: RemotePaging; placeholder?: string; label: string } = $props();
</script>

<span class="search">
  <Search size={14} strokeWidth={1.75} aria-hidden="true" />
  <input class="input" type="search" aria-label={label} {placeholder} value={paging.query} oninput={(e) => (paging.query = e.currentTarget.value)} />
  {#if paging.query}
    <button class="btn ghost icon" type="button" aria-label="Clear the search" onclick={() => (paging.query = '')}><X size={14} strokeWidth={1.75} /></button>
  {/if}
</span>

<style>
  .search {
    position: relative;
    display: inline-flex;
    align-items: center;
    width: min(100%, 260px);
    color: var(--text-muted);
  }

  .search > :global(svg) {
    position: absolute;
    left: var(--space-2);
    pointer-events: none;
  }

  .search input {
    width: 100%;
    padding-left: calc(var(--space-2) + 20px);
    padding-right: calc(var(--space-2) + 20px);
  }

  .search input::-webkit-search-cancel-button {
    display: none;
  }

  .search input {
    font-size: var(--text-sm);
  }

  .search button {
    position: absolute;
    right: 2px;
    width: 28px;
    height: 28px;
  }
</style>

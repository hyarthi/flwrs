<script lang="ts">
  // "11–20 of 37" with previous / next, and optionally a page size; nothing
  // when everything fits on one page (and there's no size to pick).
  import ChevronLeft from '@lucide/svelte/icons/chevron-left';
  import ChevronRight from '@lucide/svelte/icons/chevron-right';
  import type { PageInfo } from '../lib/paging';
  import { AUTO } from '../lib/paging.svelte';

  let {
    page,
    onpage,
    label = 'rows',
    sizes = [],
    size,
    onsize,
  }: {
    page: PageInfo;
    onpage: (page: number) => void;
    label?: string;
    /** Page sizes to pick from (none: no choice); `AUTO`: as many as fit. */
    sizes?: number[];
    size?: number;
    onsize?: (size: number) => void;
  } = $props();

  const fixed = $derived(sizes.filter((n) => n !== AUTO));
  const choose = $derived(sizes.length > 1 && onsize !== undefined && page.total > Math.min(page.shown, ...fixed));
</script>

{#if page.pages > 1 || choose}
  <nav class="pager" aria-label={`Pages of ${label}`}>
    {#if choose}
      <label class="size muted">
        Per page
        <select class="input" value={size} onchange={(e) => onsize?.(Number(e.currentTarget.value))}>
          {#each sizes as n (n)}<option value={n}>{n === AUTO ? 'Auto' : n}</option>{/each}
        </select>
      </label>
    {/if}
    <span class="muted count">{page.shown ? `${page.first + 1}–${page.first + page.shown}` : '0'} of {page.total}</span>
    <button class="btn ghost icon" type="button" aria-label="Previous page" disabled={page.page === 0} onclick={() => onpage(page.page - 1)}>
      <ChevronLeft size={16} strokeWidth={1.75} />
    </button>
    <button class="btn ghost icon" type="button" aria-label="Next page" disabled={page.page >= page.pages - 1} onclick={() => onpage(page.page + 1)}>
      <ChevronRight size={16} strokeWidth={1.75} />
    </button>
  </nav>
{/if}

<style>
  .pager {
    display: flex;
    align-items: center;
    justify-content: flex-end;
    gap: var(--space-1);
    padding: var(--space-2) var(--space-3);
    font-size: var(--text-sm);
  }

  .count {
    margin-right: var(--space-2);
  }

  .size {
    display: inline-flex;
    align-items: center;
    gap: var(--space-2);
    margin-right: auto;
  }

  .size select {
    height: 28px;
    padding-right: var(--space-6, 1.75rem);
    font-size: var(--text-sm);
  }
</style>

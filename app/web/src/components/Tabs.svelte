<script lang="ts" module>
  // Tabs as links (route-driven, e.g. a scene's Layout / Stats) or as
  // buttons (local state, e.g. inside the node modal).
  export interface Tab {
    id: string;
    label: string;
    href?: string;
    /** Shown beside the label (e.g. how many rows the tab lists). */
    count?: number;
    /** The count asks for attention. */
    alert?: boolean;
  }
</script>

<script lang="ts">
  // `strong`: bold labels, for a page's own tabs when smaller toggles sit
  // below them (e.g. the server page's Forms | TOML).
  let { tabs, active, onselect, strong = false }: { tabs: Tab[]; active: string; onselect?: (id: string) => void; strong?: boolean } = $props();
</script>

{#snippet count(tab: Tab)}
  {#if tab.count !== undefined}<span class="count" class:alert={tab.alert && tab.count > 0}>{tab.count}</span>{/if}
{/snippet}

<div class="tabs" class:strong role="tablist">
  {#each tabs as tab (tab.id)}
    {#if tab.href}
      <a href={tab.href} role="tab" aria-selected={active === tab.id} class:active={active === tab.id}>{tab.label}{@render count(tab)}</a>
    {:else}
      <button type="button" role="tab" aria-selected={active === tab.id} class:active={active === tab.id} onclick={() => onselect?.(tab.id)}>
        {tab.label}{@render count(tab)}
      </button>
    {/if}
  {/each}
</div>

<style>
  .tabs {
    display: flex;
    gap: var(--space-1);
    border-bottom: 1px solid var(--border);
  }

  a,
  button {
    position: relative;
    padding: var(--space-2) var(--space-3);
    border: 0;
    background: none;
    color: var(--text-muted);
    font: inherit;
    font-weight: 500;
    cursor: pointer;
  }

  .strong a,
  .strong button {
    font-weight: 600;
  }

  a:hover,
  button:hover {
    color: var(--text);
  }

  .active {
    color: var(--text);
  }

  .count {
    margin-left: var(--space-2);
    padding: 0 var(--space-2);
    border-radius: 999px;
    background: var(--surface-2);
    color: var(--text-muted);
    font-size: var(--text-xs);
    font-weight: 500;
  }

  .count.alert {
    background: var(--danger-soft);
    color: var(--danger);
  }

  .active::after {
    content: '';
    position: absolute;
    inset: auto var(--space-2) -1px;
    height: 2px;
    border-radius: 2px;
    background: var(--accent);
  }
</style>

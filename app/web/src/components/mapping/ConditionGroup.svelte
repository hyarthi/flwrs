<script lang="ts">
  // A condition group in the edge dialog: how its items combine (all, any,
  // none), its comparisons (field, operator, value) and nested groups.
  // Field inputs offer the source's paths, and take a field dropped from
  // the schema tree.
  import Plus from '@lucide/svelte/icons/plus';
  import X from '@lucide/svelte/icons/x';
  import Self from './ConditionGroup.svelte';
  import { FIELD_DRAG_TYPE, OPS, newCompare, newGroup, readDraggedField, takesValue, type Group } from '../../lib/mapping';

  let {
    group,
    paths,
    listId,
    onchange,
    onremove,
    depth = 0,
  }: {
    group: Group;
    /** The source's field paths (for the datalist). */
    paths: string[];
    listId: string;
    onchange: () => void;
    onremove?: () => void;
    depth?: number;
  } = $props();

  const COMBINE = [
    { value: 'all', label: 'all of' },
    { value: 'any', label: 'any of' },
    { value: 'none', label: 'none of' },
  ];

  function remove(id: number) {
    group.items = group.items.filter((i) => i.id !== id);
    onchange();
  }

  function drop(e: DragEvent, item: { field: string }) {
    const dropped = readDraggedField(e);
    if (!dropped || dropped.side !== 'source') return;
    e.preventDefault();
    item.field = dropped.path;
    onchange();
  }

  const accepts = (e: DragEvent) => {
    if (e.dataTransfer?.types.includes(FIELD_DRAG_TYPE)) e.preventDefault();
  };

  const PLACEHOLDER: Record<string, string> = {
    in: 'a, b, c',
    not_in: 'a, b, c',
    matches: '^err',
  };
</script>

<div class="group" class:nested={depth > 0}>
  <div class="head">
    <span class="muted">Events meeting</span>
    <select class="input combine" bind:value={group.combine} onchange={onchange} aria-label="How the conditions combine">
      {#each COMBINE as c (c.value)}<option value={c.value}>{c.label}</option>{/each}
    </select>
    <span class="muted">these:</span>
    {#if onremove}
      <button class="btn ghost icon end" type="button" aria-label="Remove the group" onclick={onremove}><X size={14} strokeWidth={1.75} /></button>
    {/if}
  </div>

  {#each group.items as item (item.id)}
    {#if item.type === 'group'}
      <Self group={item} {paths} {listId} {onchange} depth={depth + 1} onremove={() => remove(item.id)} />
    {:else}
      <div class="compare">
        <input
          class="input mono field"
          placeholder="field.path"
          list={listId}
          bind:value={item.field}
          oninput={onchange}
          ondragover={accepts}
          ondrop={(e) => drop(e, item)}
          aria-label="Field"
        />
        <select class="input op" bind:value={item.op} onchange={onchange} aria-label="Operator">
          {#each OPS as o (o.op)}<option value={o.op}>{o.label}</option>{/each}
        </select>
        {#if takesValue(item.op)}
          <input
            class="input mono value"
            placeholder={PLACEHOLDER[item.op] ?? 'value'}
            bind:value={item.value}
            oninput={onchange}
            aria-label="Value"
            title="A number, true / false, or text (quote it to keep digits as text); a list: values separated by commas"
          />
        {:else}
          <span class="value"></span>
        {/if}
        <button class="btn ghost icon" type="button" aria-label="Remove the condition" onclick={() => remove(item.id)}><X size={14} strokeWidth={1.75} /></button>
      </div>
    {/if}
  {/each}

  <div class="add">
    <button class="btn ghost" type="button" onclick={() => { group.items = [...group.items, newCompare()]; onchange(); }}><Plus size={14} strokeWidth={1.75} />Condition</button>
    {#if depth < 4}
      <button class="btn ghost" type="button" onclick={() => { group.items = [...group.items, newGroup(group.combine === 'all' ? 'any' : 'all')]; onchange(); }}><Plus size={14} strokeWidth={1.75} />Group</button>
    {/if}
  </div>
</div>

<style>
  .group {
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
  }

  .group.nested {
    padding: var(--space-2);
    border: 1px dashed var(--border-strong);
    border-radius: var(--radius);
  }

  .head,
  .compare {
    display: flex;
    align-items: center;
    gap: var(--space-1);
  }

  .head {
    font-size: var(--text-sm);
  }

  .combine {
    width: auto;
  }

  .end {
    margin-left: auto;
  }

  .field {
    flex: 1.2;
    min-width: 80px;
  }

  .op {
    width: 130px;
    flex: none;
  }

  .value {
    flex: 1;
    min-width: 60px;
  }

  .mono {
    font-family: var(--font-mono);
    font-size: var(--text-xs);
  }

  .add {
    display: flex;
    gap: var(--space-1);
  }

  .muted {
    color: var(--text-muted);
  }
</style>

<script lang="ts">
  // Scenes with where they're placed and run, their load, what a move would
  // lose, and moving and unpinning them by hand. On an instance's page
  // (`onInstance`), with the state it reports for each.
  import Pin from '@lucide/svelte/icons/pin';
  import ConfirmDialog from '../ConfirmDialog.svelte';
  import LoadCell from './LoadCell.svelte';
  import ModeMark from '../scene/ModeMark.svelte';
  import { describeSlots, slotCount } from '../../lib/slots';
  import MoveSceneDialog from './MoveSceneDialog.svelte';
  import { describeMobility, describeTarget, instancePath, unpinScene, type InstanceScene, type Placement } from '../../lib/cluster.svelte';

  let { rows, onInstance = null }: { rows: (Placement & Partial<InstanceScene>)[]; onInstance?: string | null } = $props();

  const STATES = {
    RUNNING: { label: 'running', tone: 'ok' },
    WAITING: { label: 'waiting', tone: 'warn' },
    FAILED: { label: 'failed', tone: 'danger' },
    STOPPED: { label: 'stopped', tone: '' },
  };

  let moving = $state<Placement | null>(null);
  let unpinning = $state<Placement | null>(null);
</script>

{#snippet instance(id: string)}
  {#if id === onInstance}<span class="mono">{id}</span>{:else}<a class="mono" href={instancePath(id)}>{id}</a>{/if}
{/snippet}

<table class="table">
  <thead><tr><th>Scene</th>{#if onInstance}<th>State</th>{/if}<th>Placed on</th><th>Running on</th><th>Load</th><th>A move</th><th><span class="sr-only">Actions</span></th></tr></thead>
  <tbody>
    {#each rows as a (a.scene_id)}
      <tr>
        <td><span class="named"><ModeMark mode={a.mode ?? 'hot'} /><a href={`/scenes/by-id/${encodeURIComponent(a.scene_id)}`}>{a.scene_name ?? a.scene_id}</a></span></td>
        {#if onInstance}
          <td>
            {#if a.state}<span class="badge {STATES[a.state].tone}">{STATES[a.state].label}</span>{:else}<span class="muted">—</span>{/if}
            {#if a.nodes && a.running_nodes !== a.nodes}<span class="small muted">{a.running_nodes} of {a.nodes} nodes</span>{/if}
          </td>
        {/if}
        <td>
          {#if !a.assigned}<span class="badge warn" title="Disabled or deleted: its instance is stopping it">stopping</span>
          {:else if a.replicas?.length}
            <ul class="hosts">
              {#each a.replicas as r (r.node_id)}
                <li>
                  <a class="mono small" href={`/scenes/by-id/${encodeURIComponent(a.scene_id)}/nodes/by-id/${encodeURIComponent(r.node_id)}`} title="The node">{r.node_id.slice(-6)}</a>:
                  {#each r.instances as i, k (i)}{k ? ', ' : ''}{@render instance(i)}{@const p = r.partitions?.find((h) => h.instance_id === i)}{#if p && !r.single}<span class="small muted" title="Its partitions"> ({describeSlots(p.slots)})</span>{/if}{/each}
                  {#if !r.instances.length}<span class="badge danger">nowhere</span>{/if}
                </li>
              {/each}
            </ul>
            {#if a.problem}<span class="block small muted">{a.problem}</span>{/if}
          {:else if a.hosts && (a.hosts.length > 1 || slotCount(a.hosts[0]?.slots ?? []) > 1)}
            <ul class="hosts">
              {#each a.hosts as h (h.instance_id)}
                <li>{@render instance(h.instance_id)} <span class="small muted" title="Its slots">slots {describeSlots(h.slots)}</span></li>
              {/each}
            </ul>
          {:else if a.instance_id}{@render instance(a.instance_id)}
          {:else}<span class="badge danger">nowhere</span><span class="block small muted">{a.problem ?? 'no instance can run it'}</span>{/if}
          {#if a.pin}
            {#if a.pin_held}
              <span class="badge" title="Held there by an operator: while it can’t run there, it doesn’t run at all"><Pin size={12} strokeWidth={2} />held{a.pin.instance === a.instance_id ? '' : ` on ${describeTarget(a.pin)}`}</span>
            {:else}
              <span class="badge" title="Kept there by an operator: it runs elsewhere only while it can’t run there"><Pin size={12} strokeWidth={2} />pinned{a.pin.instance === a.instance_id ? '' : ` to ${describeTarget(a.pin)}`}</span>
            {/if}
          {/if}
        </td>
        <td>
          {#if a.running_on}
            {@render instance(a.running_on)}
            {#if a.instance_id && a.running_on !== a.instance_id}<span class="badge warn">moving</span>{/if}
          {:else}
            <span class="muted">—</span>
          {/if}
        </td>
        <td>{#if a.load}<LoadCell brief load={a.load} />{:else}<span class="muted">—</span>{/if}</td>
        <td>
          {#if a.mobility}
            <span title={describeMobility(a.mobility)}>
              {#if a.mobility.mobility === 'lossless'}<span class="badge ok">loses nothing</span>
              {:else if a.mobility.mobility === 'drainable'}<span class="badge">drained first</span>
              {:else}<span class="badge warn">loses local state</span>{/if}
              {#if !a.mobility.may_rebalance}<span class="badge warn" title="Rebalancing leaves it: a move would lose something">not rebalanced</span>{/if}
            </span>
          {:else}
            <span class="muted">—</span>
          {/if}
        </td>
        <td class="actions">
          {#if a.pin}<button class="btn ghost" type="button" onclick={() => (unpinning = a)}>Unpin</button>{/if}
          {#if a.assigned}<button class="btn" type="button" onclick={() => (moving = a)}>Move…</button>{/if}
        </td>
      </tr>
    {:else}
      <tr><td colspan={onInstance ? 7 : 6} class="muted">No scene matches.</td></tr>
    {/each}
  </tbody>
</table>

{#if moving}
  <MoveSceneDialog scene={moving} onclose={() => (moving = null)} />
{/if}

{#if unpinning}
  <ConfirmDialog
    title={`Unpin ${unpinning.scene_name ?? unpinning.scene_id}?`}
    confirm="Unpin"
    onconfirm={async () => {
      await unpinScene(unpinning!.scene_id);
    }}
    onclose={() => (unpinning = null)}
  >
    <p>It stays where it runs, and is placed and rebalanced like any other scene from now on.</p>
  </ConfirmDialog>
{/if}

<style>
  .named {
    display: inline-flex;
    align-items: center;
    gap: var(--space-1);
  }
  .hosts {
    list-style: none;
    margin: 0;
    padding: 0;
  }
  .block {
    display: block;
  }

  .small {
    font-size: var(--text-sm);
  }

  .badge {
    margin-right: var(--space-1);
  }

  .actions {
    text-align: right;
    white-space: nowrap;
  }
</style>

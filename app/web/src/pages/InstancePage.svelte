<script lang="ts">
  // One cluster instance, live from `/cluster/instances/by-id/{id}/stream`:
  // the overview page for a single instance (its scenes by state, rates, hub,
  // memory and disk), its load against its capacity, its scenes, the moves to
  // and from it and its open issues. Everything is as it last reported to the
  // cluster database (every 2 s), so a stuck or gone one still shows. Charts
  // come from the samples collected while the page is open.
  import ArrowLeft from '@lucide/svelte/icons/arrow-left';
  import Crown from '@lucide/svelte/icons/crown';
  import { untrack } from 'svelte';
  import ListSearch from '../components/ListSearch.svelte';
  import Page from '../components/Page.svelte';
  import Pager from '../components/Pager.svelte';
  import DrainDialog from '../components/cluster/DrainDialog.svelte';
  import IssuesTable from '../components/cluster/IssuesTable.svelte';
  import { absolute } from '../components/cluster/LoadCell.svelte';
  import MovesTable from '../components/cluster/MovesTable.svelte';
  import PlacementsTable from '../components/cluster/PlacementsTable.svelte';
  import TimeCharts, { LOAD_CHART, RATE_CHART, USE_CHART } from '../components/overview/TimeCharts.svelte';
  import UsageMeters from '../components/overview/UsageMeters.svelte';
  import { formatBytes } from '../components/node/uploads';
  import { api, ApiError } from '../lib/api';
  import RefreshButton from '../components/cluster/RefreshButton.svelte';
  import { age, capacityOf, refreshInstance, stateOf, type InstanceView } from '../lib/cluster.svelte';
  import { DIMENSIONS, percent } from '../lib/load';
  import { History, type Sample } from '../lib/overview';
  import { RemotePaging } from '../lib/paging.svelte';
  import { formatRate } from '../lib/scenes';
  import { openStream } from '../lib/stream.svelte';

  let { id }: { id: string } = $props();

  let view = $state<InstanceView | null>(null);
  let samples = $state<Sample[]>([]);
  let streamError = $state<string | null>(null);
  let gone = $state(false);
  let draining = $state<boolean | null>(null);
  const paging = new RemotePaging(10);
  let history = new History();
  let shown = untrack(() => id);

  $effect(() => {
    // Another instance: its own history.
    if (id !== shown) {
      shown = id;
      history = new History();
      samples = [];
      view = null;
    }
    gone = false;
    // An id the cluster doesn't know: said so (the stream would only retry).
    api(`/cluster/instances/by-id/${encodeURIComponent(id)}?limit=1`).catch((e) => {
      if (e instanceof ApiError && e.status === 404) {
        gone = true;
        stream.close();
      }
    });
    const stream = openStream(`/cluster/instances/by-id/${encodeURIComponent(id)}/stream?${paging.params}`, {
      instance: (event: InstanceView) => {
        view = event;
        streamError = null;
        paging.answered(event.scenes.total);
        const o = event.overview;
        const load = event.instance.load;
        if (!o) return;
        const added = history.add({
          time: event.time,
          rates: event.rates,
          queued_memory: o.queued_memory,
          spill_memory: o.spill_memory,
          spill_disk: o.spill_disk,
          load: { load: load?.dominant ?? 0, cpu: load?.shares.cpu ?? 0, memory: load?.shares.memory ?? 0 },
        });
        if (added) samples = [...history.samples];
      },
      gone: () => {
        gone = true;
        stream.close();
      },
      stream_error: (event: { error: string }) => (streamError = event.error),
    });
    return () => stream.close();
  });

  const instance = $derived(view?.instance ?? null);
  const overview = $derived(view?.overview ?? null);
  const capacity = $derived(instance ? capacityOf(instance) : null);
  const badge = $derived(instance ? stateOf(instance) : null);
  const scenePage = $derived(paging.info(view?.scenes.rows.length ?? 0));
</script>

<Page>
  <header>
    <a class="btn ghost icon" href="/cluster" aria-label="All instances" title="All instances"><ArrowLeft size={16} strokeWidth={1.75} /></a>
    <h2 class="mono">{id}</h2>
    {#if instance && badge}
      <span class="badge {badge.tone}">{badge.label}</span>
      {#if instance.assigner}<span class="badge" title="Holds the assigner lease: it places the scenes"><Crown size={12} strokeWidth={2} />assigner</span>{/if}
      {#each Object.entries(instance.labels) as [k, v] (k)}<span class="badge mono">{k}={v}</span>{/each}
      <span class="muted small" title={instance.heartbeat_time}>heartbeat {age(instance.heartbeat_age_ms)}</span>
      {#if overview && instance.alive}
        <span class="muted small" title="Instances write their figures and scenes' states every 10 s">figures from {age(overview.age_ms)}</span>
        <RefreshButton label={`Refresh ${id}'s figures`} refresh={() => refreshInstance(id)} />
      {/if}
      {#if instance.alive && (instance.state === 'active' || instance.state === 'draining')}
        {@const active = instance.state === 'active'}
        <button class="btn end" type="button" onclick={() => (draining = active)}>{active ? 'Drain' : 'Take back'}</button>
      {/if}
    {/if}
  </header>

  {#if streamError}<div class="notice danger" role="alert">{streamError}</div>{/if}
  {#if gone}
    <div class="card empty muted">The cluster doesn’t know this instance: it was never here, or has been gone for a day.</div>
  {:else if !view || !instance}
    <div class="card empty muted">Loading the instance…</div>
  {:else}
    {#if !overview}
      <div class="notice warn" role="status">It has no status report: it hasn’t made one yet, or it has left.</div>
    {:else if overview.stale}
      <div class="notice warn" role="status">Its last report is from {age(overview.age_ms)}: it may be down, or unable to reach the cluster database. The figures are from then.</div>
    {/if}

    <div class="tiles">
      <div class="card tile">
        <span class="label">Load</span>
        <span class="hero">{instance.load?.dimension ? percent(instance.load.dominant) : '–'}</span>
        <span class="parts muted">
          {#if instance.load?.dimension}{DIMENSIONS.find((d) => d.id === instance.load?.dimension)?.label}, its largest share{:else}not measured{/if}
        </span>
      </div>
      <div class="card tile">
        <span class="label">Scenes</span>
        <span class="hero">{instance.scenes_running}</span>
        <span class="parts">
          {#if overview?.stale}<span class="muted">in its last report:</span>{/if}
          <span><b>{view.counts.running}</b> running</span>
          {#if view.counts.waiting}<span class="warn"><b>{view.counts.waiting}</b> waiting</span>{/if}
          {#if view.counts.failed}<span class="bad"><b>{view.counts.failed}</b> failed</span>{/if}
          {#if instance.scenes_assigned !== instance.scenes_running}<span class="muted"><b>{instance.scenes_assigned}</b> assigned</span>{/if}
        </span>
      </div>
      <div class="card tile">
        <span class="label">Events</span>
        <span class="hero">{view.rates ? formatRate(view.rates.produced) : '–'}</span>
        <span class="parts">
          <span>produced</span>
          {#if view.rates}
            <span class="muted">{formatRate(view.rates.delivered)} delivered · {formatRate(view.rates.dropped)} dropped</span>
            <span class="muted">{formatBytes(Math.round(view.rates.produced_bytes))}/s</span>
          {/if}
        </span>
      </div>
      <div class="card tile">
        <span class="label">Hub</span>
        <span class="hero">{overview?.hub_connections.connected ?? '–'}</span>
        <span class="parts">
          <span title="Plugin processes connected to its hub, local and remote">plugin connections</span>
          {#if overview}
            <span class="muted">{overview.hub_connections.pending} in handshake · <span class="mono">{overview.hub_address}</span></span>
            {#if overview.hub_connections.refused_busy || overview.hub_connections.failed_handshakes}
              <span class="warn" title="Since the server started">{overview.hub_connections.failed_handshakes} failed handshakes · {overview.hub_connections.refused_busy} refused (busy)</span>
            {/if}
          {/if}
        </span>
      </div>
    </div>

    {#if instance.load}
      <section class="card table-card">
        <div class="section-head">
          <h3>Load against capacity</h3>
          {#if overview?.process}
            <span class="muted small" title="Not part of its load, which is what its scenes cost">the server itself: {overview.process.cpu_cores.toFixed(2)} cores, {formatBytes(overview.process.memory_bytes)}</span>
          {/if}
        </div>
        <table class="table">
          <thead><tr><th>What</th><th>Share</th><th>Used, of its capacity (where that comes from)</th></tr></thead>
          <tbody>
            {#each DIMENSIONS as d (d.id)}
              {@const share = instance.load.shares[d.id]}
              <tr class:dominant={d.id === instance.load.dimension}>
                <td>{d.label}</td>
                <td>{share === undefined ? 'no limit' : percent(share)}</td>
                <td class="small">{absolute(d.id, instance.load, capacity)}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </section>
    {/if}

    {#if overview}
      <UsageMeters queued={overview.queued_memory} spillMemory={overview.spill_memory} spillDisk={overview.spill_disk} />
      {#if !overview.stale || samples.length > 1}<TimeCharts {samples} charts={[LOAD_CHART, RATE_CHART, USE_CHART]} />{/if}
    {/if}

    <section class="card table-card">
      <div class="section-head">
        <h3>Scenes</h3>
        {#if paging.total || paging.query}<ListSearch {paging} label="Search its scenes" placeholder="Scene, moving, stopping, pinned, lossy" />{/if}
      </div>
      {#if paging.total === 0 && !paging.query}
        <p class="muted pad">No scenes.</p>
      {:else}
        <PlacementsTable rows={view.scenes.rows} onInstance={id} />
        <Pager page={scenePage} onpage={(n) => (paging.page = n)} label="scenes" />
      {/if}
    </section>

    {#each [{ title: 'Planned moves', moves: view.planned, planned: true }, { title: 'Recent moves, in and out', moves: view.recent, planned: false }] as list (list.title)}
      {#if list.moves.length || !list.planned}
        <section class="card table-card">
          <div class="section-head"><h3>{list.title}</h3></div>
          {#if list.moves.length}<MovesTable moves={list.moves} names={view.scene_names} planned={list.planned} self={id} />{:else}<p class="muted pad">None.</p>{/if}
        </section>
      {/if}
    {/each}

    {#if instance.issues.length}
      <section class="card table-card">
        <div class="section-head"><h3>Open issues</h3></div>
        <IssuesTable issues={instance.issues} showInstance={false} />
      </section>
    {/if}
  {/if}
</Page>

{#if draining !== null}
  <DrainDialog {id} drain={draining} onclose={() => (draining = null)} />
{/if}

<style>
  header {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-2);
  }

  h2,
  h3 {
    margin: 0;
    font-size: var(--text-lg);
  }

  .end {
    margin-left: auto;
  }

  .tiles {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(200px, 1fr));
    gap: var(--space-3);
  }

  .tile {
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
    padding: var(--space-4);
  }

  .label {
    color: var(--text-muted);
    font-size: var(--text-sm);
  }

  .hero {
    font-size: var(--text-2xl);
    font-weight: 600;
    font-variant-numeric: tabular-nums;
  }

  .parts {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-1) var(--space-3);
    font-size: var(--text-sm);
  }

  .warn {
    color: var(--warn);
  }

  .bad {
    color: var(--danger);
  }

  .section-head {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: var(--space-2) var(--space-3);
    padding: var(--space-3) var(--space-4);
  }

  .pad {
    margin: 0;
    padding: 0 var(--space-4) var(--space-3);
  }

  .small {
    font-size: var(--text-sm);
  }

  .dominant td {
    font-weight: 600;
  }

  .empty {
    padding: var(--space-6, 2rem);
    text-align: center;
  }
</style>

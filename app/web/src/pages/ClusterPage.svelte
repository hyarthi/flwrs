<script lang="ts">
  // The cluster (cluster mode only), a tab per list: the instances with their
  // state, labels, heartbeat and scenes, drain / take back; where each
  // enabled scene is placed (or why it can't run) and runs, moved, pinned and
  // unpinned by hand; open issues, each closed by hand once dealt with;
  // rebalancing (the imbalance, moves planned and made, a pass made now),
  // read every few seconds.
  // Live from `/cluster/stream`, each list a page at a time from the server,
  // as many rows as fit on screen (another page, size or search reopens the
  // stream); the tabs show each list's count.
  import Crown from '@lucide/svelte/icons/crown';
  import Network from '@lucide/svelte/icons/network';
  import Page from '../components/Page.svelte';
  import ListSearch from '../components/ListSearch.svelte';
  import Pager from '../components/Pager.svelte';
  import Tabs from '../components/Tabs.svelte';
  import DrainDialog from '../components/cluster/DrainDialog.svelte';
  import TaintsDialog from '../components/cluster/TaintsDialog.svelte';
  import { formatTaints } from '../lib/placement';
  import IssuesTable from '../components/cluster/IssuesTable.svelte';
  import LoadCell from '../components/cluster/LoadCell.svelte';
  import MovesTable from '../components/cluster/MovesTable.svelte';
  import PlacementsTable from '../components/cluster/PlacementsTable.svelte';
  import RebalanceDialog from '../components/cluster/RebalanceDialog.svelte';
  import { fitRows } from '../lib/fitRows';
  import { RemotePaging } from '../lib/paging.svelte';
  import { openStream } from '../lib/stream.svelte';
  import RefreshButton from '../components/cluster/RefreshButton.svelte';
  import { age, capacityOf, cluster, getRebalance, refreshInstance, instancePath, loadCluster, stateOf, type Instance, type Instances, type Issues, type Placements, type RebalanceView } from '../lib/cluster.svelte';

  let { tab }: { tab: 'instances' | 'scenes' | 'issues' | 'rebalance' } = $props();

  let data = $state<Instances | null>(null);
  let placements = $state<Placements | null>(null);
  let issues = $state<Issues | null>(null);
  let streamError = $state<string | null>(null);
  let refused = $state<string | null>(null);

  loadCluster();

  const instancePaging = new RemotePaging(10, { fit: true });
  const scenePaging = new RemotePaging(15, { fit: true });
  const issuePaging = new RemotePaging(10, { fit: true });

  /** `offset=…` as `<list>_offset=…`. */
  const prefixed = (list: string, params: string) =>
    [...new URLSearchParams(params)].map(([k, v]) => `${list}_${k}=${encodeURIComponent(v)}`).join('&');

  $effect(() => {
    const path = `/cluster/stream?${[
      prefixed('instances', instancePaging.params),
      prefixed('placements', scenePaging.params),
      prefixed('issues', issuePaging.params),
    ].join('&')}`;
    const stream = openStream(path, {
      instances: (event: Instances) => {
        data = event;
        instancePaging.answered(event.total);
        streamError = null;
      },
      placements: (event: Placements) => {
        placements = event;
        scenePaging.answered(event.total);
      },
      issues: (event: Issues) => {
        issues = event;
        issuePaging.answered(event.total);
      },
      stream_error: (event: { error: string }) => (streamError = event.error),
    });
    return () => stream.close();
  });

  // Rebalancing, while its tab shows: read every 5 s.
  let rebalance = $state<RebalanceView | null>(null);
  let rebalanceError = $state<string | null>(null);
  $effect(() => {
    if (tab !== 'rebalance') return;
    let stopped = false;
    const read = async () => {
      try {
        rebalance = await getRebalance();
        rebalanceError = null;
      } catch (e) {
        rebalanceError = e instanceof Error ? e.message : String(e);
      }
    };
    read();
    const timer = setInterval(() => !stopped && read(), 5000);
    return () => {
      stopped = true;
      clearInterval(timer);
    };
  });

  const pct = (share: number) => `${Math.round(share * 100)} %`;
  function duration(ms: number): string {
    const s = Math.round(ms / 1000);
    if (s < 120) return `${s} s`;
    const m = Math.round(s / 60);
    return m < 120 ? `${m} min` : `${Math.round(m / 60)} h`;
  }

  // A stream the server refuses (409: cluster mode is off) says so on its own page.
  $effect(() => {
    if (cluster.known && !cluster.instanceId) refused = 'This server isn’t a cluster instance ([cluster] enabled is off).';
  });

  const instancePage = $derived(instancePaging.info(data?.instances.length ?? 0));
  const scenePage = $derived(scenePaging.info(placements?.placements.length ?? 0));
  const issuePage = $derived(issuePaging.info(issues?.issues.length ?? 0));

  let rebalancing = $state(false);

  let draining = $state<{ instance: Instance; drain: boolean } | null>(null);
  let tainting = $state<Instance | null>(null);
</script>

<Page>
  {#if refused}
    <div class="card empty">
      <Network size={32} strokeWidth={1.5} />
      <h2>Not a cluster</h2>
      <p class="muted">{refused}</p>
    </div>
  {:else if !data}
    <div class="card empty muted">{streamError ?? 'Loading the cluster…'}</div>
  {:else}
    {#if streamError}<div class="notice danger" role="alert">{streamError}</div>{/if}
    {#if !data.self.backbone_ok}
      <div class="notice warn" role="status">The instance that answered can’t reach the cluster database: what’s shown may be out of date.</div>
    {/if}

    <Tabs
      tabs={[
        { id: 'instances', label: 'Instances', href: '/cluster', count: data.total },
        { id: 'scenes', label: 'Scenes', href: '/cluster/scenes', count: placements?.total },
        { id: 'issues', label: 'Issues', href: '/cluster/issues', count: issues?.total, alert: true },
        { id: 'rebalance', label: 'Rebalancing', href: '/cluster/rebalance', count: rebalance?.state?.planned.length || undefined },
      ]}
      active={tab}
    />

    {#if tab === 'instances'}
      <section class="card table-card" use:fitRows={{ paging: instancePaging, row: 56 }}>
        <h2 class="sr-only">Instances</h2>
        <div class="section-head">
          <ListSearch paging={instancePaging} label="Search the instances" placeholder="Id, state, zone=a, assigner, dead" />
        </div>
        <table class="table">
          <thead>
            <tr><th>Instance</th><th>State</th><th>Labels and taints</th><th>Heartbeat</th><th title="Instances write their figures and scenes' states every 10 s">Last updated</th><th>Scenes</th><th>Load</th><th><span class="sr-only">Actions</span></th></tr>
          </thead>
          <tbody>
            {#each data.instances as i (i.id)}
              {@const st = stateOf(i)}
              <tr class:gone={!i.alive}>
                <td>
                  <a class="mono" href={instancePath(i.id)}>{i.id}</a>
                  {#if i.assigner}<span class="badge" title="Holds the assigner lease: it places the scenes"><Crown size={12} strokeWidth={2} />assigner</span>{/if}
                  {#if i.addresses.api}<span class="mono muted block small">{i.addresses.api}</span>{/if}
                </td>
                <td>
                  <span class="badge {st.tone}">{st.label}</span>
                  {#if i.issues.length}
                    <span class="badge danger" title={i.issues.map((x) => `${x.kind}: ${x.message}`).join('\n')}>
                      {i.issues.length} issue{i.issues.length === 1 ? '' : 's'}
                    </span>
                  {/if}
                </td>
                <td class="small">
                  {#each Object.entries(i.labels) as [k, v] (k)}<span class="badge mono">{k}={v}</span>{:else}<span class="muted">—</span>{/each}
                  {#each i.taints ?? [] as t, n (n)}
                    <span class="badge warn mono" title={`Taint (${i.taints_from === 'set' ? 'set through the API' : 'from its config'}): only scenes tolerating it are placed here`}>{formatTaints([t])}</span>
                  {/each}
                </td>
                <td class="small muted" title={i.heartbeat_time}>{age(i.heartbeat_age_ms)}</td>
                <td class="small">
                  {#if i.alive}
                    <span class="reported">
                      <span class="muted">{i.report_age_ms === undefined ? '—' : age(i.report_age_ms)}</span>
                      <RefreshButton label={`Refresh ${i.id}'s figures`} refresh={() => refreshInstance(i.id)} />
                    </span>
                  {:else}<span class="muted">—</span>{/if}
                </td>
                <td class="small">
                  {i.scenes_running} running
                  {#if i.scenes_assigned !== i.scenes_running}<span class="muted">· {i.scenes_assigned} assigned</span>{/if}
                </td>
                <td>{#if i.load}<LoadCell load={i.load} capacity={capacityOf(i)} />{:else}<span class="muted">—</span>{/if}</td>
                <td class="actions">
                  {#if i.alive}
                    <button class="btn ghost" type="button" title="Taints: which scenes it takes" onclick={() => (tainting = i)}>Taints…</button>
                  {/if}
                  {#if i.alive && i.state === 'active'}
                    <button class="btn" type="button" onclick={() => (draining = { instance: i, drain: true })}>Drain</button>
                  {:else if i.alive && i.state === 'draining'}
                    <button class="btn" type="button" onclick={() => (draining = { instance: i, drain: false })}>Take back</button>
                  {/if}
                </td>
              </tr>
            {:else}
              <tr><td colspan="8" class="muted">No instance matches.</td></tr>
            {/each}
          </tbody>
        </table>
        <Pager page={instancePage} onpage={(n) => (instancePaging.page = n)} label="instances" />
      </section>
    {:else if tab === 'rebalance'}
      <section class="card rebalance">
        <h2 class="sr-only">Rebalancing</h2>
        {#if rebalanceError}<div class="notice danger" role="alert">{rebalanceError}</div>{/if}
        {#if !rebalance}
          <p class="muted">Loading…</p>
        {:else if !rebalance.state}
          <p class="muted">The assigner hasn’t reported on rebalancing yet.</p>
        {:else}
          {@const r = rebalance.state}
          <div class="now">
            <button class="btn" type="button" onclick={() => (rebalancing = true)}>Rebalance now…</button>
          </div>
          <p>
            Mode <span class="badge">{r.mode}</span>:
            {#if r.mode === 'auto'}moves are made once the loads stay more than {pct(r.threshold)} apart for {duration(r.sustain_ms)}, at most {r.max_moves} a round.
            {:else if r.mode === 'suggest'}moves are only listed; Rebalance now makes them.
            {:else}nothing is worked out.{/if}
            Scenes moved or placed in the last {duration(r.cooldown_ms)} stay put.
            {#if rebalance.age_ms != null}<span class="muted small">(as of {age(rebalance.age_ms)})</span>{/if}
          </p>
          {#if r.imbalance}
            <p>
              Most loaded: <a class="mono" href={instancePath(r.imbalance.highest)}>{r.imbalance.highest}</a> at {pct(r.imbalance.highest_share)};
              least: <a class="mono" href={instancePath(r.imbalance.lowest)}>{r.imbalance.lowest}</a> at {pct(r.imbalance.lowest_share)}
              {#if r.imbalance.spread > r.threshold}
                <span class="badge warn" title={r.over_since ? `Since ${new Date(r.over_since).toLocaleString()}` : ''}>
                  {pct(r.imbalance.spread)} apart{r.sustained ? ', for long enough' : ''}
                </span>
              {:else}
                <span class="badge ok">within {pct(r.threshold)}</span>
              {/if}
            </p>
          {/if}
          {#each [{ title: 'Planned', moves: r.planned, empty: 'Nothing to move.' }, { title: 'Recent moves', moves: [...r.recent].reverse(), empty: 'No moves yet.' }] as list (list.title)}
            <h3>{list.title}</h3>
            {#if list.moves.length === 0}
              <p class="muted">{list.empty}</p>
            {:else}
              <MovesTable moves={list.moves} names={rebalance.scene_names} planned={list.title === 'Planned'} />
            {/if}
          {/each}
        {/if}
      </section>
    {:else if tab === 'scenes'}
      <section class="card table-card" use:fitRows={{ paging: scenePaging, row: 44 }}>
        <h2 class="sr-only">Scenes</h2>
        {#if scenePaging.total || scenePaging.query}
          <div class="section-head">
            <ListSearch paging={scenePaging} label="Search the scenes" placeholder="Scene, instance, nowhere, moving, stopping, pinned, lossy" />
          </div>
        {/if}
        {#if !placements}
          <p class="muted pad">Loading…</p>
        {:else if scenePaging.total === 0 && !scenePaging.query}
          <p class="muted pad">No enabled scenes.</p>
        {:else}
          <PlacementsTable rows={placements.placements} />
          <Pager page={scenePage} onpage={(n) => (scenePaging.page = n)} label="scenes" />
        {/if}
      </section>
    {:else}
      <section class="card table-card" use:fitRows={{ paging: issuePaging, row: 44 }}>
        <h2 class="sr-only">Open issues</h2>
        {#if issuePaging.total || issuePaging.query}
          <div class="section-head">
            <ListSearch paging={issuePaging} label="Search the issues" placeholder="Instance, kind, message" />
          </div>
        {/if}
        {#if !issues}
          <p class="muted pad">Loading…</p>
        {:else if issuePaging.total === 0 && !issuePaging.query}
          <p class="muted pad">No open issues.</p>
        {:else}
          <IssuesTable issues={issues.issues} />
          <Pager page={issuePage} onpage={(n) => (issuePaging.page = n)} label="issues" />
        {/if}
      </section>
    {/if}
  {/if}
</Page>

{#if rebalancing}
  <RebalanceDialog onclose={() => (rebalancing = false)} />
{/if}

{#if tainting}
  <TaintsDialog instance={tainting} onclose={() => (tainting = null)} />
{/if}
{#if draining}
  <DrainDialog id={draining.instance.id} drain={draining.drain} onclose={() => (draining = null)} />
{/if}

<style>
  .reported {
    display: inline-flex;
    align-items: center;
    gap: var(--space-1);
  }
  .rebalance {
    padding: var(--space-4);
  }
  .now {
    float: right;
  }
  .rebalance h3 {
    margin-top: var(--space-4);
  }
  .section-head {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: flex-end;
    gap: var(--space-2) var(--space-3);
    padding: var(--space-3) var(--space-4);
  }

  .pad {
    padding: var(--space-3) var(--space-4);
  }

  .block {
    display: block;
  }

  .small {
    font-size: var(--text-sm);
  }

  .badge {
    display: inline-flex;
    align-items: center;
    gap: var(--space-1);
    margin-right: var(--space-1);
  }

  tr.gone td {
    opacity: 0.6;
  }

  .actions {
    text-align: right;
  }

  .empty {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: var(--space-2);
    padding: var(--space-6, 2rem);
    text-align: center;
  }
</style>

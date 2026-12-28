<script lang="ts">
  // The server at a glance, live from `GET /api/status/stream`: scenes by
  // state and what needs attention, event rates, the hub's connections, and
  // the queue budget, spill memory and disk, as the server works them out
  // (lists a page at a time). Time charts come from the samples this page
  // collects while it's open (no server-side history).
  import AlertTriangle from '@lucide/svelte/icons/triangle-alert';
  import CircleCheck from '@lucide/svelte/icons/circle-check';
  import Page from '../components/Page.svelte';
  import TimeCharts, { RATE_CHART, USE_CHART } from '../components/overview/TimeCharts.svelte';
  import UsageMeters from '../components/overview/UsageMeters.svelte';
  import { age, instancePath, refreshInstance } from '../lib/cluster.svelte';
  import RefreshButton from '../components/cluster/RefreshButton.svelte';
  import { openStream } from '../lib/stream.svelte';
  import { formatRate } from '../lib/scenes';
  import { formatShare, History, share, type OverviewEvent, type Sample } from '../lib/overview';
  import { formatBytes } from '../components/node/uploads';
  import ListSearch from '../components/ListSearch.svelte';
  import Pager from '../components/Pager.svelte';
  import { fitRows } from '../lib/fitRows';
  import { RemotePaging } from '../lib/paging.svelte';

  let overview = $state<OverviewEvent | null>(null);
  let samples = $state<Sample[]>([]);
  let streamError = $state<string | null>(null);
  const history = new History();

  // Its lists a page at a time from the server (another page or search
  // reopens the stream; the history goes on).
  const instancePaging = new RemotePaging(10);
  const attentionPaging = new RemotePaging(10, { fit: true });
  /** `offset=…` as `<list>_offset=…`. */
  const prefixed = (list: string, params: string) =>
    [...new URLSearchParams(params)].map(([k, v]) => `${list}_${k}=${encodeURIComponent(v)}`).join('&');

  let stream = $state<ReturnType<typeof openStream> | null>(null);
  $effect(() => {
    const opened = openStream(`/status/stream?${prefixed('attention', attentionPaging.params)}&${prefixed('instances', instancePaging.params)}`, {
      overview: (event: OverviewEvent) => {
        overview = event;
        streamError = null;
        attentionPaging.answered(event.attention.total);
        if (event.instances) instancePaging.answered(event.instances.total);
        if (history.add(event)) samples = [...history.samples];
      },
      stream_error: (event: { error: string }) => (streamError = event.error),
    });
    stream = opened;
    return () => opened.close();
  });

  const counts = $derived(overview?.counts ?? null);
  const latest = $derived(samples[samples.length - 1] ?? null);

  const perSecond = (v: number) => formatRate(v);

  const instancePage = $derived(instancePaging.info(overview?.instances?.rows.length ?? 0));
  const attentionPage = $derived(attentionPaging.info(overview?.attention.rows.length ?? 0));
</script>

<Page>
  {#snippet actions()}
    <span class="live" class:on={stream?.state === 'live'} title={stream?.state === 'live' ? 'Live updates' : 'Reconnecting…'}>
      <span class="dot"></span>{stream?.state === 'live' ? 'Live' : 'Reconnecting…'}
    </span>
  {/snippet}

  {#if streamError}<div class="notice danger" role="alert">{streamError}</div>{/if}

  <div class="tiles">
    <a class="card tile" href="/scenes">
      <span class="label">Scenes</span>
      <span class="hero">{counts?.total ?? '–'}</span>
      {#if counts}
        <span class="parts">
          <span><b>{counts.running}</b> running</span>
          {#if counts.waiting}<span class="warn"><b>{counts.waiting}</b> waiting</span>{/if}
          {#if counts.failed}<span class="bad"><b>{counts.failed}</b> failed</span>{/if}
          {#if counts.not_running}<span class="warn"><b>{counts.not_running}</b> not running</span>{/if}
          <span class="muted"><b>{counts.disabled}</b> disabled</span>
        </span>
      {/if}
    </a>
    <div class="card tile">
      <span class="label">Events</span>
      <span class="hero">{latest ? perSecond(latest.produced) : '–'}</span>
      <span class="parts">
        <span>produced</span>
        {#if latest}<span class="muted">{perSecond(latest.delivered)} delivered · {perSecond(latest.dropped)} dropped</span>{/if}
        {#if overview?.rates}<span class="muted">{formatBytes(Math.round(overview.rates.produced_bytes))}/s</span>{/if}
      </span>
    </div>
    <div class="card tile">
      <span class="label">Hub</span>
      <span class="hero">{overview?.hub_connections.connected ?? '–'}</span>
      <span class="parts">
        <span title="Plugin processes connected to the hub, local and remote. Built-in nodes (tunnels, error catches) run inside the server and don't connect.">plugin connections</span>
        {#if overview}
          <span class="muted">{overview.hub_connections.pending} in handshake · <span class="mono">{overview.hub_address}</span></span>
          {#if overview.hub_connections.refused_busy || overview.hub_connections.failed_handshakes}
            <span class="warn" title="Since the server started">{overview.hub_connections.failed_handshakes} failed handshakes · {overview.hub_connections.refused_busy} refused (busy)</span>
          {/if}
        {/if}
      </span>
    </div>
  </div>

  {#if overview?.instances && (overview.instances.total || instancePaging.query)}
    <section class="card table-card instances">
      <div class="section-head">
        <h2>Instances</h2>
        <ListSearch paging={instancePaging} label="Search the instances" placeholder="Instance id, stale" />
      </div>
      <table class="table">
        <thead>
          <tr><th>Instance</th><th>Scenes</th><th title="Plugin processes connected to its hub, local and remote">Plugin connections</th><th>Queue budget</th><th>Spool disk</th><th>Last updated</th></tr>
        </thead>
        <tbody>
          {#each overview.instances.rows as i (i.instance_id)}
            <tr>
              <td class="mono"><a href={instancePath(i.instance_id)}>{i.instance_id}</a></td>
              <td>{i.scenes}</td>
              <td>{i.hub_connections.connected}</td>
              <td class="mono small">{formatShare(share(i.queued_memory))}</td>
              <td class="mono small">{formatBytes(i.spill_disk.used_bytes)}</td>
              <td class="small">
                <span class="reported">
                  {#if i.stale}<span class="badge warn" title="Its last report is old: it may be down or unable to reach the cluster database">{age(i.age_ms)}</span>
                  {:else}<span class="muted" title="Instances report every 10 s">{age(i.age_ms)}</span>{/if}
                  <RefreshButton label={`Refresh ${i.instance_id}'s figures`} refresh={() => refreshInstance(i.instance_id)} />
                </span>
              </td>
            </tr>
          {:else}
            <tr><td colspan="6" class="muted">No instance matches.</td></tr>
          {/each}
        </tbody>
      </table>
      <Pager page={instancePage} onpage={(n) => (instancePaging.page = n)} label="instances" />
    </section>
  {/if}

  {#if overview}
    <UsageMeters queued={overview.queued_memory} spillMemory={overview.spill_memory} spillDisk={overview.spill_disk} />
  {/if}

  <TimeCharts {samples} charts={[RATE_CHART, USE_CHART]} />

  <section class="card attention" use:fitRows={{ paging: attentionPaging, row: 26 }}>
    <div class="section-head">
      <h2>Needs attention</h2>
      {#if attentionPaging.total > attentionPaging.size || attentionPaging.query}
        <ListSearch paging={attentionPaging} label="Search what needs attention" placeholder="Scene, reason, error, warning" />
      {/if}
    </div>
    {#if overview === null}
      <p class="muted">Loading…</p>
    {:else if attentionPaging.total === 0 && !attentionPaging.query}
      <p class="ok"><CircleCheck size={16} strokeWidth={1.75} />Nothing: every enabled scene runs with all its nodes connected and has no problems.</p>
    {:else}
      <ul>
        {#each overview.attention.rows as a (`${a.scene_id}:${a.reason}`)}
          <li class={a.level}>
            <AlertTriangle size={14} strokeWidth={1.75} />
            <a href={`/scenes/by-id/${encodeURIComponent(a.scene_id)}`}>{a.scene_name}</a>
            <span class="muted">{a.reason}</span>
          </li>
        {:else}
          <li class="muted">Nothing matches.</li>
        {/each}
      </ul>
      <Pager page={attentionPage} onpage={(n) => (attentionPaging.page = n)} label="scenes needing attention" />
    {/if}
  </section>
</Page>

<style>
  .reported {
    display: inline-flex;
    align-items: center;
    gap: var(--space-1);
  }
  .live {
    display: inline-flex;
    align-items: center;
    gap: var(--space-2);
    color: var(--text-muted);
    font-size: var(--text-xs);
  }

  .live .dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background: var(--warn);
  }

  .live.on .dot {
    background: var(--ok);
  }

  .tiles {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(220px, 1fr));
    gap: var(--space-3);
  }

  .section-head {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: var(--space-2) var(--space-3);
  }

  .instances .section-head {
    padding: var(--space-3) var(--space-4);
  }

  .instances h2 {
    font-size: var(--text-md, 1rem);
    margin: 0;
  }

  .attention .section-head {
    margin-bottom: var(--space-2);
  }

  .tile,
  .attention {
    padding: var(--space-4);
  }

  .tile {
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
    color: var(--text);
  }

  a.tile:hover {
    border-color: var(--border-strong);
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

  .bad {
    color: var(--danger);
  }

  .warn {
    color: var(--warn);
  }

  .small {
    font-size: var(--text-sm);
  }

  .attention h2 {
    margin: 0;
    font-size: var(--text-lg);
  }

  .attention ul {
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
    margin: 0;
    padding: 0;
    list-style: none;
  }

  .attention li {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    font-size: var(--text-md);
  }

  .attention li.danger :global(svg) {
    color: var(--danger);
  }

  .attention li.warn :global(svg) {
    color: var(--warn);
  }

  .ok {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    margin: 0;
    color: var(--text-muted);
  }

  .ok :global(svg) {
    color: var(--ok);
  }
</style>

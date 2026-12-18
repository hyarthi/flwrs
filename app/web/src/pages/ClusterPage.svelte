<script lang="ts">
  // The cluster (cluster mode only), a tab per list: the instances with their
  // state, labels, heartbeat and scenes, drain / take back; where each
  // enabled scene is placed (or why it can't run) and runs; open issues,
  // each closed by hand once dealt with.
  // Live from `/cluster/stream`, each list a page at a time from the server,
  // as many rows as fit on screen (another page, size or search reopens the
  // stream); the tabs show each list's count.
  import Check from '@lucide/svelte/icons/check';
  import Crown from '@lucide/svelte/icons/crown';
  import Network from '@lucide/svelte/icons/network';
  import Page from '../components/Page.svelte';
  import ConfirmDialog from '../components/ConfirmDialog.svelte';
  import ListSearch from '../components/ListSearch.svelte';
  import Pager from '../components/Pager.svelte';
  import Tabs from '../components/Tabs.svelte';
  import { fitRows } from '../lib/fitRows';
  import { RemotePaging } from '../lib/paging.svelte';
  import { openStream } from '../lib/stream.svelte';
  import { closeIssue, cluster, loadCluster, setDraining, type Instance, type Instances, type Issue, type Issues, type Placements } from '../lib/cluster.svelte';

  let { tab }: { tab: 'instances' | 'scenes' | 'issues' } = $props();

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

  // A stream the server refuses (409: cluster mode is off) says so on its own page.
  $effect(() => {
    if (cluster.known && !cluster.instanceId) refused = 'This server isn’t a cluster instance ([cluster] enabled is off).';
  });

  function stateOf(i: Instance): { label: string; tone: string } {
    if (i.state === 'left') return { label: 'left', tone: '' };
    if (!i.alive) return { label: 'not responding', tone: 'danger' };
    if (i.state === 'draining') return { label: 'draining', tone: 'warn' };
    if (i.state === 'active') return { label: 'active', tone: 'ok' };
    return { label: i.state, tone: '' };
  }

  function age(ms: number): string {
    if (ms < 1000) return 'just now';
    const s = Math.round(ms / 1000);
    if (s < 120) return `${s} s ago`;
    const m = Math.round(s / 60);
    return m < 120 ? `${m} min ago` : `${Math.round(m / 60)} h ago`;
  }

  const instancePage = $derived(instancePaging.info(data?.instances.length ?? 0));
  const scenePage = $derived(scenePaging.info(placements?.placements.length ?? 0));
  const issuePage = $derived(issuePaging.info(issues?.issues.length ?? 0));

  let draining = $state<{ instance: Instance; drain: boolean } | null>(null);

  // Issues being closed, hidden until the stream's next page leaves them
  // out; a failed close shows them again with the reason.
  let closing = $state<Set<number>>(new Set());
  let closeError = $state<string | null>(null);
  const shownIssues = $derived((issues?.issues ?? []).filter((x) => !closing.has(x.id)));

  async function close(x: Issue) {
    closeError = null;
    closing = new Set(closing).add(x.id);
    try {
      await closeIssue(x.id);
    } catch (e) {
      const rest = new Set(closing);
      rest.delete(x.id);
      closing = rest;
      closeError = `Couldn’t close the ${x.kind} issue of ${x.instance_id}: ${e instanceof Error ? e.message : e}`;
    }
  }

  // The stream's new page no longer has the closed ones: forget them.
  $effect(() => {
    const ids = new Set((issues?.issues ?? []).map((x) => x.id));
    const kept = [...closing].filter((id) => ids.has(id));
    if (kept.length !== closing.size) closing = new Set(kept);
  });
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
            <tr><th>Instance</th><th>State</th><th>Labels</th><th>Heartbeat</th><th>Scenes</th><th><span class="sr-only">Actions</span></th></tr>
          </thead>
          <tbody>
            {#each data.instances as i (i.id)}
              {@const st = stateOf(i)}
              <tr class:gone={!i.alive}>
                <td>
                  <span class="mono">{i.id}</span>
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
                </td>
                <td class="small muted" title={i.heartbeat_time}>{age(i.heartbeat_age_ms)}</td>
                <td class="small">
                  {i.scenes_running} running
                  {#if i.scenes_assigned !== i.scenes_running}<span class="muted">· {i.scenes_assigned} assigned</span>{/if}
                </td>
                <td class="actions">
                  {#if i.alive && i.state === 'active'}
                    <button class="btn" type="button" onclick={() => (draining = { instance: i, drain: true })}>Drain</button>
                  {:else if i.alive && i.state === 'draining'}
                    <button class="btn" type="button" onclick={() => (draining = { instance: i, drain: false })}>Take back</button>
                  {/if}
                </td>
              </tr>
            {:else}
              <tr><td colspan="6" class="muted">No instance matches.</td></tr>
            {/each}
          </tbody>
        </table>
        <Pager page={instancePage} onpage={(n) => (instancePaging.page = n)} label="instances" />
      </section>
    {:else if tab === 'scenes'}
      <section class="card table-card" use:fitRows={{ paging: scenePaging, row: 44 }}>
        <h2 class="sr-only">Scenes</h2>
        {#if scenePaging.total || scenePaging.query}
          <div class="section-head">
            <ListSearch paging={scenePaging} label="Search the scenes" placeholder="Scene, instance, nowhere, moving, stopping" />
          </div>
        {/if}
        {#if !placements}
          <p class="muted pad">Loading…</p>
        {:else if scenePaging.total === 0 && !scenePaging.query}
          <p class="muted pad">No enabled scenes.</p>
        {:else}
          <table class="table">
            <thead><tr><th>Scene</th><th>Placed on</th><th>Running on</th></tr></thead>
            <tbody>
              {#each placements.placements as a (a.scene_id)}
                <tr>
                  <td><a href={`/scenes/by-id/${encodeURIComponent(a.scene_id)}`}>{a.scene_name ?? a.scene_id}</a></td>
                  <td>
                    {#if !a.assigned}<span class="badge warn" title="Disabled or deleted: its instance is stopping it">stopping</span>
                    {:else if a.instance_id}<span class="mono">{a.instance_id}</span>
                    {:else}<span class="badge danger">nowhere</span><span class="block small muted">{a.problem ?? 'no instance can run it'}</span>{/if}
                  </td>
                  <td>
                    {#if a.running_on}
                      <span class="mono">{a.running_on}</span>
                      {#if a.instance_id && a.running_on !== a.instance_id}<span class="badge warn">moving</span>{/if}
                    {:else}
                      <span class="muted">—</span>
                    {/if}
                  </td>
                </tr>
              {:else}
                <tr><td colspan="3" class="muted">No scene matches.</td></tr>
              {/each}
            </tbody>
          </table>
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
        {#if closeError}<div class="notice danger pad-notice" role="alert">{closeError}</div>{/if}
        {#if !issues}
          <p class="muted pad">Loading…</p>
        {:else if issuePaging.total === 0 && !issuePaging.query}
          <p class="muted pad">No open issues.</p>
        {:else}
          <table class="table">
            <thead><tr><th>Instance</th><th>Kind</th><th>Message</th><th>Count</th><th>Last</th><th><span class="sr-only">Actions</span></th></tr></thead>
            <tbody>
              {#each shownIssues as x (x.id)}
                <tr>
                  <td class="mono">{x.instance_id}</td>
                  <td><span class="badge">{x.kind}</span></td>
                  <td class="small">{x.message}</td>
                  <td>{x.count}</td>
                  <td class="small muted">{x.last_time}</td>
                  <td class="actions">
                    <button class="btn ghost icon" type="button" title="Close" aria-label={`Close the ${x.kind} issue of ${x.instance_id}`} onclick={() => close(x)}>
                      <Check size={16} aria-hidden="true" />
                    </button>
                  </td>
                </tr>
              {:else}
                <tr><td colspan="6" class="muted">{issues.issues.length ? 'Closing…' : 'No issue matches.'}</td></tr>
              {/each}
            </tbody>
          </table>
          <Pager page={issuePage} onpage={(n) => (issuePaging.page = n)} label="issues" />
        {/if}
      </section>
    {/if}
  {/if}
</Page>

{#if draining}
  <ConfirmDialog
    title={draining.drain ? `Drain ${draining.instance.id}?` : `Take ${draining.instance.id} back?`}
    confirm={draining.drain ? 'Drain' : 'Take back'}
    danger={draining.drain}
    onconfirm={async () => {
      await setDraining(draining!.instance.id, draining!.drain);
    }}
    onclose={() => (draining = null)}
  >
    {#if draining.drain}
      <p>Its scenes move to other instances (each stops there first), and it takes no new ones until taken back. It stays up and ready.</p>
    {:else}
      <p>It may run scenes again. Scenes don’t move back on their own: new placements and moves can use it.</p>
    {/if}
  </ConfirmDialog>
{/if}

<style>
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

  .pad-notice {
    margin: var(--space-3) var(--space-4) 0;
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

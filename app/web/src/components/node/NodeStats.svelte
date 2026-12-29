<script lang="ts">
  // A node's run-time report from the scene's `status` events: the plugin's
  // state, its counters (with rates from successive samples), its inbound
  // queue, what it holds reserved and its link to the hub.
  import { describeResource, type NodeReport, type SceneStatusEvent } from '../../lib/sceneView';
  import { formatRate } from '../../lib/scenes';
  import { formatBytes } from './uploads';
  import { instancePath } from '../../lib/cluster.svelte';

  let { status, nodeId, running }: { status: SceneStatusEvent | null; nodeId: string; running: boolean } = $props();

  const report = $derived<NodeReport | undefined>(status?.nodes.find((n) => n.node_id === nodeId));

  // Events per second from the previous sample (a counter that went down
  // means the node restarted).
  type Sample = { time: number; emitted: number; received: number; emittedBytes: number; receivedBytes: number };
  let previous: Sample | null = null;
  let rates = $state<Omit<Sample, 'time'> | null>(null);
  $effect(() => {
    if (!report || !status) return;
    const c = report.counters;
    const now: Sample = {
      time: status.time,
      emitted: c.emitted,
      received: c.received,
      emittedBytes: c.emitted_bytes ?? 0,
      receivedBytes: c.received_bytes ?? 0,
    };
    if (previous && now.time > previous.time) {
      const per = (a: number, b: number) => ((a >= b ? a - b : a) * 1000) / (now.time - previous!.time);
      rates = {
        emitted: per(now.emitted, previous.emitted),
        received: per(now.received, previous.received),
        emittedBytes: per(now.emittedBytes, previous.emittedBytes),
        receivedBytes: per(now.receivedBytes, previous.receivedBytes),
      };
    }
    previous = now;
  });

  const n = (v: number | undefined) => (v === undefined ? '—' : v.toLocaleString());
  const tone = (state: string) =>
    state === 'RUNNING' ? 'ok' : state === 'FAILED' || state === 'UNHEALTHY' ? 'danger' : state === 'STOPPED' ? '' : 'warn';
</script>

{#if !running}
  <p class="muted small">Not running: the scene is disabled, or this node is only in the draft. Stats appear once it runs.</p>
{:else if !report}
  <p class="muted small">Waiting for the scene’s status…</p>
{:else}
  <div class="stats">
    <section>
      <h3>Plugin</h3>
      <dl>
        <dt>State</dt><dd><span class="badge {tone(report.status.state)}">{report.status.state.toLowerCase()}</span></dd>
        <dt>Version</dt><dd class="mono">{report.plugin_id} {report.plugin_version}</dd>
        <dt>Launches</dt><dd>{n(report.status.launches)}{report.status.failed_launches ? ` (${report.status.failed_launches} failed in a row)` : ''}</dd>
        {#if report.status.pid}<dt>Process</dt><dd class="mono">pid {report.status.pid}</dd>{/if}
        {#if report.usage}
          <dt>CPU</dt><dd title="Cores' worth of CPU used by the plugin and the processes it started">{report.usage.cpu_cores.toFixed(2)} cores</dd>
          <dt>Memory</dt><dd>{formatBytes(report.usage.memory_bytes)}</dd>
        {/if}
        {#if report.status.last_error}<dt>Last error</dt><dd class="error">{report.status.last_error}</dd>{/if}
        {#if report.tunnel && report.plugin_id === 'flwrs.tunnel-sink' && report.tunnel.transport === 'log'}
          <dt>Tunnel</dt>
          <dd><span class="mono">{report.tunnel.broadcast_id}</span> (log): {n(report.tunnel.published)} appended{report.tunnel.last_seq != null ? `, newest #${n(report.tunnel.last_seq)}` : ''}</dd>
        {:else if report.tunnel && report.plugin_id === 'flwrs.tunnel-sink'}
          <dt>Tunnel</dt>
          <dd><span class="mono">{report.tunnel.broadcast_id}</span>: {n(report.tunnel.subscribers)} source{report.tunnel.subscribers === 1 ? '' : 's'} running here; {n(report.tunnel.published)} published, {n(report.tunnel.unsubscribed)} with nobody listening</dd>
          {#each report.tunnel.held ?? [] as h (h.scene_id + h.node_id)}
            <dt>Held for</dt>
            <dd><a href={`/scenes/by-id/${h.scene_id}/nodes/by-id/${h.node_id}`}>a source</a>{h.instance_id ? ` on ${h.instance_id}` : ''}: {n(h.queued)} waiting, {n(h.sent)} sent</dd>
          {/each}
        {:else if report.tunnel && report.tunnel.transport === 'log'}
          <dt>Tunnel</dt>
          <dd>
            <span class="mono">{report.tunnel.broadcast_id}</span> (log):
            {report.tunnel.position != null ? `read to #${n(report.tunnel.position)}` : 'opening'}{report.tunnel.last_seq != null && report.tunnel.position != null ? `, ${n(Math.max(0, report.tunnel.last_seq - report.tunnel.position))} behind` : ''}{report.tunnel.skipped ? `; ${n(report.tunnel.skipped)} missed (dropped by the log first)` : ''}
          </dd>
        {:else if report.tunnel}
          <dt>Tunnel</dt><dd class="mono">{report.tunnel.broadcast_id}</dd>
        {/if}
      </dl>
    </section>

    <section>
      <h3>Events{report.replicas && report.replicas.length > 1 ? ` (${report.replicas.length} replicas)` : ''}</h3>
      <dl>
        <dt>Emitted</dt><dd>{n(report.counters.emitted)} <span class="muted">{rates ? formatRate(rates.emitted) : ''}</span></dd>
        <dt>Received</dt><dd>{n(report.counters.received)} <span class="muted">{rates ? formatRate(rates.received) : ''}</span></dd>
        {#if report.counters.emitted_bytes}<dt>Bytes emitted</dt><dd>{formatBytes(report.counters.emitted_bytes)} <span class="muted">{rates ? `${formatBytes(Math.round(rates.emittedBytes))}/s` : ''}</span></dd>{/if}
        {#if report.counters.received_bytes}<dt>Bytes received</dt><dd>{formatBytes(report.counters.received_bytes)} <span class="muted">{rates ? `${formatBytes(Math.round(rates.receivedBytes))}/s` : ''}</span></dd>{/if}
        <dt>Dropped</dt><dd class:warn={report.counters.dropped > 0}>{n(report.counters.dropped)}</dd>
        <dt>Mapping errors</dt><dd class:warn={report.mapping_errors > 0}>{n(report.mapping_errors)}</dd>
        <dt>Over the hop limit</dt><dd>{n(report.dropped_hops)}</dd>
        <dt>Restarts</dt><dd>{n(report.counters.restarts)}</dd>
        {#if report.counters.injected}<dt>Injected</dt><dd>{n(report.counters.injected)}</dd>{/if}
      </dl>
    </section>

    {#if report.replicas?.length}
      <section>
        <h3>Replicas</h3>
        <dl>
          {#each report.replicas as r (r.instance_id)}
            <dt><a href={instancePath(r.instance_id)}>{r.instance_id}</a></dt>
            <dd>
              <span class="badge {tone(r.status.state)}">{r.status.state.toLowerCase()}</span>
              {n(r.counters.received)} received · {n(r.counters.emitted)} emitted{r.counters.restarts ? ` · ${n(r.counters.restarts)} restarts` : ''}
            </dd>
          {/each}
        </dl>
      </section>
    {/if}

    {#if report.queue}
      {@const q = report.queue}
      <section>
        <h3>Inbound queue {q.durable ? '(durable)' : q.spill ? '(spills to disk)' : ''}</h3>
        <dl>
          <dt>Waiting</dt><dd>{n(q.len)} · {formatBytes(q.bytes)}</dd>
          <dt>In flight</dt><dd>{n(q.in_flight)}</dd>
          {#if q.spill || q.durable}<dt>On disk</dt><dd>{n(q.disk_len)} · {formatBytes(q.disk_bytes)}{q.spilling ? ' · spilling' : ''}</dd>{/if}
          <dt>Delivered</dt><dd>{n(q.delivered)}</dd>
          <dt>Redelivered</dt><dd>{n(q.redelivered)} <span class="muted">({n(q.nacked)} refused)</span></dd>
          <dt>Dead letters</dt><dd class:warn={q.dead_lettered > 0}>{n(q.dead_lettered)}</dd>
          <dt>Dropped</dt>
          <dd>
            full {n(q.dropped_full)} · timeout {n(q.dropped_timeout)} · budget {n(q.dropped_budget)} · too large {n(q.dropped_oversized)} · evicted {n(q.evicted)}{q.dropped_disk_error ? ` · disk errors ${n(q.dropped_disk_error)}` : ''}
          </dd>
          {#if report.counters.deduplicated}<dt>Duplicates</dt><dd title="Not queued: the node had an event with the same key before (its dedup setting).">{n(report.counters.deduplicated)}</dd>{/if}
          <dt>Blocked</dt><dd>{n(q.blocked_ms)} ms</dd>
        </dl>
      </section>
    {/if}

    {#if report.reservations && (report.reservations.declared.length || report.reservations.requested.length)}
      <section>
        <h3>Reserved</h3>
        <dl>
          {#each report.reservations.declared as r (r.type + r.key)}
            <dt>{r.field}</dt><dd class="mono" title={r.type}>{describeResource(r)}</dd>
          {/each}
          {#each report.reservations.requested as r (r.type + r.key)}
            <dt>By the plugin</dt><dd class="mono" title={r.type}>{describeResource(r)}</dd>
          {/each}
        </dl>
      </section>
    {/if}

    <section>
      <h3>Link</h3>
      <dl>
        <dt>Round trip</dt><dd>{report.link.heartbeats.last_rtt_ms === null ? '—' : `${report.link.heartbeats.last_rtt_ms.toFixed(1)} ms`}</dd>
        <dt>Heartbeats</dt><dd>{n(report.link.heartbeats.answered)} answered · {n(report.link.heartbeats.missed)} missed</dd>
        <dt>Connections</dt>
        <dd>
          {n(report.link.connections.accepted)} accepted · {n(report.link.connections.rejected)} rejected · {n(report.link.connections.replaced)} replaced
        </dd>
        <dt>Lost</dt>
        <dd>
          closed {n(report.link.connections.closed_by_plugin)} · timed out {n(report.link.connections.timed_out)} · I/O {n(report.link.connections.io_errors)} · protocol {n(report.link.connections.protocol_violations)}
        </dd>
      </dl>
    </section>
  </div>
{/if}

<style>
  .stats {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(280px, 1fr));
    gap: var(--space-3);
  }

  section {
    padding: var(--space-3);
    border: 1px solid var(--border);
    border-radius: var(--radius);
  }

  h3 {
    margin: 0 0 var(--space-2);
    color: var(--text-muted);
    font-size: var(--text-xs);
    font-weight: 600;
    letter-spacing: 0.04em;
    text-transform: uppercase;
  }

  dl {
    display: grid;
    grid-template-columns: max-content 1fr;
    gap: var(--space-1) var(--space-3);
    margin: 0;
    font-size: var(--text-sm);
  }

  dt {
    color: var(--text-muted);
  }

  dd {
    margin: 0;
    font-variant-numeric: tabular-nums;
  }

  .warn {
    color: var(--warn);
  }

  .error {
    color: var(--danger);
    overflow-wrap: anywhere;
  }

  .small {
    font-size: var(--text-sm);
  }
</style>

<script lang="ts">
  // A partitioned scene's slots: a strip of every slot coloured by its
  // host and shaded by its rate (hover for the figures), and a table per
  // host. Rates come from successive samples of each host.
  import { formatRate } from '../../lib/scenes';
  import { describeSlots, SlotRates, type SlotHost, type SlotHostRow, type SlotRow } from '../../lib/slots';
  import { formatBytes } from '../node/uploads';

  let { hosts, slots }: { hosts: SlotHost[]; /** The scene's slot count. */ slots: number } = $props();

  const rates = new SlotRates();
  let rows = $state<SlotRow[]>([]);
  let table = $state<SlotHostRow[]>([]);
  $effect(() => {
    rates.observe(hosts);
    rows = rates.slots(hosts);
    table = rates.hosts(hosts);
  });

  const busiest = $derived(Math.max(0, ...rows.map((r) => r.events_per_second ?? 0)));
  const bySlot = $derived(new Map(rows.map((r) => [r.slot, r])));
  const name = (id: string | null | undefined) => id ?? 'this server';
  const colour = (host: number) => `var(--group-${(host % 8) + 1})`;
  // Shaded from a quarter to full by its rate; a slot nobody holds is left blank.
  const shade = (rate: number | null) => (busiest > 0 && rate !== null ? 0.25 + 0.75 * (rate / busiest) : 0.25);
  const n = (v: number) => v.toLocaleString();
  const rate = (v: number | null) => (v === null ? '—' : formatRate(v));
</script>

<div class="strip" role="img" aria-label={`${slots} slots over ${hosts.length} host(s)`} style={`--slots: ${slots}`}>
  {#each { length: slots }, slot (slot)}
    {@const r = bySlot.get(slot)}
    {#if r}
      <span
        class="cell"
        style={`background: ${colour(r.host)}; opacity: ${shade(r.events_per_second)}`}
        data-tooltip={`Slot ${slot} on ${name(r.instance_id)} (epoch ${r.epoch}): ${rate(r.events_per_second)} events/s, ${r.bytes_per_second === null ? '—' : formatBytes(r.bytes_per_second)}/s, ${n(r.queued)} queued`}
      ></span>
    {:else}
      <span class="cell none" data-tooltip={`Slot ${slot}: no host reports it`}></span>
    {/if}
  {/each}
</div>

<div class="card table-card">
  <table class="table">
    <thead>
      <tr>
        <th>Host</th>
        <th>Slots</th>
        <th class="num">Count</th>
        <th class="num">Events /s</th>
        <th class="num">Bytes /s</th>
        <th class="num">Share</th>
        <th class="num">Queued</th>
        <th class="num">Epoch</th>
      </tr>
    </thead>
    <tbody>
      {#each table as h, i (h.instance_id ?? i)}
        <tr>
          <td>
            <span class="swatch" style={`background: ${colour(i)}`}></span>
            <span class="mono">{name(h.instance_id)}</span>
            {#if h.stale}<span class="badge warn" title="Its last report is old">stale</span>{/if}
          </td>
          <td class="ranges">{describeSlots(h.ranges)}</td>
          <td class="num">{n(h.slots)}</td>
          <td class="num">{formatRate(h.events_per_second)}</td>
          <td class="num">{formatBytes(h.bytes_per_second)}</td>
          <td class="num">{Math.round(h.share * 100)} %</td>
          <td class="num">{n(h.queued)}</td>
          <td class="num">{h.epochs.join(', ')}</td>
        </tr>
      {/each}
    </tbody>
  </table>
</div>

<style>
  .strip {
    display: grid;
    grid-template-columns: repeat(min(var(--slots), 128), 1fr);
    gap: 1px;
    padding: var(--space-2);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--surface);
  }

  .cell {
    display: block;
    height: var(--space-3);
  }

  .cell.none {
    background: var(--border);
  }

  .swatch {
    display: inline-block;
    width: var(--space-2);
    height: var(--space-2);
    margin-right: var(--space-1);
    border-radius: var(--radius-sm);
    vertical-align: middle;
  }

  .table-card {
    padding: 0;
    overflow-x: auto;
  }

  .num {
    text-align: right;
    font-variant-numeric: tabular-nums;
    white-space: nowrap;
  }

  .ranges {
    max-width: 24rem;
  }
</style>

// Run with `npm test` (Node's test runner, which reads the TypeScript itself).
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { History, WINDOW_MS, type OverviewEvent, type Rates } from '../src/lib/overview.ts';

const usage = { used_bytes: 25, limit_bytes: 100 };

function event(time: number, rates: Rates | null): OverviewEvent {
  return {
    time,
    hub_address: 'a:1',
    hub_connections: { connected: 0, pending: 0, refused_busy: 0, failed_handshakes: 0 },
    queued_memory: usage,
    spill_memory: usage,
    spill_disk: usage,
    counts: { total: 0, running: 0, waiting: 0, failed: 0, not_running: 0, disabled: 0 },
    rates,
    attention: { rows: [], total: 0, offset: 0, limit: 10 },
  };
}

test('samples take the server’s rates and the shares of each limit', () => {
  const h = new History();
  assert.equal(h.add(event(1000, null)), null);
  const s = h.add(event(2000, { produced: 10, delivered: 8, dropped: 1, produced_bytes: 0, delivered_bytes: 0 }))!;
  assert.deepEqual(s, { time: 2000, produced: 10, delivered: 8, dropped: 1, queued: 25, spillMemory: 25, spillDisk: 25 });
  // Not newer than the last: left out.
  assert.equal(h.add(event(2000, { produced: 1, delivered: 1, dropped: 0, produced_bytes: 0, delivered_bytes: 0 })), null);
});

test('samples older than the window go', () => {
  const h = new History();
  const r = { produced: 1, delivered: 1, dropped: 0, produced_bytes: 0, delivered_bytes: 0 };
  h.add(event(1000, r));
  h.add(event(1000 + WINDOW_MS + 1, r));
  assert.equal(h.samples.length, 1);
});

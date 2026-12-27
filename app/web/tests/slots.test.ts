import { test } from 'node:test';
import assert from 'node:assert/strict';
import { describeSlots, fromPartitioningForm, slotCount, toPartitioningForm } from '../src/lib/slots.ts';

test('slot ranges read as people count', () => {
  assert.equal(describeSlots([[0, 64], [128, 129]]), '0–63, 128');
  assert.equal(slotCount([[0, 64], [128, 129]]), 65);
});

test('partitioning round-trips through the form', () => {
  assert.deepEqual(fromPartitioningForm(toPartitioningForm(undefined)), { problems: [] });
  const p = { slots: 64, hosts: { min: 2, max: 4 } };
  assert.deepEqual(fromPartitioningForm(toPartitioningForm(p)), { value: p, problems: [] });
  // Empty fields are left out (the server's defaults apply).
  assert.deepEqual(fromPartitioningForm({ enabled: true, slots: '', min: '', max: '' }), { value: {}, problems: [] });
});

test('partitioning problems are all reported', () => {
  const { problems } = fromPartitioningForm({ enabled: true, slots: '0', min: '3', max: '2' });
  assert.equal(problems.length, 2, problems.join('; '));
  const r = fromPartitioningForm({ enabled: true, slots: '2', min: '3', max: '' });
  assert.deepEqual(r.problems, ['Hosts, at least: not above the slots']);
});

test('slot rates come from successive samples, host by host', async () => {
  const { SlotRates } = await import('../src/lib/slots.ts');
  const host = (id: string, time: number, from: number, to: number, events: number[]) => ({
    instance_id: id,
    sample_time: time,
    figures: {
      slots: 4,
      held: [{ range: [from, to] as [number, number], epoch: 2 }],
      events,
      bytes: events.map((e) => e * 100),
      queued: events.map(() => 1),
    },
  });
  const r = new SlotRates();
  r.observe([host('a', 0, 0, 2, [0, 0]), host('b', 0, 2, 4, [0, 0])]);
  assert.equal(r.slots([host('a', 0, 0, 2, [0, 0])])[0].events_per_second, null);
  const now = [host('a', 1000, 0, 2, [10, 30]), host('b', 2000, 2, 4, [20, 0])];
  r.observe(now);
  const slots = r.slots(now);
  assert.deepEqual(
    slots.map((s) => [s.slot, s.host, s.events_per_second]),
    [[0, 0, 10], [1, 0, 30], [2, 1, 10], [3, 1, 0]],
  );
  assert.equal(slots[1].bytes_per_second, 3000);
  const hosts = r.hosts(now);
  assert.deepEqual(hosts.map((h) => [h.instance_id, h.slots, h.events_per_second, h.queued]), [['a', 2, 40, 2], ['b', 2, 10, 2]]);
  assert.equal(hosts[0].share, 0.8);
  // The same sample again changes nothing; a counter that went down starts over.
  r.observe(now);
  assert.equal(r.slots(now)[1].events_per_second, 30);
  const restarted = [host('a', 2000, 0, 2, [1, 40]), host('b', 2000, 2, 4, [20, 0])];
  r.observe(restarted);
  assert.deepEqual(r.slots(restarted).map((s) => s.events_per_second), [null, 10, 10, 0]);
});

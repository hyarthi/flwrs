import assert from 'node:assert/strict';
import { test } from 'node:test';
import { figureOf, percent, shareRows, type InstanceLoad } from '../src/lib/load.ts';

const load: InstanceLoad = {
  scenes: 2,
  total: { nodes: 6, events_per_second: 10, bytes_per_second: 100, cpu_cores: 1, memory_bytes: 600 },
  shares: { cpu: 0.25, memory: 0.6, events: 0.001 },
  dominant: 0.6,
  dimension: 'memory',
};

test('only dimensions with a capacity are listed, the largest marked', () => {
  assert.deepEqual(
    shareRows(load).map((r) => [r.id, r.dominant]),
    [['cpu', false], ['memory', true], ['events', false]],
  );
});

test('shares read as whole percents', () => {
  assert.deepEqual([0, 0.001, 0.256, 1.2].map(percent), ['0 %', '<1 %', '26 %', '120 %']);
});

test('figures come with their limit and its source', () => {
  const capacity = { cores: 4, memory_bytes: 1000, events_per_second: 0, bytes_per_second: 0, max_scenes: null, max_nodes: null, sources: { cores: 'cgroup' } };
  assert.deepEqual(figureOf('cpu', load, capacity), { used: 1, limit: 4, source: 'cgroup' });
  assert.deepEqual(figureOf('scenes', load, capacity), { used: 2, limit: null, source: null });
  assert.deepEqual(figureOf('memory', load), { used: 600, limit: null, source: null });
});

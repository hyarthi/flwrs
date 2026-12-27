import { test } from 'node:test';
import assert from 'node:assert/strict';
import { fits, pickStore } from '../src/lib/queueStores.ts';

test('a kind of queue’s own setting comes before the umbrella', () => {
  const server = { any: 'db', spill: 'files' };
  const scene = { any: 'pg' };
  assert.equal(pickStore('spill', {}, scene, server), 'files');
  assert.equal(pickStore('durable', {}, scene, server), 'pg');
  assert.equal(pickStore('durable', { durable: 'nats' }, scene, server), 'nats');
  assert.equal(pickStore('cool', {}, {}, {}), 'sqlite');
});

test('spill queues never go to a broker', () => {
  assert.equal(fits('spill', 'kafka'), false);
  assert.equal(fits('durable', 'kafka'), true);
  assert.equal(fits('spill', 'postgres'), true);
});

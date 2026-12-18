// Run with `npm test` (Node's test runner, which reads the TypeScript itself).
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { MAX_IDS, idBatches, pageInfo } from '../src/lib/paging.ts';

test('a server’s page is placed and clamped', () => {
  assert.deepEqual(pageInfo(20, 10, 23, 3), { page: 2, pages: 3, total: 23, first: 20, shown: 3 });
  // Past the end (the list shrank since the page was asked for): the last page.
  assert.equal(pageInfo(90, 10, 23, 0).page, 2);
  assert.deepEqual(pageInfo(0, 10, 0, 0), { page: 0, pages: 1, total: 0, first: 0, shown: 0 });
});

test('ids go in batches the server takes', () => {
  const ids = Array.from({ length: MAX_IDS * 2 + 1 }, (_, i) => `p${i}`);
  assert.deepEqual(idBatches(ids).map((b) => b.length), [MAX_IDS, MAX_IDS, 1]);
  assert.deepEqual(idBatches([]), []);
});

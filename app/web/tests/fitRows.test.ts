// Run with `npm test` (Node's test runner, which reads the TypeScript itself).
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { rowsThatFit } from '../src/lib/fitRows.ts';

const area = { top: 52, height: 748 };

test('a list at the top of the page fills the room below it', () => {
  // Rows from y = 200 down to 800, less the pager (72): 528 px of 44 px rows.
  assert.equal(rowsThatFit(area, 200, 40, 44), 12);
  // A taller window holds more.
  assert.equal(rowsThatFit({ top: 52, height: 1148 }, 200, 40, 44), 21);
});

test('a list further down the page holds a screenful', () => {
  // Starts below the fold: the area's height less its head and pager.
  assert.equal(rowsThatFit(area, 1400, 0, 26), Math.floor((748 - 72) / 26));
});

test('the size stays between a few rows and what the server answers', () => {
  assert.equal(rowsThatFit({ top: 0, height: 200 }, 100, 0, 44), 5);
  assert.equal(rowsThatFit({ top: 0, height: 100_000 }, 0, 0, 20), 200);
});

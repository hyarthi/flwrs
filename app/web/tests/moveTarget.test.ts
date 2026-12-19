import assert from 'node:assert/strict';
import { test } from 'node:test';
import { parseTarget } from '../src/lib/moveTarget.ts';

const none = { labels: '', accelerators: '', libraries: '', os: '', arch: '' };

test('fields become requirements', () => {
  assert.deepEqual(parseTarget({ ...none, labels: 'zone=a, url=x=y', accelerators: 'cuda 12, coreml', arch: ' aarch64 ' }), {
    target: { requires: { labels: { zone: 'a', url: 'x=y' }, accelerators: { cuda: '12', coreml: '*' }, arch: 'aarch64' } },
    problem: null,
  });
});

test('nothing given is no target; a bare word is no label', () => {
  assert.deepEqual(parseTarget(none), { target: null, problem: null });
  assert.equal(parseTarget({ ...none, labels: 'zone' }).target, null);
  assert.match(parseTarget({ ...none, labels: 'zone' }).problem ?? '', /name=value/);
});

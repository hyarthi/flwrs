// Run with `npm test` (Node's test runner, which reads the TypeScript itself).
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { fromForm, parseTaints, placementSummary, tagProblems, toForm } from '../src/lib/placement.ts';

test('a placement policy round-trips through the form', () => {
  const policy = {
    strategy: 'pack',
    labels: { zone: 'a' },
    weight: 5,
    tolerations: [{ key: 'gpu' }, { key: 'site', value: 'b', effect: 'no_execute' }],
    apart_from: ['db'],
    with: ['cache'],
    spread: { label: 'zone', among: 'ha', max_skew: 2 },
    future: 1,
  };
  const form = toForm(policy);
  assert.equal(form.tolerations, 'gpu, site=b:no_execute');
  const back = fromForm(form, policy);
  assert.deepEqual(back.problems, []);
  assert.deepEqual(back.policy, policy, 'unknown keys kept');
  assert.equal(placementSummary(policy), 'prefers zone=a; tolerates gpu, site=b:no_execute; preferably not beside db; beside cache; spread over zone among ha; weight 5');
});

test('the form says what doesn’t hold', () => {
  const form = { ...toForm({}), required: true, labels: 'zone', weight: '5', with: 'x', tolerations: 'a:soon', spreadLabel: 'zone', maxSkew: '0' };
  const { problems } = fromForm(form);
  assert.deepEqual(problems, [
    'Labels: “zone” isn’t key=value',
    'Tolerations: “a:soon”: the effect is one of no_schedule, prefer_no_schedule, no_execute',
    'Weight: only for a preference (not required)',
    'Beside: only a preference (not required)',
    'Most uneven by: a whole number from 1 to 1000000',
    'Spread: name both the label and the tag',
  ]);
});

test('taints need an effect; tags are names', () => {
  assert.deepEqual(parseTaints('gpu=a100:no_schedule, maintenance:no_execute'), {
    taints: [
      { key: 'gpu', value: 'a100', effect: 'no_schedule' },
      { key: 'maintenance', effect: 'no_execute' },
    ],
    problems: [],
  });
  assert.equal(parseTaints('gpu').problems.length, 1);
  assert.deepEqual(tagProblems('db, Web').problems, ['“Web”: lowercase letters, digits, _ and -, starting with a letter']);
});

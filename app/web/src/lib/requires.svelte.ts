// What a setting's value needs of the machine its node runs on
// (`x-flwrs-requires`), and whether a machine scenes run on has it: this
// server, or in a cluster a live instance (`POST /server/capabilities/meets`).
// Answers are cached for a minute per requirement; a field asks only for its
// own values, and asks again after that.

import { api } from './api';
import type { Schema } from './schemaForm';

/** A target's `requires` object. */
export type Requires = Record<string, unknown>;

export interface RequiresHint {
  values?: Record<string, Requires | Requires[]>;
  set?: Requires | Requires[];
  fallback?: boolean | string;
}

export interface Meets {
  available: boolean;
  reason?: string;
  instances?: string[];
}

const TTL_MS = 60_000;
const answers = $state<Record<string, { meets: Meets; time: number }>>({});
const asking = new Set<string>();

function list(r: Requires | Requires[]): Requires[] {
  return Array.isArray(r) ? r : [r];
}

/** What each value of the field needs (`set`: every value). */
export function requirementsOf(schema: Schema): Map<string, Requires[]> | null {
  const hint = schema['x-flwrs-requires'] as RequiresHint | undefined;
  if (!hint) return null;
  const out = new Map<string, Requires[]>();
  for (const [value, r] of Object.entries(hint.values ?? {})) out.set(value, list(r));
  if (hint.set) out.set('*', list(hint.set));
  return out;
}

/** Whether the plugin runs without it: `true`, or the sibling setting's name, or none. */
export function fallbackOf(schema: Schema): boolean | string {
  return (schema['x-flwrs-requires'] as RequiresHint | undefined)?.fallback ?? false;
}

/** The answer for `anyOf` (`undefined` while asking; asks once in a while). */
export function meets(anyOf: Requires[]): Meets | undefined {
  const key = JSON.stringify(anyOf);
  const known = answers[key];
  if ((!known || Date.now() - known.time > TTL_MS) && !asking.has(key)) {
    asking.add(key);
    api<Meets[]>('/server/capabilities/meets', { method: 'POST', json: { requires: [anyOf] } })
      .then(([m]) => {
        if (m) answers[key] = { meets: m, time: Date.now() };
      })
      .catch(() => {})
      .finally(() => asking.delete(key));
  }
  return known?.meets;
}

/** Why a value isn't available (`null`: it is, or isn't known yet). */
export function unavailable(schema: Schema, value: unknown): string | null {
  const reqs = requirementsOf(schema);
  if (!reqs) return null;
  for (const anyOf of [reqs.get(typeof value === 'string' ? value : JSON.stringify(value)), reqs.get('*')]) {
    if (!anyOf) continue;
    const m = meets(anyOf);
    if (m && !m.available) return m.reason ?? 'no machine meets what it needs';
  }
  return null;
}

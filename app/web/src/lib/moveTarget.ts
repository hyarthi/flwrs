// A group of instances as the Move dialog's fields, read into a target.

import type { Requires, Target } from './cluster.svelte';

export interface GroupFields {
  /** `zone=a, rack=r1` */
  labels: string;
  /** `cuda 12, coreml`: a name, and the lowest version if any. */
  accelerators: string;
  libraries: string;
  os: string;
  arch: string;
}

const items = (text: string) =>
  text
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean);

function versions(text: string): Record<string, string> {
  return Object.fromEntries(
    items(text).map((item) => {
      const [name, ...rest] = item.split(/\s+/);
      return [name, rest.join(' ') || '*'];
    }),
  );
}

/** The target, or what's wrong with it; neither while nothing is given. */
export function parseTarget(fields: GroupFields): { target: Target | null; problem: string | null } {
  const requires: Requires = {};
  const labels: Record<string, string> = {};
  for (const item of items(fields.labels)) {
    const at = item.indexOf('=');
    if (at < 1) return { target: null, problem: `“${item}” isn’t a label: write name=value` };
    labels[item.slice(0, at).trim()] = item.slice(at + 1).trim();
  }
  if (Object.keys(labels).length) requires.labels = labels;
  const accelerators = versions(fields.accelerators);
  if (Object.keys(accelerators).length) requires.accelerators = accelerators;
  const libraries = versions(fields.libraries);
  if (Object.keys(libraries).length) requires.libraries = libraries;
  if (fields.os.trim()) requires.os = fields.os.trim();
  if (fields.arch.trim()) requires.arch = fields.arch.trim();
  return { target: Object.keys(requires).length ? { requires } : null, problem: null };
}

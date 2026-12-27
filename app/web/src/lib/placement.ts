// A scene-level placement group's policy as form fields and back: where the
// scene runs in a cluster (labels, taints it tolerates, other scenes' tags it
// keeps away from or beside, spread over a label). Lists are typed as text,
// comma-separated. Plain functions, so they can be checked without a browser.

export const EFFECTS = ['no_schedule', 'prefer_no_schedule', 'no_execute'] as const;
export type Effect = (typeof EFFECTS)[number];

export interface Toleration {
  key: string;
  value?: string;
  effect?: Effect;
}

export interface Taint {
  key: string;
  value?: string;
  effect: Effect;
}

/** The form. */
export interface PlacementForm {
  required: boolean;
  /** `zone=a, disk=ssd` */
  labels: string;
  /** 1–100, preferences only; '' = 1. */
  weight: string;
  /** `gpu`, `gpu=a100:no_schedule`, `maintenance:no_execute` */
  tolerations: string;
  /** Tags, comma-separated. */
  apartFrom: string;
  with: string;
  spreadLabel: string;
  spreadAmong: string;
  /** '' = 1. */
  maxSkew: string;
}

const split = (text: string) =>
  text
    .split(',')
    .map((s) => s.trim())
    .filter((s) => s !== '');

/** `key[=value][:effect]`; a taint needs its effect. */
function parseTaintLike(text: string): { key: string; value?: string; effect?: string } {
  const colon = text.lastIndexOf(':');
  const [head, effect] = colon >= 0 ? [text.slice(0, colon), text.slice(colon + 1).trim()] : [text, undefined];
  const eq = head.indexOf('=');
  const key = (eq >= 0 ? head.slice(0, eq) : head).trim();
  const value = eq >= 0 ? head.slice(eq + 1).trim() : undefined;
  return { key, ...(value !== undefined ? { value } : {}), ...(effect !== undefined ? { effect } : {}) };
}

const describe = (t: { key: string; value?: string; effect?: string }) =>
  `${t.key}${t.value !== undefined ? `=${t.value}` : ''}${t.effect ? `:${t.effect}` : ''}`;

export function formatTaints(list: readonly Taint[]): string {
  return list.map(describe).join(', ');
}

/** Taints as typed, or the problems. */
export function parseTaints(text: string): { taints: Taint[]; problems: string[] } {
  const taints: Taint[] = [];
  const problems: string[] = [];
  for (const item of split(text)) {
    const t = parseTaintLike(item);
    if (!t.key) problems.push(`“${item}”: no key`);
    else if (!t.effect) problems.push(`“${item}”: say its effect (${EFFECTS.join(', ')}) after a colon`);
    else if (!(EFFECTS as readonly string[]).includes(t.effect)) problems.push(`“${item}”: the effect is one of ${EFFECTS.join(', ')}`);
    else taints.push(t as Taint);
  }
  return { taints, problems };
}

export function toForm(policy: Record<string, unknown>): PlacementForm {
  const labels = (policy.labels as Record<string, string> | undefined) ?? {};
  const spread = policy.spread as { label?: string; among?: string; max_skew?: number } | undefined;
  const tags = (v: unknown) => (Array.isArray(v) ? v.join(', ') : '');
  return {
    required: policy.required === true,
    labels: Object.entries(labels)
      .map(([k, v]) => `${k}=${v}`)
      .join(', '),
    weight: typeof policy.weight === 'number' ? String(policy.weight) : '',
    tolerations: ((policy.tolerations as Toleration[] | undefined) ?? []).map(describe).join(', '),
    apartFrom: tags(policy.apart_from),
    with: tags(policy.with),
    spreadLabel: spread?.label ?? '',
    spreadAmong: spread?.among ?? '',
    maxSkew: typeof spread?.max_skew === 'number' ? String(spread.max_skew) : '',
  };
}

/** The policy (keys the form doesn't edit kept from `base`), or the problems. */
export function fromForm(form: PlacementForm, base: Record<string, unknown> = {}): { policy: Record<string, unknown>; problems: string[] } {
  const problems: string[] = [];
  const labels: Record<string, string> = {};
  for (const item of split(form.labels)) {
    const eq = item.indexOf('=');
    if (eq <= 0) problems.push(`Labels: “${item}” isn’t key=value`);
    else labels[item.slice(0, eq).trim()] = item.slice(eq + 1).trim();
  }
  const tolerations: Toleration[] = [];
  for (const item of split(form.tolerations)) {
    const t = parseTaintLike(item);
    if (!t.key) problems.push(`Tolerations: “${item}” has no key`);
    else if (t.effect !== undefined && !(EFFECTS as readonly string[]).includes(t.effect))
      problems.push(`Tolerations: “${item}”: the effect is one of ${EFFECTS.join(', ')}`);
    else tolerations.push(t as Toleration);
  }
  const whole = (text: string, what: string, min: number, max: number) => {
    if (text.trim() === '') return undefined;
    const n = Number(text);
    if (!Number.isInteger(n) || n < min || n > max) {
      problems.push(`${what}: a whole number from ${min} to ${max}`);
      return undefined;
    }
    return n;
  };
  const weight = whole(form.weight, 'Weight', 1, 100);
  if (weight !== undefined && form.required) problems.push('Weight: only for a preference (not required)');
  const withTags = split(form.with);
  if (withTags.length && form.required) problems.push('Beside: only a preference (not required)');
  const maxSkew = whole(form.maxSkew, 'Most uneven by', 1, 1_000_000);
  let spread: Record<string, unknown> | undefined;
  if (form.spreadLabel.trim() || form.spreadAmong.trim()) {
    if (!form.spreadLabel.trim() || !form.spreadAmong.trim()) problems.push('Spread: name both the label and the tag');
    else spread = { label: form.spreadLabel.trim(), among: form.spreadAmong.trim(), ...(maxSkew !== undefined ? { max_skew: maxSkew } : {}) };
  }
  const known = ['strategy', 'required', 'labels', 'weight', 'tolerations', 'apart_from', 'with', 'spread'];
  const policy: Record<string, unknown> = {
    ...Object.fromEntries(Object.entries(base).filter(([k]) => !known.includes(k))),
    strategy: 'pack',
    ...(form.required ? { required: true } : {}),
    ...(Object.keys(labels).length ? { labels } : {}),
    ...(weight !== undefined && !form.required ? { weight } : {}),
    ...(tolerations.length ? { tolerations } : {}),
    ...(split(form.apartFrom).length ? { apart_from: split(form.apartFrom) } : {}),
    ...(withTags.length ? { with: withTags } : {}),
    ...(spread ? { spread } : {}),
  };
  return { policy, problems };
}

/** A placement policy in a few words. */
export function placementSummary(policy: Record<string, unknown>): string {
  const f = toForm(policy);
  const parts: string[] = [];
  if (f.labels) parts.push(`${f.required ? 'only' : 'prefers'} ${f.labels}`);
  if (f.tolerations) parts.push(`tolerates ${f.tolerations}`);
  if (f.apartFrom) parts.push(`${f.required ? 'never' : 'preferably not'} beside ${f.apartFrom}`);
  if (f.with) parts.push(`beside ${f.with}`);
  if (f.spreadLabel) parts.push(`spread over ${f.spreadLabel} among ${f.spreadAmong}`);
  if (f.weight && !f.required) parts.push(`weight ${f.weight}`);
  return parts.join('; ') || 'anywhere';
}

/** Scene tags: 1–64 of lowercase letters, digits, `_` and `-`, starting with a letter. */
export function tagProblems(text: string): { tags: string[]; problems: string[] } {
  const tags = split(text);
  const problems = tags.filter((t) => !/^[a-z][a-z0-9_-]{0,63}$/.test(t)).map((t) => `“${t}”: lowercase letters, digits, _ and -, starting with a letter`);
  if (tags.length > 32) problems.push('At most 32 tags');
  return { tags, problems };
}

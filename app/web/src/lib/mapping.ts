// The mapping editor's model: a mapping as editable rows (and back), dot
// paths for schema fields, and sample payloads from a schema.

import type { Codec, HashAlgorithm, Condition, ConditionOp, Mapping, MappingRule, SchemaField } from './sceneView';

export type RuleKind = 'copy' | 'set' | 'lua' | 'template' | 'delete' | 'decode' | 'encode' | 'hash';

/** A rule as the editor holds it (a `set` value as JSON text). */
export interface RuleRow {
  id: number;
  kind: RuleKind;
  target: string;
  source: string;
  value: string;
  lua: string;
  template: string;
  /** A decode / encode rule's format. */
  codec: Codec;
  /** A hash rule's algorithm, and its text ('': by the target's type). */
  hash: HashAlgorithm;
  hashText: '' | 'base64' | 'base64url' | 'hex';
}

/** The formats decode / encode rules offer, with their labels. */
export const CODECS: { codec: Codec; label: string }[] = [
  { codec: 'json', label: 'JSON' },
  { codec: 'yaml', label: 'YAML' },
  { codec: 'csv', label: 'CSV' },
  { codec: 'xml', label: 'XML' },
  { codec: 'msgpack', label: 'MessagePack' },
  { codec: 'base64', label: 'Base64' },
  { codec: 'base64url', label: 'Base64 (URL-safe)' },
  { codec: 'hex', label: 'Hex' },
];

/** The hashes hash rules offer (the last three are checksums: also numbers). */
export const HASHES: { hash: HashAlgorithm; label: string }[] = [
  { hash: 'sha256', label: 'SHA-256' },
  { hash: 'sha384', label: 'SHA-384' },
  { hash: 'sha512', label: 'SHA-512' },
  { hash: 'crc32', label: 'CRC-32' },
  { hash: 'xxh64', label: 'xxHash64' },
  { hash: 'xxh3_64', label: 'XXH3-64' },
];

let nextId = 1;
export const newRow = (kind: RuleKind, target = '', source = ''): RuleRow => ({
  id: nextId++,
  kind,
  target,
  source,
  value: kind === 'set' ? '""' : '',
  lua: kind === 'lua' ? 'return payload.' : '',
  template: '',
  codec: 'json',
  hash: 'sha256',
  hashText: '',
});

export function toRow(rule: MappingRule): RuleRow {
  const kind: RuleKind = rule.hash
    ? 'hash'
    : rule.decode
    ? 'decode'
    : rule.encode
      ? 'encode'
      : rule.delete
        ? 'delete'
        : rule.lua !== undefined
          ? 'lua'
          : rule.template !== undefined
            ? 'template'
            : rule.value !== undefined
            ? 'set'
            : 'copy';
  return {
    id: nextId++,
    kind,
    target: rule.target,
    source: rule.source ?? '',
    value: rule.value !== undefined ? JSON.stringify(rule.value) : '',
    lua: rule.lua ?? '',
    template: rule.template ?? '',
    codec: rule.hash ? 'json' : (rule.decode ?? rule.encode ?? 'json'),
    hash: rule.hash ?? 'sha256',
    hashText: rule.hash && (rule.encode === 'base64' || rule.encode === 'base64url' || rule.encode === 'hex') ? rule.encode : '',
  };
}

/** A row as a rule; a `set` whose value isn't JSON is an error. */
export function toRule(row: RuleRow): MappingRule | { error: string } {
  const target = row.target.trim();
  switch (row.kind) {
    case 'copy':
      return { target, source: row.source.trim() };
    case 'set':
      try {
        return { target, value: JSON.parse(row.value) };
      } catch {
        return { error: `the value for ${target || 'a rule'} isn’t valid JSON` };
      }
    case 'lua':
      return { target, lua: row.lua };
    case 'template':
      return { target, template: row.template };
    case 'delete':
      return { target, delete: true };
    case 'decode':
      return { target, source: row.source.trim(), decode: row.codec };
    case 'encode':
      return { target, source: row.source.trim(), encode: row.codec };
    case 'hash':
      return { target, source: row.source.trim(), hash: row.hash, ...(row.hashText ? { encode: row.hashText } : {}) };
  }
}

/** The editor's state as a mapping (`null` = none: events pass through). */
export interface EditorState {
  /** The condition, as groups and rows (`null`: none). */
  when: Group | null;
  mode: 'merge' | 'replace';
  filter: string | null;
  /** Rules, or a script for the whole output. */
  useScript: boolean;
  script: string;
  rows: RuleRow[];
  /** Kept as it was (no form for it). */
  lua: Mapping['lua'];
}

export function fromMapping(m: Mapping | null): EditorState {
  return {
    when: m?.when ? toGroup(m.when) : null,
    mode: m?.mode ?? 'merge',
    filter: m?.filter?.lua ?? null,
    useScript: !!m?.script,
    script: m?.script?.lua ?? 'return {\n  \n}',
    rows: (m?.rules ?? []).map(toRow),
    lua: m?.lua,
  };
}

export function toMapping(s: EditorState): { mapping: Mapping | null; errors: string[] } {
  const errors: string[] = [];
  const mapping: Mapping = {};
  if (s.when) {
    const when = fromGroup(s.when, errors);
    if (when) mapping.when = when;
  }
  if (s.mode === 'replace') mapping.mode = 'replace';
  if (s.filter !== null) mapping.filter = { lua: s.filter };
  if (s.useScript) {
    mapping.script = { lua: s.script };
  } else if (s.rows.length) {
    mapping.rules = [];
    for (const row of s.rows) {
      const rule = toRule(row);
      if ('error' in rule) errors.push(rule.error);
      else mapping.rules.push(rule);
    }
  }
  if (s.lua) mapping.lua = s.lua;
  return { mapping: Object.keys(mapping).length ? mapping : null, errors };
}

/** A key as a dot-path segment: bare when it can be, else `["…"]`. */
export function segment(key: string, first: boolean): string {
  if (/^[A-Za-z0-9_-]+$/.test(key)) return first ? key : `.${key}`;
  return `[${JSON.stringify(key)}]`;
}

/** An example value for a field, for sample payloads. */
export function sampleOf(field: SchemaField): unknown {
  switch (field.type) {
    case 'STRING':
      return field.key || 'text';
    case 'I32':
    case 'U32':
    case 'I64':
    case 'U64':
      return 1;
    case 'F32':
    case 'F64':
      return 1.5;
    case 'BOOL':
      return true;
    case 'DATETIME':
      return new Date().toISOString();
    case 'BYTES':
      // Base64.
      return btoa(field.content_type === 'application/json' ? '{}' : 'bytes');
    case 'ARRAY':
      return field.element ? [sampleOf(field.element)] : [];
    case 'MAP':
      return field.element ? { key: sampleOf(field.element) } : {};
    case 'OBJECT':
      return samplePayload(field.fields ?? []);
    default:
      return field.type.startsWith('PACKED_') ? [1, 2, 3] : null;
  }
}

export function samplePayload(fields: SchemaField[]): Record<string, unknown> {
  return Object.fromEntries(fields.map((f) => [f.key, sampleOf(f)]));
}

export type Side = 'source' | 'target';

/** The drag-and-drop type of a schema field (its data: `{side, path}`). */
export const FIELD_DRAG_TYPE = 'application/x-flwrs-field';

export function readDraggedField(e: DragEvent): { side: Side; path: string } | null {
  try {
    const v = JSON.parse(e.dataTransfer?.getData(FIELD_DRAG_TYPE) ?? '');
    return (v?.side === 'source' || v?.side === 'target') && typeof v.path === 'string' ? v : null;
  } catch {
    return null;
  }
}

// ---- conditions (`when`) as the editor holds them ----

/** How a group's items combine: every one, at least one, or none of them. */
export type Combine = 'all' | 'any' | 'none';

export interface CompareRow {
  id: number;
  type: 'compare';
  field: string;
  op: ConditionOp;
  /** The value as typed: JSON when it parses (numbers, true, "text", [..]), else text. */
  value: string;
}

export interface Group {
  id: number;
  type: 'group';
  combine: Combine;
  items: (CompareRow | Group)[];
}

export const OPS: { op: ConditionOp; label: string; value: boolean }[] = [
  { op: 'eq', label: '=', value: true },
  { op: 'ne', label: '≠', value: true },
  { op: 'gt', label: '>', value: true },
  { op: 'gte', label: '≥', value: true },
  { op: 'lt', label: '<', value: true },
  { op: 'lte', label: '≤', value: true },
  { op: 'in', label: 'is one of', value: true },
  { op: 'not_in', label: 'is none of', value: true },
  { op: 'contains', label: 'contains', value: true },
  { op: 'starts_with', label: 'starts with', value: true },
  { op: 'ends_with', label: 'ends with', value: true },
  { op: 'matches', label: 'matches (regex)', value: true },
  { op: 'exists', label: 'is set', value: false },
  { op: 'missing', label: 'is not set', value: false },
];

export const takesValue = (op: ConditionOp) => OPS.find((o) => o.op === op)?.value ?? true;

export const newCompare = (field = ''): CompareRow => ({ id: nextId++, type: 'compare', field, op: 'eq', value: '' });
export const newGroup = (combine: Combine = 'all', items: (CompareRow | Group)[] = [newCompare()]): Group => ({
  id: nextId++,
  type: 'group',
  combine,
  items,
});

/** A value as the editor shows it: text as is (unless it would read as JSON), anything else as JSON. */
function valueText(v: unknown): string {
  if (typeof v === 'string') {
    try {
      JSON.parse(v);
      return JSON.stringify(v); // "12", "true": quoted, so they stay text
    } catch {
      return v;
    }
  }
  if (Array.isArray(v)) return v.map(valueText).join(', ');
  return JSON.stringify(v);
}

function parseValue(text: string): unknown {
  const t = text.trim();
  try {
    return JSON.parse(t);
  } catch {
    return t;
  }
}

function toItem(c: Condition): CompareRow | Group {
  if (c.all) return newGroup('all', c.all.map(toItem));
  if (c.any) return newGroup('any', c.any.map(toItem));
  if (c.not) {
    if (c.not.any) return newGroup('none', c.not.any.map(toItem));
    return newGroup('none', [toItem(c.not)]);
  }
  return {
    id: nextId++,
    type: 'compare',
    field: c.field ?? '',
    op: c.op ?? 'eq',
    value: c.value === undefined ? '' : valueText(c.value),
  };
}

/** A condition as the editor's top group. */
export function toGroup(c: Condition): Group {
  const item = toItem(c);
  return item.type === 'group' ? item : newGroup('all', [item]);
}

function fromItem(item: CompareRow | Group, errors: string[]): Condition | null {
  if (item.type === 'group') return fromGroup(item, errors);
  const field = item.field.trim();
  if (!field) {
    errors.push('A condition needs a field');
    return null;
  }
  const c: Condition = { field, op: item.op };
  if (takesValue(item.op)) {
    if (!item.value.trim()) {
      errors.push(`The condition on ${field} needs a value`);
      return null;
    }
    let value = parseValue(item.value);
    if ((item.op === 'in' || item.op === 'not_in') && !Array.isArray(value)) {
      value = item.value.split(',').map(parseValue);
    }
    if (['starts_with', 'ends_with', 'matches', 'contains'].includes(item.op) && typeof value !== 'string' && item.op !== 'contains') {
      value = item.value.trim();
    }
    c.value = value;
  }
  return c;
}

/** A group as a condition (`null` when it's empty). */
export function fromGroup(g: Group, errors: string[]): Condition | null {
  const items = g.items.map((i) => fromItem(i, errors)).filter((c): c is Condition => c !== null);
  if (!items.length) return null;
  if (g.combine === 'none') return { not: items.length === 1 ? items[0] : { any: items } };
  if (items.length === 1) return items[0];
  return g.combine === 'all' ? { all: items } : { any: items };
}

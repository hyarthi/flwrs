# Mappings

An edge between two nodes can change the events that go along it: pick and rename fields, set constants, decode and encode documents, let only some events through. That's its **mapping**. Without one, events pass through unchanged.

The web UI has an editor for mappings, with both nodes' fields side by side and a live test on a sample event. This page describes the JSON behind it, which the API and scene files use.

- [Rules](#rules)
- [Conditions](#conditions): which events go along the edge
- [Templates](#templates)
- [Documents, encodings and hashes](#documents-encodings-and-hashes)
- [Lua](#lua)
- [What's checked, and when it fails](#whats-checked-and-when-it-fails)

## Rules

```json
{ "mode": "merge", "rules": [ { "target": "url", "source": "endpoint" }, { "target": "method", "value": "POST" } ] }
```

**`mode`** is `merge` (the default: start from the input event) or `replace` (start empty, so only the rules' targets are sent).

Rules run in order. Each sets its `target` path from exactly one of:

- `source`: a path in the **input** event (rules never read each other's output). If the input doesn't have it, the rule does nothing;
- `value`: a constant, converted to the target field's type (for a `BYTES` field a string becomes its UTF-8 bytes; for `DATETIME` a string is read as RFC 3339);
- `delete: true`: remove the target;
- `lua`: Lua code that `return`s the value (see [Lua](#lua)). Returning `nil` removes the target, like `delete`;
- `template`: text from a template into a STRING or BYTES target (see [Templates](#templates)).

**Paths** are dot notation: `a.b.c`, indexes `readings[0].value`, and quoted keys for unusual names, `headers["content-type"]`. Missing levels are created when a target is set.

### Examples

A whole event becomes an MQTT message, as JSON:

```json
{ "mode": "replace", "rules": [
  { "target": "topic", "value": "plant/readings" },
  { "target": "payload", "source": ".", "encode": "json" }
] }
```

Only alarms go to this sink, with a text made from the event:

```json
{ "mode": "replace",
  "when": { "field": "temp", "op": "gt", "value": 80 },
  "rules": [
    { "target": "url", "value": "https://hooks.example.com/alerts" },
    { "target": "method", "value": "POST" },
    { "target": "body", "template": "{{ device }} is at {{ temp | round(1) }} °C" }
  ] }
```

## Conditions

A condition (`when`) decides which events go along the edge. Only events that meet it do; the rest are skipped there. To route events like a switch, give each out-edge its own condition. No Lua needed, so it works on every build.

```json
{ "when": { "all": [
    { "field": "status", "op": "eq", "value": "error" },
    { "any": [ { "field": "temp", "op": "gt", "value": 80 }, { "field": "tags", "op": "contains", "value": "urgent" } ] }
] } }
```

- A condition is `all` (a list), `any` (a list), `not` (one condition), or a comparison: `field` (a path in the input), `op`, and `value` for the operators that take one. Operators: `eq`, `ne`, `gt`, `gte`, `lt`, `lte`, `in` / `not_in` (a list of values), `contains` (a substring, or an array element), `starts_with`, `ends_with`, `matches` (a regular expression), `exists` (set and not null), `missing`.
- Values are converted to the field's type when it's known (a DATETIME compares with an RFC 3339 string); numbers compare by value across types. A field that isn't there fails every comparison but `ne`, `not_in` and `missing`.
- It's checked before the Lua `filter`. In the editor: *Condition*, with groups (*all of*, *any of*, *none of*).

## Templates

A `template` rule renders Jinja text (MiniJinja) into its target (the `mapping-template` feature, in every release build):

```json
{ "rules": [ { "target": "body", "template": "Hello {{ name | upper }}: {% if status == 'error' %}failed{% else %}ok{% endif %} ({{ meta.hops }} hops)" } ] }
```

- Variables: the input's fields by name, `payload` (the whole input) and `meta` (`event_id`, `trace_id`, `hops`, `origin_node_id`, `create_time`). Values come as JSON (datetimes as RFC 3339, bytes as base64). A missing variable renders as nothing (`{{ x | default("none") }}` for a fallback).
- `{% if %}`, `{% for %}` (with `loop.index0`, `loop.last`), and filters such as `upper`, `lower`, `trim`, `replace`, `round(1)`, `join(", ")`, `length`, `default`, `tojson`. Nothing is escaped. flwrs adds `hash` (`{{ body | hash }}`: SHA-256 hex; `hash("crc32", encoding="number")`, `encoding="base64"`), `b64encode` / `b64decode` (`url=true` for URL-safe) and `hexencode` / `hexdecode`; a bytes field arrives as base64, so `{{ data | b64decode | hash }}` hashes its bytes.
- Syntax is checked when saved. Each render has a step budget, and its output at most 4 MiB; a template that breaks either, or fails, is a mapping error.

## Documents, encodings and hashes

Bodies usually travel as BYTES (or STRING) holding JSON or another format. A copy rule can decode or encode them:

```json
{ "mode": "replace", "rules": [ { "target": ".", "source": "body", "decode": "json" } ] }
{ "mode": "replace", "rules": [ { "target": "body", "source": ".", "encode": "json" }, { "target": "topic", "value": "readings" } ] }
```

- `"decode": "json"`: the source (BYTES or STRING) is parsed as JSON and shaped by the target field, like a constant (a string becomes BYTES as base64, a DATETIME is RFC 3339), except that object keys the target doesn't declare are dropped. Target `"."` makes the decoded object the whole output (with `mode: replace`).
- `"encode": "json"`: the source value becomes JSON text in a BYTES or STRING target. Source `"."` is the whole input event. Integers stay exact numbers (a JavaScript reader loses precision above 2^53), datetimes are RFC 3339 in UTC, bytes are base64, packed arrays are arrays.
- Text that isn't JSON, or JSON that doesn't fit the target, is a mapping error. At most 32 levels of nesting.
- **Bytes as text** (no feature needed): `"encode": "base64"`, `"base64url"` (no padding) or `"hex"` writes a BYTES or STRING source as text; `"decode"` with the same names reads text back into BYTES (or a STRING, when it's UTF-8). Base64 is read with or without padding, hex in either case.
- **Hashes:** `"hash": "sha256"` on a copy rule writes a digest of the source: BYTES as they are, STRING as UTF-8, anything else as its JSON text (source `"."`: the whole input). What it writes follows the target: a STRING gets hex (or base64, base64url, hex with `"encode"`), BYTES the digest itself, an integer field a checksum's value. Hashes: `sha256`, `sha384`, `sha512`; checksums (fast, not secure, also as numbers): `crc32` (U32, U64 or I64), `xxh64` and `xxh3_64` (U64). E.g. `{"target": "id", "source": ".", "hash": "xxh3_64", "encode": "hex"}` gives every event a content id for the dedupe preset. For signatures (HMAC) use the crypto plugin.
- Other formats (the `mapping-formats` feature, in `edge`): `"yaml"`, `"xml"`, `"csv"` and `"msgpack"`, decoded and encoded as the [codec plugin](../plugins/codec/README.md) does with its default options. Text is read as the target declares it (`temp: '21.5'` or `<temp>21.5</temp>` fills an F64); XML's root element is the document, attributes are `@name`, an element's text beside them `#text`, and encoding writes a `root` element. CSV is a list of rows: it decodes into an ARRAY field (of OBJECTs, the header naming the columns, `,` between them) and encodes an object or a list of them with a header row. MessagePack is binary: decoded from BYTES and encoded into BYTES. For other options (a `;` delimiter, records split into events, a schema registry), use the codec plugin. A server built without the feature refuses these rules (`check` lists them; such scenes import but don't run).

## Lua

For what rules can't express, there's Lua 5.4. Beyond single `lua` rules, a mapping can have:

```json
{
  "filter": { "lua": "return payload.temperature > 30" },
  "script": { "lua": "return { url = 'https://api.example/' .. payload.device, alert = payload.temperature > 40 }" },
  "lua": { "max_instructions": 1000000, "timeout_ms": 50, "max_memory_bytes": 16777216 }
}
```

- `filter`: if it returns `false` or `nil`, the event isn't sent along this edge (Node-RED-style switch routing).
- `script` (instead of `rules`): returns the whole output; `return nil` drops the event on this edge.
- Code sees `payload` (the input event) and `meta` (`event_id`, `trace_id`, `hops`, `origin_node_id`, `create_time`), both read-only. Results are built as new tables. `json.encode(value)` and `json.decode(text)` convert to and from JSON text (the same rules as the codec above; decoded tables are ordinary, writable ones). `hash.sha256(data [, encoding])` (also `sha384`, `sha512`, `crc32`, `xxh64`, `xxh3_64`; encoding `hex` by default, `base64`, `base64url`, `bytes`, and `number` for the checksums), `base64.encode` / `decode` / `encode_url` / `decode_url` and `hex.encode` / `decode` work on strings, which hold BYTES fields as they are. The plugins' Lua (script transform, accumulator and presets, serial scripts, vision rules) has them too.
- **Sandbox:** only `string`, `table`, `math`, `utf8` and `json` are available. No files, processes, environment, network or loading other code (`io`, `os`, `require`, `load`, `dofile` and `debug` aren't there). Globals can't be assigned, so nothing carries over between events. Each edge has its own Lua state.
- **Limits per call** (`lua`, optional; defaults shown above): instructions, wall-clock time, memory. A script that breaks one, or fails, is a mapping error: the event is skipped on that edge, logged and counted.
- **Values:** strings and bytes are Lua strings; integers are exact (a U64 above `i64::MAX` is an error); floats are numbers; a DATETIME is epoch milliseconds (UTC); arrays are 1-based tables; maps and objects are tables; null is `nil`. Results are converted back by the target's schema, so `{}` becomes an empty array or map as the target field says, and a string becomes BYTES for a BYTES field.
- **A server built without Lua** refuses Lua mappings when they're saved. Scenes with Lua can still be **imported** there, but they can't be enabled: their Lua mappings are listed as problems.

## What's checked, and when it fails

**When it's saved:** condition fields must exist in the source's output schema with values of their type, paths must exist in the source node's output schema and the target node's input schema, constants must fit their target field, and a copy can't go between incompatible types (e.g. I32 into STRING). Problems come back as 422, all at once, and Lua code is compiled to check its syntax.

**When it runs:** the output is shaped to the target node's input schema. Conversions that lose nothing happen on their own (I32 → I64, a whole F64 → I32 that fits, OBJECT ↔ MAP). Fields the target doesn't declare are dropped. A value that can't be converted is a **mapping error**: the event isn't sent along that edge, and it's logged (rate-limited) and counted per node.

A failure can be turned into an event of its own by an [error catch](scenes.md#catching-errors).

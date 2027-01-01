# Validate

A transform that checks every event against a **JSON Schema**, and refuses, drops or annotates the ones that fail. flwrs payloads are already typed; what JSON Schema adds is **constraints**: ranges (`minimum`, `maximum`), patterns, enums, lengths, `required` fields, formats (`email`, `uuid`, `ipv4`, …), and conditions (`if` / `then`, `oneOf`, `dependentRequired`).

The same document can also **type** the node: without a `payload_schema`, the configurator takes the payload's fields from the JSON Schema's properties, so one document both declares the payload and checks it.

The codec plugin has the same check as a step after decoding (its `validate` setting), which is where invalid data usually comes in. Use this plugin for events that arrive typed (from MQTT, a mapping, a script), or to route bad events with `annotate`.

## Settings

| Setting | Default | |
|---|---|---|
| `schema` | (required) | The JSON Schema, as JSON or YAML text, or as an object. Draft 2020-12 unless its `$schema` names another. Only references inside it (`#/$defs/…`): nothing is fetched. |
| `payload_schema` | from `schema` | The node's payload fields, `{"fields": […]}`. Needed when the JSON Schema can't type them (`oneOf`, `anyOf`, free-form objects, recursion). |
| `on_invalid` | `nack` | `nack`: refuse the event (the error catch reports it, with the reasons); `drop`: leave it out, with a WARN; `annotate`: send every event on, with `valid_field` and `errors_field`, and route the invalid ones with an edge's `when` (`valid` `eq` `false`). |
| `valid_field` | `valid` | `annotate`: a BOOL field. |
| `errors_field` | `errors` | `annotate`: a list of `{path, message}`, `path` being a JSON pointer into the event (`/readings/0/temp`; empty for the whole event). Empty when the event is valid. |
| `max_errors` | 10 | Errors reported per event. |
| `ignore_formats` | `false` | Don't check `format`. |

## How events are checked

An event is checked in its JSON form, as edge mappings and the codec write it: integers as numbers, BYTES as base64 text, DATETIME as RFC 3339 text (so `format: date-time` holds), packed arrays as arrays. Fields **without a value are left out**, so an optional property can be missing (`required` still refuses it), and a field of type `"number"` isn't refused for being null.

A `BLOB_REF` field (a reference to bytes in the server's blob store: a file, an image, a document) is checked as its reference, never its bytes, which aren't read: `{"blob": {"id": "…", "size": 1234, "sha256": "…", "content_type": "image/png"}}`, `sha256` (64 hex digits) and `content_type` only when the reference has them. So a schema can limit a file's size or type:

```yaml
file:
  type: object
  required: [blob]
  properties:
    blob:
      type: object
      properties:
        size: { maximum: 10485760 }
        content_type: { enum: [image/png, image/jpeg] }
```

The configurator can't tell such a property from an ordinary object, so a node with blob fields declares `payload_schema` (the field's type `BLOB_REF`). To check a blob's contents, decode it first (the codec plugin reads blobs).

When the node is typed from the JSON Schema, the fields come in name order, with the types the HTTP and WebSocket sources use for JSON Schema: `integer` is `I64`, `number` `F64`, `string` with `format: date-time` a `DATETIME`, `contentEncoding: base64` `BYTES`, arrays and objects as theirs. A property the schema names but a declared `payload_schema` lacks gets a warning: it's always missing.

## Several events at once

A node works on one event at a time. With `runtime.threads` set to more (the node's *Threads* setting), it works on that many at once, and its outputs still come in the order of the events. It pays off once an event takes about 0.1 ms of computing or more (large events with long schemas); most checks take far less. Cheaper events are handled faster one at a time, by up to a third. Leave cores free for the workflows next to it.

## Example

Refuse readings outside the sensor's range, and send the rest on:

```yaml
type: object
required: [device, temp]
properties:
  device: { type: string, pattern: "^[a-z0-9-]+$" }
  temp: { type: number, minimum: -40, maximum: 125 }
  unit: { enum: [C, F] }
```

With `on_invalid: annotate`, an edge with `when: {"field": "valid", "op": "eq", "value": false}` sends the bad ones to a debug sink, and one with `true` sends the good ones on.

# Codec

A transform that **decodes** documents into typed records, or **encodes** values into documents. Formats: JSON, YAML, MessagePack, CSV (any single-character delimiter: TSV, semicolons, …), XML, spreadsheets (reads XLSX, XLSM, XLSB, XLS and ODS; writes XLSX), Apache Parquet, Apache Avro and Protocol Buffers, the last two also through a schema registry (the Confluent wire format).

flwrs payloads are typed, so a decoded record gets the fields its node declares, and values are converted to their declared types on the way: a CSV cell `20.5` becomes an `F64`, `2026-12-10 08:00:00` a `DATETIME`, and a single XML `<item>` becomes a one-item list where a list is declared. The node's payload schemas come from its **configurator**, from one of:

1. **Record schema** (`record_schema`): the fields of one record, declared by hand;
2. **The format's schema**: Avro's `avro.schema`, Protobuf's message (`protobuf.proto` / `proto_files`), or the registry subject's schema (`registry.subject`, without a schema of the node's own);
3. **Sample** (`sample`): an uploaded example document. The fields are inferred from its records: types widen across records (integers and decimals → `F64`), text that looks like numbers, booleans or dates becomes those for CSV and XML, codes with leading zeros (`007`) stay text, and fields whose records disagree become `STRING` (with a warning). Review the result: it's a starting point;
4. **Validate** (`validate`): a JSON Schema of an object, which also checks every record.

## Settings

| Setting | Default | |
|---|---|---|
| `mode` | `decode` | `decode`: a document becomes records; `encode`: a value becomes a document. |
| `format` | (required) | `json`, `yaml`, `msgpack`, `csv`, `xml`, `spreadsheet`, `parquet`, `avro`, `protobuf`. |
| `input` | decode: `data`; encode: `.` | Decode: the field holding the document. Encode: the field holding the value, or `.` for the whole payload. |
| `output` | decode: `.`; encode: `data` | Decode: the field the record goes to, or `.` for its fields at the top of the output. Encode: the field the document goes to. |
| `records` | `one` | `one`: one output per event. `split` (decoding): one output per record: a CSV document's, a sheet's, a Parquet or Avro container file's rows, delimited Protobuf messages, a YAML stream's documents, a MessagePack stream's values, a top-level array's items, or the list at `records_path`. |
| `records_path` | | Decoding: a dot path inside the document to the record (`one`) or to the list of records (`split`), e.g. `item` for `<feed><item>…</item><item>…</item></feed>`. |
| `as_text` | `false` | The document is a `STRING` field instead of `BYTES` (not for the binary formats: MessagePack, spreadsheets, Parquet, Avro, Protobuf). |
| `binary_as` | `bytes` | How the document field is declared: `bytes` (`BYTES`) or `blob` (`BLOB_REF`: a reference to the document in the server's blob store). Decoding reads a blob's bytes first; encoding writes the document into a new blob, typed with the format's media type (`application/json`, `text/csv`, `application/vnd.apache.parquet`, …). Decoding takes `BYTES`, `STRING` or a blob whatever it declares. Not with `as_text`. |
| `keep` | | `{"fields": […]}`: input fields copied to every output unchanged, e.g. an MQTT topic or a request id. |
| `on_error` | `nack` | A document that doesn't parse, a record that doesn't fit its schema or fails `validate`. `nack`: reject the event (the error catch reports it); `drop`: leave that record out (or the event), with a WARN; `emit`: an output with the message in `error_field` and the kept fields (route it with an edge's `when`). |
| `error_field` | `error` | |
| `csv` | | `delimiter` (`,`), `quote` (`"`), `header` (`true`: the first row names the columns, or a header row is written), `columns` (names instead of the header's, or the columns written, in order), `comment`, `trim`, `empty_is_null` (`true`). Without a header and `columns`, columns are `column_1`, `column_2`, …. |
| `xml` | | `attribute_prefix` (`@`), `text_key` (`#text`), `keep_namespaces` (`false`: `g:price` is `price`, `xmlns` attributes go), `root` (encoding: the root element's name, `root`), `declaration` (encoding: `true`). |
| `spreadsheet` | | `sheet` (the sheet read, default the first; or written, default `Sheet1`), `header` (`true`), `columns`, `skip_rows` (rows above the header, within the sheet's used area). |
| `parquet` | | Encoding: `compression` (`snappy`; `none`, `gzip`, `zstd`, `lz4`, `brotli`), `row_group_rows` (100 000). |
| `avro` | | `schema` (the Avro schema, as JSON or its text), `framing` (`container`: an object container file; `datum`: one bare datum; `single_object`: `C3 01`, the schema's fingerprint, the datum; `confluent`: through the registry), `compression` (writing containers: `snappy`; `null`, `deflate`, `zstandard`). |
| `protobuf` | | `proto` (a `.proto` file's text), `message` (`package.Message`; default the main file's first), `framing` (`plain`: one message; `delimited`: each after its varint length; `confluent`: through the registry). |
| `proto_files` | | Uploaded `.proto` files (imported by name; Google's well-known types are built in) and compiled descriptor sets (`.desc`, `.pb`, `.binpb`). |
| `registry` | | `url`, `subject` (e.g. `orders-value`), `version` (`latest` or a number), `auto_register` (`false`), `auth` (`none`, `basic` with `username`, `bearer`), `timeout_ms` (10 000). |
| `registry_secret` | | The registry's password or token (a secret; `CODEC_REGISTRY_SECRET`). |
| `registry_ca` | | An uploaded PEM file of the registry's CA(s); default: the bundled Mozilla roots. |
| `max_records` | 100 000 | Most records (or CSV rows) one event may hold. |

### Shapes

- **Spreadsheets and Parquet** decode to rows, like CSV (`split` for one output per row, else a list in the `output` field). Encoding writes the record's declared fields as the columns, in order (a spreadsheet's `columns` override them).
  - **Spreadsheets:** cells keep their types: whole numbers become integers (a sheet stores every number as a float; a column with a fraction anywhere is `F64`), dates become `DATETIME` (taken as UTC), error cells their text (`#DIV/0!`), empty cells null, and fully empty rows are skipped. A header cell that's empty leaves its column out unless the column holds something (then `column_N`). Written dates are whole seconds; integers beyond 2^53 and nested values are written as text.
  - **Parquet:** any file reads: groups as objects, lists as arrays, maps as objects, dates and timestamps as `DATETIME`, decimals as `F64` (as text beyond 15 digits), times of day as text, JSON columns parsed. Writing makes one optional column per field: `BOOL`, `I32`, `I64` (and `U32`), `U64` (unsigned 64-bit), `F32`, `F64`, `STRING`, `BYTES`, `DATETIME` (microseconds, UTC); arrays, maps, objects and packed arrays become JSON columns.
- **Avro**: records are objects, maps maps, enums their symbols, a `[null, T]` union a nullable T (other unions decode to their value but can't type a field), fixed and bytes `BYTES`, dates and timestamps `DATETIME` (local timestamps taken as UTC), decimals `F64` (text beyond 15 digits), times of day and UUIDs text (`08:30:15.250`), durations `{months, days, millis}`. A record that contains itself can't type a node. Encoding fills fields left out with the schema's defaults (null where the type allows it) and refuses values that don't fit. With a schema of the node's own, container files and registry messages are read *as* it (Avro schema resolution: new fields get their defaults, old ones go).
- **Protobuf**: fields by their `.proto` names; enums their value names; `repeated` arrays; maps maps (keys as text); messages objects. Unset fields with presence (`optional`, messages, oneof members) are null, others their default (`0`, `""`). `google.protobuf.Timestamp` is a `DATETIME`, `Duration` text (`"1.5s"`), the wrappers (`Int32Value`, …) their value; `Struct`, `Value`, `ListValue` and `Any` can't type a field. Encoding refuses fields the message lacks.
- **Schema registry** (`confluent` framings): a message carries its schema's id; the plugin fetches that schema (once per id) and reads the message with it, so producers may move to newer schemas while the node's payloads stay as configured. Writing uses the node's schema, looked up under `registry.subject` (registered there with `auto_register`), or without one the subject's version. A registry that can't be reached (or answers 5xx / 429) refuses the event for a retry, whatever `on_error` says; its other refusals follow `on_error`. A node runs at least two threads, so a registry call (or a blob's read or write) doesn't stall its connection.
- **CSV** decodes to rows. With `records: split` each row is an output; with `one`, the rows are a list in the `output` field (`ARRAY` of `OBJECT`). Encoding takes a row object or a list of them; numbers and booleans are written as text, datetimes as RFC 3339, bytes as base64, nested values as JSON.
- **XML**: the root element is the document (its name isn't kept). An element with only text is that text; otherwise an object with attributes under `@name`, child elements by name (repeated ones as a list) and its text under `#text`. Namespace prefixes are dropped unless `keep_namespaces`. No DTDs: only the predefined entities (`&amp;` …) and character references are expanded, so nothing is fetched or expanded beyond the document. Nesting is limited to 32 levels.
- **YAML**: 1.2; keys become text; tags are ignored (`!!binary` text is base64, which becomes bytes where `BYTES` is declared).
- **MessagePack**: its timestamp extension is a `DATETIME`; other extensions are refused.
- **JSON**: as edge mappings decode it: bytes as base64, datetimes as RFC 3339.
- **Blobs** (`binary_as: blob`): large documents (a spreadsheet, a Parquet file) travel by reference and are read only here. A blob the server can't read or write for now (its connection dropped) refuses the event for a retry, whatever `on_error` says; one it can't read at all (gone) follows `on_error`. Blob references inside records, and in `keep` fields, pass as they are.

Fields a record has but the schema doesn't declare are dropped; declared fields it lacks are null.

## Several events at once

A node works on one event at a time. With `runtime.threads` set to more (the node's *Threads* setting), it works on that many at once, and its outputs still come in the order of the events. It pays off once an event takes about 0.1 ms of computing or more (large documents), or waits for a schema registry. Cheaper events are handled faster one at a time, by up to a third. Leave cores free for the workflows next to it.

## Example

An MQTT source delivers CSV batches; each row should be an event, with the topic:

```json
{
  "format": "csv",
  "records": "split",
  "input": "payload",
  "keep": { "fields": [{ "key": "topic", "type": "STRING" }] },
  "sample": "readings.csv",
  "on_error": "emit"
}
```

## Limits

Avro and Protobuf registry schemas with references work for reading; writing through the registry sends the node's main `.proto` file without references, so a schema importing other files must already be registered (it's then looked up). Registry mTLS isn't supported yet. The cargo features `spreadsheet`, `parquet`, `avro`, `protobuf` and `registry` (all on by default) can be left out of a build; that build then refuses those formats.

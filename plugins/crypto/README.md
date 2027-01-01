# Crypto

A transform that runs **steps** on payload fields: hashes and checksums, HMAC signatures (signing, and verifying webhooks), authenticated encryption, compression, and the text encodings of bytes (hex, base64). Steps run in order; each sees the payload as the steps before it left it, so one node can, for example, verify a signature, decompress the body and hash it.

Only modern algorithms: SHA-2, HMAC-SHA-2, AES-256-GCM and ChaCha20-Poly1305 (from `aws-lc-rs`). There's no MD5, SHA-1 or AES-CBC.

The node's payload schemas come from its **configurator**: `in_schema` (default: one BYTES field, `data`) plus each step's output field. Every step's input is checked against the payload at that step when the node is saved.

## Settings

| Setting | Default | |
|---|---|---|
| `steps` | (required) | The operations, in order (at most 32). |
| `in_schema` | `data` (BYTES; a BLOB_REF with `binary_as: blob`) | The input payload's fields, `{"fields": […]}`. |
| `keys` | | **Secret.** Keys by id: text (its UTF-8 bytes, e.g. a webhook secret), `{"base64": "…"}` or `{"hex": "…"}`. Encryption keys are 32 bytes. |
| `on_error` | `nack` | A step that fails (input that isn't base64, isn't compressed, can't be decrypted, …). `nack`: refuse the event (the error catch reports it); `drop`: leave it out, with a WARN; `emit`: the input without the fields the steps write, with the message in `error_field`. |
| `error_field` | `error` | |
| `max_output_bytes` | 16 MiB | Most bytes a decompressed or decrypted value may have: a guard against compression bombs. |
| `binary_as` | `bytes` | How the steps' byte results are declared and made: `bytes` (BYTES fields) or `blob` (BLOB_REF fields: references to the bytes in the server's blob store). Text and number encodings stay STRING / U32 / U64. See [Blobs](#blobs). |

### Steps

Every step has an `op`, an `input` and an `output`:

- `input`: a field, as a dot path (`body`, `headers["x-signature"]`), or `.` for the whole payload as JSON text. BYTES are used as they are, STRING as UTF-8, a BLOB_REF's bytes are read from the blob store, any other value as its JSON text. A missing or null input writes null.
- `output`: the top-level field written: added, or replaced in place. Default: the input field (when it's a top-level field).
- `encoding`: how the result is written: `bytes` (a BYTES field), `hex`, `base64` or `base64url` (unpadded; a STRING field). For `decrypt`, `decompress` and `decode`, it says how the input is written instead. Text is read with or without padding, in either case, with surrounding spaces ignored.

| `op` | Settings | |
|---|---|---|
| `hash` | `algorithm` (`sha256`; `sha384`, `sha512`, `sha512_256`, `crc32`, `xxh64`, `xxh3_64`), `encoding` (`hex`; `number` writes the checksums as U32 / U64) | A digest. CRC-32 and xxHash are checksums for change detection and partitioning, not secure hashes. |
| `hmac` | `key`, `algorithm` (`sha256`; `sha384`, `sha512`), `encoding` (`hex`), `prefix`, `message`, `output` (`signature`) | Signs the input, or a `message` of parts (see below). `prefix` is written before the signature (`sha256=`). |
| `verify` | `signature`, `keys`, `algorithm`, `encoding` (`hex`), `prefix`, `message`, `on_invalid` (`drop`), `output` | Checks the signature in the `signature` field against the input (or `message`) with each of `keys` (default: every key), in constant time. With a `prefix`, a signature must start with it. `on_invalid`: `drop` the event (a WARN), `nack` it, or `flag`: let it go on with `false` in `output` (default `valid`; `true` when it matched). |
| `encrypt` | `key`, `algorithm` (`aes_256_gcm`; `chacha20_poly1305`), `aad`, `encoding` (`bytes`) | Writes a random 12-byte nonce, the ciphertext and the 16-byte tag. `aad` (parts) is authenticated with it but not encrypted, e.g. an event id: decrypting needs the same. |
| `decrypt` | `keys`, `algorithm`, `aad`, `encoding` (`bytes`), `as_text` | Opens what `encrypt` wrote, trying `keys` in order (default: every 32-byte key), so a key can be rotated by adding the new one. `as_text`: the result is UTF-8 text (STRING). |
| `compress` | `algorithm` (`gzip`; `deflate`, `zlib`, `zstd`, `brotli`, `lz4`, `snappy`), `level`, `encoding` (`bytes`) | `deflate` is raw DEFLATE, `zlib` DEFLATE in its zlib wrapper, `lz4` the LZ4 frame format (as the `lz4` tool writes it), `snappy` Snappy's raw block format (as Kafka and Prometheus use it). Levels: 0–9 for the DEFLATE ones (6), 1–22 for zstd (3), 0–11 for brotli (5). |
| `decompress` | `algorithm`, `encoding` (`bytes`), `as_text` | Up to `max_output_bytes`. gzip reads several members in a row. |
| `encode` | `encoding` (`base64`; `hex`, `base64url`) | Bytes as text. |
| `decode` | `encoding` (`base64`), `as_text` | Text back into bytes. |

**Parts** (`message`, `aad`): a list of `{"field": "…"}` (a dot path, or `.`) and `{"text": "…"}`, joined into one byte string. A missing field fails the step: a signed message must be whole.

## Several events at once

A node works on one event at a time. With `runtime.threads` set to more (the node's *Threads* setting), it works on that many at once, and its outputs still come in the order of the events. It pays off once an event takes about 0.1 ms of computing or more: on an Apple M2, four at once compressed 4 KB texts with gzip 2 times as fast, and 128 KB ones 3.7 times. Cheaper events are handled faster one at a time, by up to a third. Leave cores free for the workflows next to it.

## Blobs

Any step's input (and a `message`'s, `aad`'s or `signature`'s field) may be a BLOB_REF: its bytes are read from the server's blob store when a step reads it, once per event however many steps read it. With `binary_as: blob`, every byte result (a hash or signature with `encoding: bytes`, a ciphertext, compressed data, what `decrypt`, `decompress` and `decode` give without `as_text`) is declared BLOB_REF, and so is the default input field `data`. The steps keep their results as bytes while they run, so a later step reads an earlier one's without a round trip; each BLOB_REF output field becomes a new blob when the event is done, typed by what made it (`application/gzip`, `application/zstd`, …, else `application/octet-stream`). A field declared BLOB_REF that arrives as bytes (an unmapped edge from a producer of bytes) is taken, and sent on as a new blob.

The whole payload (`input: "."`) is read as its JSON text, in which a blob is its reference (`{"blob": {"id": …, "size": …}}`), not its bytes.

A blob the server can't read or write for now (the connection to it dropped) refuses the event for a retry whatever `on_error` says; one that can't be read at all (gone) is a failure `on_error` handles.

## Examples

A GitHub webhook through the HTTP source: refuse anything not signed with the secret.

```json
{
  "in_schema": { "fields": [
    { "key": "body", "type": "BYTES" },
    { "key": "headers", "type": "MAP", "nested_type_definition": { "type": "STRING" } }
  ] },
  "steps": [
    { "op": "verify", "input": "body", "signature": "headers[\"x-hub-signature-256\"]",
      "prefix": "sha256=", "on_invalid": "nack" }
  ],
  "keys": { "github": "the webhook's secret" }
}
```

Slack signs `v0:<timestamp>:<body>` and sends `v0=<hex>`:

```json
{ "op": "verify", "message": [
    { "text": "v0:" }, { "field": "headers[\"x-slack-request-timestamp\"]" }, { "text": ":" }, { "field": "body" } ],
  "signature": "headers[\"x-slack-signature\"]", "prefix": "v0=" }
```

Stripe sends `t=<time>,v1=<hex>` in one header; split it into two fields with an edge mapping (a Lua rule) first, then sign `<t>.<body>` the same way. Checking that the timestamp is recent (against replays) is also for a mapping's `when` or a Lua filter.

Compress and encrypt a reading before it leaves the site, bound to its id:

```json
"steps": [
  { "op": "compress", "input": "data", "algorithm": "zstd" },
  { "op": "encrypt", "input": "data", "key": "site-1", "aad": [{ "field": "id" }], "encoding": "base64" }
],
"keys": { "site-1": { "base64": "…32 bytes in base64…" } }
```

## Limits

- Keys are node settings (secrets: never shown by the API, left out of scene exports unless asked for). There's no key store or KMS yet, and no asymmetric signatures (Ed25519, ECDSA, RSA) or JWTs.
- The encrypted layout is this plugin's own (nonce, ciphertext, tag); other tools reading it need to split it the same way.

# flwrs serial source

A flwrs source plugin that reads a serial port (RS-232, RS-485 adapters,
USB serial, a board's UART), cuts the byte stream into messages, and sends
each one as an event. With no packet schema, messages are sent as bytes, and
downstream decides what they mean. With one, they're decoded into typed
fields, and a device that sends several kinds of message can have one message
type per kind.

It comes in two flavours:

- **`serial-source`** (the package, `cargo trellis package plugins/serial_source`):
  a local plugin. The server runs it next to the port, and its configurator
  sets the node's out schema from the packet schema.
- **`serial-source-remote`** (`--flavor remote`): a remote plugin definition
  for a port on another machine. The plugin runs there and connects to this
  server's hub (see *Running it on another machine*).

## Settings

| Setting | Default | |
|---|---|---|
| `device` | (required) | The port: `/dev/ttyUSB0`, `/dev/ttyS1`, `/dev/cu.usbserial-…`, `COM3`. The node claims it, so two local nodes can't open one port. |
| `baud` | 9600 | Speed, in bits per second: any the system and the port's driver take, standard or not (250 000 for DMX, 4 000 000). Linux, Android, Windows, macOS and the BSDs pass any speed to the driver; illumos takes the speeds it has constants for. A speed the driver can't do fails when the port opens (logged, then retried like any failure), and one it rounds is logged as a warning. |
| `data_bits`, `parity`, `stop_bits` | 8, `none`, 1 | The line's character format (8N1). |
| `flow_control` | `none` | `hardware` (RTS/CTS) or `software` (XON/XOFF). |
| `packet` | none | The packet schema (below). |
| `decode`, `filter` | none | Lua scripts (below; builds with Lua). |
| `include_raw` | false | Decoded events also carry the message's bytes in `raw`. |
| `on_decode_error` | `raw` | What happens to a message the schema doesn't fit: `raw` sends it with `raw` and `decode_error` (its fields null); `drop` counts it and logs a summary once a minute; `error` logs each one as an error. |
| `min_interval_ms` | 0 | At most one event per message type in this long. |
| `only_changes` | false | Only messages whose values changed since their type's last event. |
| `max_buffered` | 1000 | Events kept while the hub is slower than the port; after that, the oldest are dropped. |
| `out_schema` | (derived) | Set by the configurator. |

The port is opened in raw mode, so no byte is changed or swallowed (a
terminal's line discipline would eat `04` as end-of-file, for example). If the
port can't be opened, or goes away (a USB adapter is unplugged), the plugin
logs why and tries again, after 1 s at first and then up to every 30 s. It
stays connected to the hub meanwhile. Bytes that arrive before the port is
opened are discarded.

## The packet schema

The packet schema describes the device's protocol: how messages are cut out
of the stream (`framing`: quiet gaps, lines, binary with a sync, a length
and a checksum, or start and end bytes), and what they hold (`fields`, or
several `messages` types picked by their constant fields). Its full
reference, shared with the serial sink and transform, is
[`docs/serial-packet-schema.md`](https://github.com/hyarthi/flwrs/blob/main/docs/serial-packet-schema.md).

```json
{
  "framing": { "type": "binary", "sync": "5A 5A",
               "length": { "at": 1, "type": "u1", "extra": 1 },
               "checksum": { "algorithm": "sum8" } },
  "fields": [
    { "name": "kind", "type": "u1", "const": 69, "emit": false },
    { "name": "length", "type": "u1", "emit": false },
    { "name": "object_c", "type": "u2be", "scale": 0.01 },
    { "name": "ambient_c", "type": "u2be", "scale": 0.01 }
  ]
}
```

This is a GY-906-type infrared thermometer module, one of the
[device examples](https://github.com/hyarthi/flwrs/tree/main/docs/serial-examples).
The editor starts an empty packet schema from `templates/packet.json`, a
generic device that sends text lines, with two message types. A message the device
sends is corrupt when its length, checksum or end bytes are wrong: the
plugin drops a byte and looks for the next start, and logs a summary of what
it dropped at most once a minute.

The source writes no commands (that's the serial sink's and transform's
job), but `init` (hex) is written each time the port opens, and `poll`
writes `data` every `every_ms`, for devices that only answer requests.

### Scripts

In builds with Lua (the `lua` cargo feature, on by default), two settings
hold Lua for what the schema can't say:

- `decode(bytes, body, state)` decodes a message instead of the schema's
  fields, returning a table of the fields the schema declares (or `nil` to
  drop the message).
- `filter(event, state)` decides whether an event is sent: return true to
  send it. It cuts unwanted messages before they reach the graph.

`state` is a table that lasts as long as the plugin. Both are described in
the [reference](https://github.com/hyarthi/flwrs/blob/main/docs/serial-packet-schema.md#scripts).

## Events

| Field | |
|---|---|
| `receive_time` | When the message's last byte was read. |
| `data` | The message's bytes, without a packet schema or with framing only. With `lines` framing, this is `text` instead. |
| the fields | Single-message schemas. |
| `message` + an object per type | Message types. |
| `raw` | The message's bytes: always with `include_raw`; with `on_decode_error = raw` alone, only for a message that didn't decode (null otherwise). |
| `decode_error` | With `on_decode_error = raw`: why a message didn't decode. |

The out schema follows from the packet schema, the decode script (which makes
the schema's fields value types), `include_raw` and `on_decode_error`. On the server, the configurator derives it whenever the
settings are saved. To see it elsewhere:

```sh
flwrs-serial-source out-schema --packet packet.json [--decode decode.lua] [--include-raw] [--on-decode-error drop]
```

## Running it on another machine

The plugin is the same program in both flavours. For a remote node:

1. Register the definition on the server: package it with
   `cargo trellis package plugins/serial_source --flavor remote` (→
   `target/plugins/serial-source-remote-<version>.zip`), then upload it.
2. Build the plugin for the machine with the port. Use `--features tls` if it
   reaches the hub over `[hub.tls]`. A statically linked build
   (`--target aarch64-unknown-linux-musl`, say) runs on Linux boards and
   Android alike.
3. Create a node of the remote plugin. Give it the port's settings and, as its
   out schema, what `out-schema` prints for them: the hub accepts the plugin
   only when the two match.
4. Start the plugin there, with the node's instance id and the hub's address:
   `flwrs-serial-source --id <remote_id> --host <hub> --port <port>
   --device /dev/ttyS1 --packet packet.json`. Pass the token in
   `FLWRS_TOKEN`.

## Footprint

One thread reads the port (and runs the scripts) and one async task sends
the events. At 9600 baud
a port carries at most about 960 bytes per second, so the plugin's CPU use
is negligible. Its memory is the binary plus `max_buffered` events.

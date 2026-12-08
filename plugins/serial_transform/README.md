# flwrs serial transform

A flwrs transform plugin that talks to a device on a serial port both ways.
Each event is a command, written to the device, and the device's replies to
it are the outputs, decoded like the serial source decodes messages.
Messages the device sends without being asked (alarms, status changes, a
ringing modem) become events of their own.

It's a generic fallback for devices with a protocol of their own that you
ask things of: instruments that answer queries, controllers that report a
position, modems, readers. The protocol is described once in a **packet
schema**, shared with the serial source and sink. Without one, an event
carries the bytes or text to write, and nothing is waited for.

It comes in two flavours:

- **`serial-transform`** (the package,
  `cargo trellis package plugins/serial_transform`): a local plugin. The
  server runs it next to the port, and its configurator sets the node's in
  and out schemas from the packet schema.
- **`serial-transform-remote`** (`--flavor remote`): a remote plugin
  definition for a port on another machine. The plugin runs there and
  connects to this server's hub (see *Running it on another machine*).

## Settings

| Setting | Default | |
|---|---|---|
| `device` | (required) | The port: `/dev/ttyUSB0`, `/dev/ttyS1`, `/dev/cu.usbserial-…`, `COM3`. The node claims it, so two local nodes can't open one port. |
| `baud` | 9600 | Speed, in bits per second: any the system and the port's driver take, standard or not (250 000 for DMX, 4 000 000). Linux, Android, Windows, macOS and the BSDs pass any speed to the driver; illumos takes the speeds it has constants for. A speed the driver can't do fails when the port opens (logged, then retried like any failure), and one it rounds is logged as a warning. |
| `data_bits`, `parity`, `stop_bits` | 8, `none`, 1 | The line's character format (8N1). |
| `flow_control` | `none` | `hardware` (RTS/CTS) or `software` (XON/XOFF). |
| `packet` | none | The packet schema (below). |
| `decode`, `filter`, `encode` | none | Lua scripts (below; builds with Lua). |
| `include_raw` | false | Decoded events also carry the message's bytes in `raw`. |
| `on_decode_error` | `raw` | A message the schema doesn't fit: `raw` sends it with `raw` and `decode_error`; `drop` counts it and logs a summary once a minute; `error` logs each one as an error. For unsolicited messages; a reply that doesn't decode is still an output, with `decode_error`. |
| `min_interval_ms`, `only_changes` | 0, false | Unsolicited messages: at most one event per message type in this long, and only when its values changed. |
| `max_buffered` | 1000 | Unsolicited events kept while the hub is slower than the port; after that, the oldest are dropped. |
| `retry_on_restart` | false | Write a command again when the hub delivers it again after a restart or a lost connection (as for the serial sink). |
| `in_schema`, `out_schema` | (derived) | Set by the configurator. |

If the port can't be opened, or goes away, the plugin logs why and tries
again, after 1 s at first and then up to every 30 s. It stays connected to
the hub meanwhile, and refuses commands as retryable until the port is back.

## The packet schema

Its full reference is
[`docs/serial-packet-schema.md`](https://github.com/hyarthi/flwrs/blob/main/docs/serial-packet-schema.md):
framing, the fields or message types of what the device sends, the commands
and how they're written, and the reply rules (`expect`, `interim`, `error`,
`match`, `timeout_ms`, `retries`, `echo`, `min_gap_ms`). The serial sink's
README has a worked example.

The editor starts an empty packet schema from `templates/packet.json`, the
same generic text device as the serial sink's. A `read` command's outputs
are its `value` line and the `OK`. The
[device examples](https://github.com/hyarthi/flwrs/tree/main/docs/serial-examples)
include a GY-906-type thermometer: its one command turns on continuous
output, the reply is the first reading, and the readings after it are
unsolicited events.

### Scripts

In builds with Lua (the `lua` cargo feature, on by default): `decode` decodes
the device's messages, `filter` decides which unsolicited events are sent
(it cuts unwanted messages before they reach the graph), and `encode` writes
a command's body. They're described in the
[reference](https://github.com/hyarthi/flwrs/blob/main/docs/serial-packet-schema.md#scripts).

## Events

**In:** without command types, `data` (bytes) or `text`, the command's body.
With them, `command` (the type's name) and one object per type with its
fields, as for the serial sink.

**Out:** one event per message of the reply, in order: the `interim` ones,
then the one that ended it. A command that waits for no reply has no
outputs. Each event is shaped like the serial source's, plus `reply_to`:

| Field | |
|---|---|
| `receive_time` | When the message's last byte was read. |
| `reply_to` | The command type it replies to (`raw` for a command without types); null for an unsolicited message. |
| `data` / `text` | The message, without a packet schema or with framing only. |
| the fields, or `message` + an object per type | As decoded. |
| `raw`, `decode_error` | The message's bytes: always with `include_raw`; with `on_decode_error = raw` alone, only for a message that didn't decode, with the reason in `decode_error` (both null otherwise). |

Replies continue the command's trace. Unsolicited messages start new ones.

The schemas follow from the packet schema, the scripts, `include_raw` and
`on_decode_error`. On the server, the configurator derives them whenever the
settings are saved. To see them elsewhere:

```sh
flwrs-serial-transform in-schema --packet packet.json [--encode encode.lua]
flwrs-serial-transform out-schema --packet packet.json [--decode decode.lua] [--include-raw]
```

## Delivery

As for the serial sink: commands run one at a time, in order. An event is
acknowledged (after its outputs are sent) once the reply ends. It's refused
as retryable when the port isn't open, and refused for a command that
doesn't encode or an `error` reply. A timeout is retryable only with
`retry_on_restart`. A command the hub delivers again after a restart, a lost
connection or a timeout may already have reached the device. Unless
`retry_on_restart` is on (node-wide or for its command type), it's
acknowledged without being written again, with no outputs and a warning. The
plugin never guarantees that a command reached the device.

## Running it on another machine

The plugin is the same program in both flavours. For a remote node:

1. Register the definition on the server: package it with
   `cargo trellis package plugins/serial_transform --flavor remote` (→
   `target/plugins/serial-transform-remote-<version>.zip`), then upload it.
2. Build the plugin for the machine with the port. Use `--features tls` if it
   reaches the hub over `[hub.tls]`.
3. Create a node of the remote plugin. Give it the port's settings and, as its
   in and out schemas, what `in-schema` and `out-schema` print for them: the
   hub accepts the plugin only when they match.
4. Start the plugin there, with the node's instance id and the hub's address:
   `flwrs-serial-transform --id <remote_id> --host <hub> --port <port>
   --device /dev/ttyS1 --packet packet.json`. Pass the token in
   `FLWRS_TOKEN`.

## Footprint

One thread reads the port (and runs the decode and filter scripts). A
command's exchange blocks the thread that runs it, so the plugin runs on at
least two threads, whatever `threads` says. A serial port carries little
(about 960 bytes per second at 9600 baud), so CPU use is negligible, and
memory is the binary plus `max_buffered` events.

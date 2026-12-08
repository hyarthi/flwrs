# flwrs serial sink

A flwrs sink plugin that drives a device on a serial port (RS-232, RS-485
adapters, USB serial, a board's UART): each event is a command, written to
the device, and the event is acknowledged once the device's reply arrives
(or as soon as it's written, for commands with no reply).

It's a generic fallback for devices with a protocol of their own: relay
boards, displays, motor and servo controllers, lab instruments, projectors,
modems. You describe the protocol once in a **packet schema**:

- how commands are framed and what fields they have, binary or text;
- what the device's replies look like;
- which reply ends a command, and which one means the device refused it.

Without a packet schema, an event carries the bytes or text to write, and
nothing is waited for.

It comes in two flavours:

- **`serial-sink`** (the package, `cargo trellis package plugins/serial_sink`):
  a local plugin. The server runs it next to the port, and its configurator
  sets the node's in schema from the packet schema.
- **`serial-sink-remote`** (`--flavor remote`): a remote plugin definition for
  a port on another machine. The plugin runs there and connects to this
  server's hub (see *Running it on another machine*).

To read what a device says without being asked, use the serial source. To
send commands and get their replies back as events, use the serial
transform.

## Settings

| Setting | Default | |
|---|---|---|
| `device` | (required) | The port: `/dev/ttyUSB0`, `/dev/ttyS1`, `/dev/cu.usbserial-…`, `COM3`. The node claims it, so two local nodes can't open one port. |
| `baud` | 9600 | Speed, in bits per second: any the system and the port's driver take, standard or not (250 000 for DMX, 4 000 000). Linux, Android, Windows, macOS and the BSDs pass any speed to the driver; illumos takes the speeds it has constants for. A speed the driver can't do fails when the port opens (logged, then retried like any failure), and one it rounds is logged as a warning. |
| `data_bits`, `parity`, `stop_bits` | 8, `none`, 1 | The line's character format (8N1). |
| `flow_control` | `none` | `hardware` (RTS/CTS) or `software` (XON/XOFF). |
| `packet` | none | The packet schema (below). |
| `decode`, `encode` | none | Lua scripts (below; builds with Lua). |
| `retry_on_restart` | false | Write a command again when the hub delivers it again after a restart or a lost connection (below). |
| `in_schema` | (derived) | Set by the configurator. |

The port is opened in raw mode, so no byte is changed or swallowed. If the
port can't be opened, or goes away (a USB adapter is unplugged), the plugin
logs why and tries again, after 1 s at first and then up to every 30 s. It
stays connected to the hub meanwhile, and refuses commands as retryable
until the port is back.

## The packet schema

Its full reference, shared with the serial source and transform, is
[`docs/serial-packet-schema.md`](https://github.com/hyarthi/flwrs/blob/main/docs/serial-packet-schema.md).
In short:

- `framing` describes the device's messages, and `command_framing` the
  commands, when they're framed differently: quiet gaps, lines, binary (a
  sync, a size or length field, a checksum, end bytes), or start and end
  bytes.
- `commands`: each command type has fields, written as binary fields (with
  `const`, `default`, `scale`, `enum`, bit masks, 7-bit `septets`, and the
  length filled in), or as text through a `format` (`"PWR {state}"`,
  `"LVL {value:.1f}"`).
- `fields` or `messages` describe the replies, and `reply` says which one
  ends a command (`expect`), which ones may come first (`interim`), which
  ones mean a refusal (`error`), which fields must match the command's
  (`match`), and how long to wait (`timeout_ms`, with `retries`). Each
  command can have its own `reply`.
- `echo` for devices that echo what they're sent, and `min_gap_ms` for
  devices that need a pause between commands.

```json
{
  "framing": { "type": "lines", "delimiter": "\r" },
  "messages": [
    { "name": "ok", "pattern": "^OK$" },
    { "name": "error", "pattern": "^ERR (?<code>[0-9]+)$",
      "fields": [{ "name": "code", "type": "int" }] }
  ],
  "commands": [
    { "name": "power", "format": "PWR {state}",
      "fields": [{ "name": "state", "type": "str", "default": "ON" }] },
    { "name": "input", "format": "INP {n:02}",
      "fields": [{ "name": "n", "type": "uint" }],
      "retry_on_restart": true }
  ],
  "reply": { "expect": ["ok"], "error": ["error"], "timeout_ms": 2000 }
}
```

The editor starts an empty packet schema from `templates/packet.json`
(shared with the serial transform): a generic device with text commands, an
`OK` / `ERR <code>` reply, a query answered by a value line, and one command
(`step`) that isn't written again on a redelivery. The
[device examples](https://github.com/hyarthi/flwrs/tree/main/docs/serial-examples)
include a binary one, a GY-906-type thermometer.

### Scripts

In builds with Lua (the `lua` cargo feature, on by default):

- `encode(command, values, state)` writes a command's body instead of the
  schema, for protocols with escaping or computed fields. It returns the
  bytes as a string, and the command framing goes around them.
- `decode(bytes, body, state)` decodes the device's messages instead of the
  schema, so the replies can be told apart.

`state` is a table that lasts as long as the plugin, such as a sequence
counter. Both scripts are described in the
[reference](https://github.com/hyarthi/flwrs/blob/main/docs/serial-packet-schema.md#scripts).

## Events

Without command types, an event has `data` (bytes) or `text`: the command's
body, which the plugin frames and writes. With command types, it has
`command` (the type's name) and one object per type, holding its fields:

```json
{ "command": "input", "input": { "n": 3 } }
```

The in schema follows from the packet schema (and the encode script). On the
server, the configurator derives it whenever the settings are saved. To see
it elsewhere:

```sh
flwrs-serial-sink in-schema --packet packet.json [--encode encode.lua]
```

## Delivery

Commands are written one at a time, in the order the hub sends them, each
after the previous one's exchange ended. An event is:

- **acknowledged** once its exchange ends: the expected reply came, or the
  command was written and waits for no reply;
- **refused as retryable** when nothing was written because the port isn't
  open. The hub delivers it again later;
- **refused** when it doesn't fit the packet schema, or the device answered
  with an `error` reply;
- **refused** when no reply came in time (after the `retries`). It's
  retryable only with `retry_on_restart`, since the device may have acted on
  it.

The plugin doesn't guarantee that a command reached the device, and can't:
a device may act on a command and lose its reply, or the plugin may stop
between writing a command and hearing back. So when the hub delivers an
event again for any reason other than a port that wasn't open (the plugin
restarted, its connection dropped, an earlier attempt timed out), the
command may already have run. With `retry_on_restart` off (the default), the
plugin acknowledges such an event without writing it, and logs a warning.
With it on, the command is written again. Turn it on for commands that do no
harm when they run twice ("set the input to 3", a query), node-wide or per
command type. Leave it off for commands that do ("move 10 steps",
"dispense").

Messages from the device that aren't a reply to the command being run are
dropped, and a summary is logged once a minute. The serial transform sends
them as events.

## Running it on another machine

The plugin is the same program in both flavours. For a remote node:

1. Register the definition on the server: package it with
   `cargo trellis package plugins/serial_sink --flavor remote` (→
   `target/plugins/serial-sink-remote-<version>.zip`), then upload it.
2. Build the plugin for the machine with the port. Use `--features tls` if it
   reaches the hub over `[hub.tls]`.
3. Create a node of the remote plugin. Give it the port's settings and, as its
   in schema, what `in-schema` prints for them: the hub accepts the plugin
   only when the two match.
4. Start the plugin there, with the node's instance id and the hub's address:
   `flwrs-serial-sink --id <remote_id> --host <hub> --port <port>
   --device /dev/ttyS1 --packet packet.json`. Pass the token in
   `FLWRS_TOKEN`.

## Footprint

One thread reads the port (and runs the decode script), and each command's
exchange runs on a blocking thread while the runtime handles the hub. A
serial port carries little (about 960 bytes per second at 9600 baud), so
CPU use is negligible, and memory is the binary plus the hub's window of
events.

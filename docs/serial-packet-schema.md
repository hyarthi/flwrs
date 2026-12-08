# The serial packet schema

The serial source, sink and transform (`plugins/serial_source`,
`plugins/serial_sink`, `plugins/serial_transform`) talk to devices that have
their own protocol on a serial port. The **packet schema** (the `packet`
setting, a JSON object) describes that protocol:

- how messages are cut out of the byte stream (**framing**),
- what a message holds (**fields**, or several **message types**),
- the **commands** the device takes and how they're written,
- what a command's **reply** is.

Each plugin uses the parts it needs. The source reads messages, the sink
writes commands and waits for their replies, and the transform does both.
Where the schema can't say something, a Lua script can stand in for it (see
*Scripts*). With no packet schema at all, messages end at quiet gaps and are
sent as bytes, and commands are written as they come.

The plugins' settings editor checks a packet schema against its JSON Schema
as you type, and the plugin's configurator reports every problem when the
node is saved.

## An example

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
  ],
  "command_framing": { "type": "binary", "sync": "A5", "size": 3,
                       "checksum": { "algorithm": "sum8" } },
  "commands": [
    { "name": "continuous_output",
      "fields": [{ "name": "op", "type": "u1", "const": 69 }],
      "reply": { "timeout_ms": 1500 } }
  ]
}
```

This is a GY-906-type infrared thermometer module: readings start with
`5A 5A`, and commands start with `A5` and end with an 8-bit sum. The command
writes `A5 45 EA`, which turns on continuous output. Its reply is the first
reading that follows.

[`serial-examples/`](serial-examples/) has whole packet schemas for devices,
ready to paste into the `packet` setting: `gy906.json` (this thermometer's
readings, for the serial source) and `gy906-commands.json` (the same with its
command, for the sink and the transform). Commands that change such a
module's baud rate or save its settings are left out on purpose: a wrong one
can make it unreachable. The plugins' editors start an empty packet schema
from a generic template instead: a device of text lines.

## Framing: where a message ends

`framing` describes the device's messages. `command_framing` describes the
commands written to it, when they're framed differently (as on the
thermometer above). Without it, commands use `framing`.

- **`idle`** (the default): a message ends when the line has been quiet for
  `gap_ms` (20). This suits devices that send a burst at a time. `max_size`
  (4096) cuts a longer burst. A command is written as it is.
- **`lines`**: a message ends at `delimiter` (`"\n"`). `strip_cr` (true)
  removes a trailing `\r`, `skip_empty` (true) drops empty lines, and a line
  longer than `max_size` is dropped. A command gets the delimiter added, and
  a command whose text contains the delimiter is refused.
- **`binary`**: messages have a start and a size.
  - `sync`: the bytes each message starts with, in hex (`"5A 5A"`, `"5a5a"`,
    `"0x5A,0x5A"`).
  - The size is either a fixed `size` (the whole message) or a `length`
    field. A `length` field has an offset `at` (after the sync bytes) and a
    `type` (`u1`, `u2le`, `u2be`, `u4le`, `u4be`). `counts` says what it
    counts: `rest`, the bytes after it (the default), or `message`, the
    whole message. `extra` is added to it, for a length that leaves out the
    checksum, say.
  - `checksum`: the `algorithm`, at the end of the message (before `end`).
    The algorithms are `sum8`, `twos8`, `xor8`, `crc8`, `crc8_maxim`,
    `crc16_modbus`, `crc16_ccitt`, `crc16_xmodem` and `crc32`. By default the
    sum includes the sync bytes (`include_sync`). `endian` gives the byte
    order of a 16- or 32-bit checksum.
  - `end`: bytes every message ends with, checked after the size.
  - A message that stops part-way is dropped after `frame_timeout_ms` (1000).
- **`delimited`**: a message runs from `start` (optional) to `end`, both in
  hex. It's for devices whose messages vary in length and have no length
  field, such as a display that ends each command with `FF FF FF`. A
  `checksum` sits just before `end`. `max_size` and `frame_timeout_ms` work
  as for `binary`.

A binary or delimited message with a length out of range, a bad checksum or a
wrong end is corrupt. The plugin drops one byte and looks for the next start,
so it finds its place again after noise or a lost byte. Dropped bytes are
counted, and a summary is logged at most once a minute.

When writing a command, the framing goes around its **body**: the sync or
start bytes before it, and the checksum and end bytes after it. A `length`
field is filled in (see `auto` below).

## Fields: what a message holds

Binary fields are read from the message's **body**, after the sync or start
bytes and before the checksum. They're read one after the other, unless
`at` gives a field's offset in the body.

| `type` | Value |
|---|---|
| `u1`, `u2le`/`u2be`, `u4le`/`u4be` | U32 |
| `u8le`/`u8be` | U64 |
| `s1` … `s4be` | I32 (`s8…`: I64) |
| `f4le`/`f4be`, `f8le`/`f8be` | F32, F64 |
| `bytes` | BYTES (`size`: a number, `"rest"`, or an earlier integer field's name) |
| `str` | STRING (sized like `bytes`; NULs and spaces trimmed unless `trim: false`) |
| `skip` | none (bytes passed over) |

- `mask` and `shift` take bits out of an integer.
- `septets`: each byte holds 7 bits, as in MIDI and some servo controllers.
  A `u2le` with `septets` is a 14-bit value in two bytes, low 7 bits first.
- `scale` and `add` turn an integer into a measurement (F64):
  `value × scale + add`.
- `enum` maps values to names (STRING). A value it doesn't list is given as
  its number, as text.
- `const` is the value a field must have, and `emit: false` leaves a field
  out of the event.

Lines are decoded by a `pattern`: a regular expression whose named groups
are the fields. The field types for lines are `str`, `int` (I64), `uint`
(U64), `float` (F64) and `bool` (`true` / `1` / `yes` / `on`, and their
opposites). `group` names the field's group when it differs from the
field's name. A group that didn't take part in the match is null.

## Message types

A device that sends several kinds of message gets `messages` in place of
`fields`. Each message type has a `name`, `fields`, and for lines a
`pattern`. A message is of the first type whose constant fields (and
pattern) fit. A type with no constants matches anything, so it can only be
the last one.

An event of a message has `message` (the type's name) and one object per
type, named after the type and holding its fields. The objects of the other
types are null.

## Commands

Without `commands`, a command event carries the command's body as `data`
(bytes) or `text`, and the plugin frames it and writes it. This is enough for
a device you'd drive from a terminal.

With `commands`, each command type has a `name` and `fields`, and the event
has `command` (the type's name) and one object per type with its fields:

```json
{ "command": "set_speed", "set_speed": { "rpm": 1200 } }
```

**Binary commands.** Fields are written into the body the way messages' fields
are read: one after the other, or at `at`, with the same types, `mask`/`shift`
(several fields can share a byte), `septets`, `scale`/`add` (the value is
turned back: `(value − add) / scale`, rounded) and `enum` (a name is turned
back into its number). On top of those:

- `const`: written as it is; the event doesn't carry the field.
- `default`: the value when the event leaves the field out.
- `auto: "length"`: the framing's length field, filled in. Put it where the
  framing's `length` sits (`at`).
- A field that gives a later `bytes` or `str` field's `size` is filled in
  when the event leaves it out.

**Text commands** have a `format`: the text, with `{field}` placeholders. A
placeholder may carry a spec, `{field:[<>][0][width][.precision][type]}`:
`<` or `>` aligns, `0` pads numbers with zeros, `width` and `.precision` are
as in C's `printf`, and the type is `d` (decimal), `x`/`X` (hex), `o`
(octal), `b` (binary), `f` (fixed), `e` (exponent), `s` (string) or `c` (a
number as its character). `{{` and `}}` are literal braces. The fields of a
text command are `str`, `int`, `uint`, `float` and `bool` (written as `1` or
`0`, so `{on:02}` gives `01`). Numbers take `scale` and `add` as binary fields
do: with `"scale": 0.1`, 12.5 is written as 125.

```json
{ "name": "level", "format": "LVL {value:.1f}|{tag:<5}|{mode:X}",
  "fields": [{ "name": "value", "type": "float" },
             { "name": "tag", "type": "str", "default": "ab" },
             { "name": "mode", "type": "uint" }] }
```

Each command can also say:

- `reply`: what its reply is (below), when it differs from the packet's.
- `retry_on_restart`: overrides the node's `retry_on_restart` (see the sink's
  README) for this command. Turn it on for a command that does no harm when
  it runs twice, such as a query or "set the speed to 1200". Leave it off for
  one that does, such as "move 10 steps".
- `description`.

## Replies

`reply` (at the packet's level, or a command's) says what to wait for after
writing a command:

- `"none"` (the default): nothing. The command is done once it's written.
- An object:
  - `expect`: the message types that end the exchange. Without it, any
    message does.
  - `interim`: message types that come first and don't end it, such as an
    acknowledgement before the result, or the lines before `OK`.
  - `error`: message types that end it as a failure (the device refused).
  - `match`: fields a reply has with the command's values, such as an
    address or a sequence number. A message whose fields differ isn't the
    reply.
  - `timeout_ms` (1000): how long to wait for the reply (each attempt).
  - `retries` (0): how many times to write the command again when no reply
    comes in time.

Messages that aren't the reply (another address, a message of a type the
rule doesn't list, anything while no command waits) are **unsolicited**. The
source and the transform send them as events. The sink drops them and logs a
summary once a minute.

Two more settings shape the exchanges:

- `echo` (false): the device echoes what it's sent, as many modems and
  terminal-style devices do. The echo isn't taken for a reply.
- `min_gap_ms` (0): the least time between the end of one exchange and the
  next command, for devices that need a moment.

`init` (hex) is written once each time the port opens. `poll` writes `data`
every `every_ms`, for a source whose device only answers requests (a Modbus
RTU read, for example).

## Scripts

A device whose messages the schema can't describe, such as one with escaped
bytes, compressed values or fields that depend on each other, can have Lua
scripts take over parts of the job (builds with Lua: the plugins' `lua` cargo
feature, on by default). Each script is a setting holding the body of a
function. It runs in flwrs' Lua sandbox, with its limits (an instruction
budget, a deadline and a memory cap per call). Every script gets `state`, a
table of its own that lasts as long as the plugin, for counters or sequence
numbers.

- **`decode(bytes, body, state)`** decodes a message instead of the schema's
  fields. `bytes` is the whole message, and `body` is the message without its
  framing (as a Lua string, one byte per character: `body:byte(1)`). It
  returns a table of the fields the schema declares (with message types, plus
  `message`, the type's name), or `nil` to drop the message. An error is a
  decoding error. The framing still comes from the schema. With `decode`, the
  schema's fields declare value types only: `str`, `int`, `uint`, `float`,
  `bool` and `bytes`.
- **`filter(event, state)`**: the source and the transform run it on each
  event of an unsolicited message before it's sent. Return true to send it.
  It drops unwanted messages before they reach the graph.
- **`encode(command, values, state)`**: the sink and the transform run it to
  write a command's body instead of the schema. `command` is the command
  type's name, and `values` holds its fields. It returns the body as a string
  (`string.char(0x10, n // 256, n % 256)`), and the command framing goes
  around it. The command types declare their fields with value types, as for
  `decode`.

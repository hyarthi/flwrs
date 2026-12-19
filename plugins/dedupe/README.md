# Dedupe (`flwrs-dedupe`)

Drops repeats: an event whose key was seen within a time, unchanged otherwise.

## Settings

| Key | Default | Meaning |
|---|---|---|
| `key_field` | | Dot path of the field that identifies an event (e.g. `id`). Empty: the whole payload (equal events are repeats). |
| `within` | `10m` | How long a key counts as seen. Keys are forgotten after that. |
| `from` | `first` | `first`: counted from when the key was first seen, so the next event after that passes again. `last`: every repeat starts it over, so a steady stream of repeats never passes. |

## How it runs

A preset on the [accumulator](../accumulator/README.md): the package runs the accumulator's program, and its configurator turns the settings above into the accumulator's own (`schemas`, `key`, `step`, `on_timer`, `window`: Lua and JSON, shown read-only under *Generated* in the node's settings). The settings are what you edit; the generated part is written again whenever they change or the plugin is upgraded. To go further than the settings allow, copy the generated code into an accumulator node and change it there.

State (and everything waiting) is kept where the node's `state.backend` says (`local`, the default: `state.db` in the node's folder; `server`; `database`: see [where a node keeps its state](../../docs/plugins.md#where-a-node-keeps-its-state)), so a restart loses nothing. Each event is processed exactly once (its state changes and its outputs are committed together). Outputs that come later (on a timer) are sent at least once, with a new trace; timers are checked every 100 ms, so one can be up to that late. Time is processing time: when the event arrives.

**Payload schema** (`schema`, under advanced settings where optional): Events pass as they are; with a schema, `key_field` is checked against it, and mappings after the node can name fields.

## Tests

`cargo test -p flwrs-dedupe`: the settings and the generated code (`src/lib.rs`), the package files, and `tests/trellis.rs`: the protocol audit and the behaviour tests in `tests/trellis/` (through the configurator, as the server runs it).

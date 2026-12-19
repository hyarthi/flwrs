# Split (`flwrs-split`)

Turns an array in each event into one event per element, in order, with its position, so a [join](../join/README.md) can put them back together. The outputs continue the event's trace.

## Settings

| Key | Default | Meaning |
|---|---|---|
| `field` | (required) | Dot path of the array (an `ARRAY` or a packed array). An event without it gives nothing. |
| `item` | `item` | The output field holding the element. |
| `position` | true | Add `index` (from 0) and `count` to each output. |
| `keep` | true | Copy the event's other top-level fields into each output (not the array's own). |

## How it runs

A preset on the [accumulator](../accumulator/README.md): the package runs the accumulator's program, and its configurator turns the settings above into the accumulator's own (`schemas`, `key`, `step`, `on_timer`, `window`: Lua and JSON, shown read-only under *Generated* in the node's settings). The settings are what you edit; the generated part is written again whenever they change or the plugin is upgraded. To go further than the settings allow, copy the generated code into an accumulator node and change it there.

State (and everything waiting) is kept where the node's `state.backend` says (`local`, the default: `state.db` in the node's folder; `server`; `database`: see [where a node keeps its state](../../docs/plugins.md#where-a-node-keeps-its-state)), so a restart loses nothing. Each event is processed exactly once (its state changes and its outputs are committed together). Outputs that come later (on a timer) are sent at least once, with a new trace; timers are checked every 100 ms, so one can be up to that late. Time is processing time: when the event arrives.

**Payload schema** (`schema`, under advanced settings where optional): required: it gives the elements' type, and the outputs' schema follows from it.

## Tests

`cargo test -p flwrs-split`: the settings and the generated code (`src/lib.rs`), the package files, and `tests/trellis.rs`: the protocol audit and the behaviour tests in `tests/trellis/` (through the configurator, as the server runs it).

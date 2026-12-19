# Join (`flwrs-join`)

Collects events (or a value from each) per group into one event with a list, sent when it's complete: a fixed count, or the count an event carries (e.g. a [split](../split/README.md)'s `count`); when it reaches `max_items`; or on a timeout from its first event. Output: `key` (the group, with `group_by`), the list (`items`), `count` and `complete` (false when the timeout or the maximum sent it).

## Settings

| Key | Default | Meaning |
|---|---|---|
| `group_by` | | Dot path of a field; each value collects its own list (e.g. `order_id`). Empty: one list. |
| `field` | | Dot path of the value to collect. Empty: the whole event. Events without it are skipped. |
| `count` | 0 | Send the list once it has this many (0: no fixed count). |
| `count_field` | | With `count` 0: the dot path of a field holding how many to expect (read from a list's first event that has it). |
| `timeout` | | Send what was collected this long after a list's first event. Empty: none. |
| `on_timeout` | `emit` | `emit` (with `complete = false`) or `drop`. |
| `max_items` | 1000 | A list is sent once it has this many, whatever else is set. |
| `items` | `items` | The output field holding the list. |

At least one of `count`, `count_field` and `timeout` must say when a list is complete.

## How it runs

A preset on the [accumulator](../accumulator/README.md): the package runs the accumulator's program, and its configurator turns the settings above into the accumulator's own (`schemas`, `key`, `step`, `on_timer`, `window`: Lua and JSON, shown read-only under *Generated* in the node's settings). The settings are what you edit; the generated part is written again whenever they change or the plugin is upgraded. To go further than the settings allow, copy the generated code into an accumulator node and change it there.

State (and everything waiting) is kept where the node's `state.backend` says (`local`, the default: `state.db` in the node's folder; `server`; `database`: see [where a node keeps its state](../../docs/plugins.md#where-a-node-keeps-its-state)), so a restart loses nothing. Each event is processed exactly once (its state changes and its outputs are committed together). Outputs that come later (on a timer) are sent at least once, with a new trace; timers are checked every 100 ms, so one can be up to that late. Time is processing time: when the event arrives.

**Payload schema** (`schema`, under advanced settings where optional): required: it gives the list's type.

## Tests

`cargo test -p flwrs-join`: the settings and the generated code (`src/lib.rs`), the package files, and `tests/trellis.rs`: the protocol audit and the behaviour tests in `tests/trellis/` (through the configurator, as the server runs it).

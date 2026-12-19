# Delay (`flwrs-delay`)

Holds events back. Three modes:

- **delay**: every event goes on after a fixed time, unchanged.
- **rate_limit**: at most `rate` events per `per`, per group. Over the limit they either wait (`queue`: spaced evenly, `per / rate` apart; the first goes at once; at most `max_queued` wait per group, more are dropped) or are dropped (`drop`: at most `rate` in each period, which starts with its first event).
- **debounce**: of a burst, only the last event goes on, once nothing came for `quiet` (per group).

## Settings

| Key | Default | Meaning |
|---|---|---|
| `mode` | `delay` | `delay`, `rate_limit` or `debounce`. |
| `delay` | `1s` | delay: how long each event is held. |
| `rate`, `per` | 1, `1s` | rate_limit: events per period. |
| `when_over` | `queue` | rate_limit: `queue` or `drop`. |
| `max_queued` | 1000 | rate_limit, queue: events waiting per group. |
| `quiet` | `1s` | debounce: the quiet time. |
| `group_by` | | rate_limit, debounce: dot path of a field; each value gets its own limit or burst. Empty: one for all. |

## How it runs

A preset on the [accumulator](../accumulator/README.md): the package runs the accumulator's program, and its configurator turns the settings above into the accumulator's own (`schemas`, `key`, `step`, `on_timer`, `window`: Lua and JSON, shown read-only under *Generated* in the node's settings). The settings are what you edit; the generated part is written again whenever they change or the plugin is upgraded. To go further than the settings allow, copy the generated code into an accumulator node and change it there.

State (and everything waiting) is kept where the node's `state.backend` says (`local`, the default: `state.db` in the node's folder; `server`; `database`: see [where a node keeps its state](../../docs/plugins.md#where-a-node-keeps-its-state)), so a restart loses nothing. Each event is processed exactly once (its state changes and its outputs are committed together). Outputs that come later (on a timer) are sent at least once, with a new trace; timers are checked every 100 ms, so one can be up to that late. Time is processing time: when the event arrives.

**Payload schema** (`schema`, under advanced settings where optional): Events pass as they are; the schema only describes them for mappings after the node.

## Tests

`cargo test -p flwrs-delay`: the settings and the generated code (`src/lib.rs`), the package files, and `tests/trellis.rs`: the protocol audit and the behaviour tests in `tests/trellis/` (through the configurator, as the server runs it).

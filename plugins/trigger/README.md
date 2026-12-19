# Trigger (`flwrs-trigger`)

Acts on time, per group:

- **watchdog**: an alarm when a group's events stop for `timeout` (again every `timeout` with `repeat`), and a recovery when they come back. Outputs: `key`, `status` (`timeout` or `recovered`), `last_time` (the last event's), `silent_ms`. A group is watched from its first event.
- **trigger**: an event goes on at once (`first`), and again after `duration` (`second`: the event that started it, the latest one meanwhile, or nothing). Events while it waits are ignored or start the wait over (`while_waiting`).

## Settings

| Key | Default | Meaning |
|---|---|---|
| `mode` | `watchdog` | `watchdog` or `trigger`. |
| `group_by` | | Dot path of a field; each value is watched or triggered on its own. Empty: one for all. |
| `timeout` | `1m` | watchdog: silence longer than this raises the alarm. |
| `repeat` | false | watchdog: raise it again every `timeout` while the silence lasts. |
| `recovery` | true | watchdog: report when events come back after an alarm. |
| `duration` | `1s` | trigger: when the second output goes. |
| `first` | `event` | trigger: `event` (the event goes on at once) or `none`. |
| `second` | `first_event` | trigger: `first_event`, `last_event` or `none`. |
| `while_waiting` | `ignore` | trigger: `ignore` or `extend` (start the wait over). |

## How it runs

A preset on the [accumulator](../accumulator/README.md): the package runs the accumulator's program, and its configurator turns the settings above into the accumulator's own (`schemas`, `key`, `step`, `on_timer`, `window`: Lua and JSON, shown read-only under *Generated* in the node's settings). The settings are what you edit; the generated part is written again whenever they change or the plugin is upgraded. To go further than the settings allow, copy the generated code into an accumulator node and change it there.

State (and everything waiting) is kept where the node's `state.backend` says (`local`, the default: `state.db` in the node's folder; `server`; `database`: see [where a node keeps its state](../../docs/plugins.md#where-a-node-keeps-its-state)), so a restart loses nothing. Each event is processed exactly once (its state changes and its outputs are committed together). Outputs that come later (on a timer) are sent at least once, with a new trace; timers are checked every 100 ms, so one can be up to that late. Time is processing time: when the event arrives.

**Payload schema** (`schema`, under advanced settings where optional): the watchdog's outputs have their own schema; for trigger, events pass as they are and the schema describes them for mappings after the node.

## Tests

`cargo test -p flwrs-trigger`: the settings and the generated code (`src/lib.rs`), the package files, and `tests/trellis.rs`: the protocol audit and the behaviour tests in `tests/trellis/` (through the configurator, as the server runs it).

---@meta
-- Definitions for the accumulator's editor (LuaCATS, lua-language-server).

---@class Meta
---@field event_id string
---@field trace_id string
---@field hops integer
---@field origin_node_id string
---@field create_time integer Epoch milliseconds (UTC).

---@class Window
---@field key string
---@field start_time integer Epoch milliseconds (UTC), inclusive.
---@field end_time integer Epoch milliseconds (UTC), exclusive.

---@class Many
-- Several outputs; see emit_all.

---Several outputs at once: `return state, emit_all({ a, b })`.
---@param outputs table[]
---@return Many
function emit_all(outputs) end

---Sends an output (or `emit_all({…})`) at a time (epoch ms, UTC), with a new
---trace; at least once, also across restarts. A time already past: at once.
---@param time integer
---@param output table|Many
---@return string|string[] id For cancel.
function emit_at(time, output) end

---Sends an output (or `emit_all({…})`) after a delay in ms; see emit_at.
---@param ms integer
---@param output table|Many
---@return string|string[] id For cancel.
function emit_after(ms, output) end

---Sets the group's timer `name` (letters, digits, _ or -) to run on_timer at
---`time` (epoch ms, UTC), replacing one of that name. In step and on_timer;
---only without windows. Returns whether one was replaced.
---@param name string
---@param time integer
---@return boolean
function set_timer(name, time) end

---Removes the group's timer `name`. Returns whether there was one.
---@param name string
---@return boolean
function clear_timer(name) end

---Takes back an output emit_at / emit_after scheduled (its id, or a list of
---ids), if it isn't sent yet. Returns whether one was.
---@param id string|string[]
---@return boolean
function cancel(id) end

---Moves an output emit_at / emit_after scheduled to another time, if it isn't
---sent yet. Returns its new id, or nil when it's gone.
---@param id string
---@param time integer
---@return string|nil
function reschedule(id, time) end

---The event being processed, as an output: unchanged (every field, with its
---type), whatever the out schema declares. In step.
---@return table
function pass_through() end

---Other state of this node (beyond the per-window state step gets).
---@param key string
---@return any|nil
function load(key) end
---@param key string
---@param value any
---@param opts? { ttl?: string }
function store(key, value, opts) end
---@param key string
function delete(key) end

json = {}
---@param value any
---@return string
function json.encode(value) end
---@param text string
---@return any
function json.decode(text) end

time = {}
---@return integer Epoch milliseconds (UTC).
function time.now() end

log = {}
---@param ... any
function log.info(...) end
---@param ... any
function log.warn(...) end

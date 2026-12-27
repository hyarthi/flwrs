//! The accumulator: `step(state, payload, meta, key)` per event and window,
//! `finish(state, key, window)` when a window closes.
//!
//! Everything lives in the node's state store, as keys (so one commit covers
//! an input's or a timer's whole effect, exactly once):
//! - `acc:<start>:<key>`: a window's state (`start` 0 without windows);
//! - `win:<end>:<start>:<key>`: open windows, by end time (the timers);
//! - `ses:<key>`: a key's open session (`{start, end}`);
//! - `out:<seq>`: outputs waiting to be sent: of closed windows (`seq` =
//!   close time in µs), and outputs `emit_at` / `emit_after` scheduled (`seq`
//!   = due time in µs, also their id for `cancel`); sent once `seq` is past;
//! - `tim:<time>:<key>:<name>`: timers `set_timer` set (`on_timer` runs then),
//!   and `tmi:<name>:<key>`: each one's time, to replace or clear it.
//!
//! Times are zero-padded so key order is time order. In a partitioned
//! scene (`SLOTS`) the keys the timer task scans (`win:`, `tim:`, `out:`)
//! name their slot after the colon (`win:s<slot, 4 hex digits>:…`), so each
//! instance closes, fires and sends only what's in the slots it holds; the
//! others are per group, and a group's events all come in one slot.

use crate::window::Window;
use flwrs_plugin::schema::payload::{PluginPayload, SchemaDefinition};
use flwrs_plugin::schema::protocol::EventMetadata;
use flwrs_script_transform::engine::{
    install_emit_all, install_pass_through, is_many, outputs_with,
};
use flwrs_script_transform::host::{self, SharedState, State};
use flwrs_script_transform::store::{Store, Writes, now_ms};
use flwrs_types::lua::mlua;
use flwrs_types::lua::{self, Arg, Chunk, Limits, Runtime};
use flwrs_types::path::Path;
use flwrs_types::value::Value;
use parking_lot::Mutex;
use std::collections::HashSet;
use std::sync::Arc;

/// Timers closed per round.
const CLOSE_BATCH: usize = 500;

/// Most outputs one call may schedule (`emit_at` / `emit_after`).
pub const MAX_SCHEDULED_PER_CALL: usize = 10_000;

/// How far ahead an output may be scheduled: a year.
pub const MAX_SCHEDULE_AHEAD_MS: i64 = 366 * 24 * 3600 * 1000;

/// What groups events (`key`).
#[derive(Debug, Clone)]
pub enum Grouping {
    /// One group.
    All,
    /// A field's value (a dot path).
    Field(Path),
    /// The whole payload (`key` = `.`): equal payloads are one group.
    Payload,
}

impl From<Option<Path>> for Grouping {
    fn from(path: Option<Path>) -> Self {
        path.map_or(Grouping::All, Grouping::Field)
    }
}

/// What the scheduling functions share with the engine: the event being
/// processed (for `pass_through()`) and how many outputs the call scheduled.
#[derive(Default)]
struct Call {
    input: Option<PluginPayload>,
    /// The group the call is about (for timers).
    key: Option<String>,
    /// The slot it's in (a partitioned scene's).
    slot: Option<u32>,
    scheduled: usize,
}

type SharedCall = Arc<Mutex<Call>>;

pub const INIT_PARAMS: [&str; 1] = ["key"];
pub const STEP_PARAMS: [&str; 4] = ["state", "payload", "meta", "key"];
pub const FINISH_PARAMS: [&str; 3] = ["state", "key", "window"];
pub const ON_TIMER_PARAMS: [&str; 4] = ["state", "key", "name", "time"];

/// Longest timer name (`[A-Za-z0-9_-]`).
pub const MAX_TIMER_NAME: usize = 64;

/// What happens to windows that ended while the plugin wasn't running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LateClose {
    /// `finish` runs for them when the plugin starts (late).
    Run,
    /// They're discarded without `finish`.
    Drop,
}

/// The accumulator's code and settings.
pub struct Code<'a> {
    pub init: Option<&'a str>,
    pub step: &'a str,
    pub finish: Option<&'a str>,
    /// Runs when a timer `set_timer` set is due (only without windows).
    pub on_timer: Option<&'a str>,
}

pub struct Accumulator {
    runtime: Runtime,
    init: Option<Chunk>,
    step: Chunk,
    finish: Option<Chunk>,
    on_timer: Option<Chunk>,
    key: Grouping,
    window: Window,
    output: SchemaDefinition,
    late_close: LateClose,
    state: SharedState,
    undeclared: HashSet<String>,
    /// When this run started: windows that ended before are "late".
    started: i64,
    /// The current call, as the scheduling functions see it.
    call: SharedCall,
}

fn pad(n: i64) -> String {
    format!("{:020}", n.max(0))
}

fn state_key(start: i64, key: &str) -> String {
    format!("acc:{}:{key}", pad(start))
}

/// What a slot's timer-task keys have after their kind (`s<slot>:`; none
/// without a slot: digits follow, and `s` sorts after them, so a scan of
/// either never meets the other).
fn space(slot: Option<u32>) -> String {
    slot.map_or_else(String::new, |s| format!("s{s:04x}:"))
}

fn timer_key(slot: Option<u32>, end: i64, start: i64, key: &str) -> String {
    format!("win:{}{}:{}:{key}", space(slot), pad(end), pad(start))
}

fn out_key(slot: Option<u32>, seq: u64) -> String {
    format!("out:{}{seq:020}", space(slot))
}

/// Puts `value` under the first free `out:` key from `due`'s µs; returns its seq.
fn queue(
    store: &Store,
    writes: &mut Writes,
    slot: Option<u32>,
    due: i64,
    value: Value,
) -> Result<u64, String> {
    let mut seq = u64::try_from(due).unwrap_or(0).saturating_mul(1000);
    while store.get(writes, &out_key(slot, seq))?.is_some() {
        seq += 1;
    }
    store.put(writes, &out_key(slot, seq), value, None)?;
    Ok(seq)
}

/// `emit_at(time, output)` and `emit_after(ms, output)`: an output (or
/// `emit_all({…})`) sent at that time, with a new trace; at least once. They
/// return its id (a list of ids for `emit_all`); `cancel(id)` takes back one
/// not sent yet (one already due may still go), `reschedule(id, time)` moves
/// one (its new id, or nil when it's gone).
fn install_schedule(
    lua: &mlua::Lua,
    globals: &mlua::Table,
    state: SharedState,
    call: SharedCall,
    output: SchemaDefinition,
) -> mlua::Result<()> {
    let output = Arc::new(output);
    let schedule_state = state.clone();
    let move_call = call.clone();
    let cancel_call = call.clone();
    let add = move |lua: &mlua::Lua, due: i64, item: mlua::Value| -> mlua::Result<mlua::Value> {
        let now = now_ms();
        if due > now.saturating_add(MAX_SCHEDULE_AHEAD_MS) {
            return Err(mlua::Error::runtime(
                "an output can be scheduled at most a year ahead",
            ));
        }
        let many = matches!(&item, mlua::Value::Table(t) if is_many(t));
        let mut undeclared = HashSet::new();
        let (items, slot) = {
            let mut call = call.lock();
            let items = outputs_with(item, &output, &mut undeclared, call.input.as_ref())
                .map_err(mlua::Error::runtime)?;
            if call.scheduled + items.len() > MAX_SCHEDULED_PER_CALL {
                return Err(mlua::Error::runtime(format!(
                    "at most {MAX_SCHEDULED_PER_CALL} outputs can be scheduled per call"
                )));
            }
            call.scheduled += items.len();
            (items, call.slot)
        };
        let mut guard = schedule_state.lock();
        let State { store, writes } = &mut *guard;
        let mut ids = vec![];
        for item in items {
            let seq = queue(
                store,
                writes,
                slot,
                due.max(now),
                Value::from_payload(&item),
            )
            .map_err(mlua::Error::runtime)?;
            ids.push(seq.to_string());
        }
        if many {
            Ok(mlua::Value::Table(lua.create_sequence_from(ids)?))
        } else {
            match ids.pop() {
                Some(id) => Ok(mlua::Value::String(lua.create_string(id)?)),
                None => Ok(mlua::Value::Nil),
            }
        }
    };
    let at = add.clone();
    globals.raw_set(
        "emit_at",
        lua.create_function(move |lua, (time, item): (i64, mlua::Value)| at(lua, time, item))?,
    )?;
    globals.raw_set(
        "emit_after",
        lua.create_function(move |lua, (ms, item): (i64, mlua::Value)| {
            if ms < 0 {
                return Err(mlua::Error::runtime(
                    "emit_after: the delay can't be negative",
                ));
            }
            add(lua, now_ms().saturating_add(ms), item)
        })?,
    )?;
    let move_state = state.clone();
    globals.raw_set(
        "reschedule",
        lua.create_function(move |lua, (id, time): (String, i64)| {
            let now = now_ms();
            if time > now.saturating_add(MAX_SCHEDULE_AHEAD_MS) {
                return Err(mlua::Error::runtime(
                    "an output can be scheduled at most a year ahead",
                ));
            }
            let seq: u64 = id
                .parse()
                .map_err(|_| mlua::Error::runtime(format!("reschedule: {id:?} isn't an id")))?;
            let slot = move_call.lock().slot;
            let mut guard = move_state.lock();
            let State { store, writes } = &mut *guard;
            let key = out_key(slot, seq);
            let Some(value) = store.get(writes, &key).map_err(mlua::Error::runtime)? else {
                return Ok(mlua::Value::Nil);
            };
            store.remove(writes, &key).map_err(mlua::Error::runtime)?;
            let seq =
                queue(store, writes, slot, time.max(now), value).map_err(mlua::Error::runtime)?;
            Ok(mlua::Value::String(lua.create_string(seq.to_string())?))
        })?,
    )?;
    globals.raw_set(
        "cancel",
        lua.create_function(move |_, id: mlua::Value| {
            let ids: Vec<String> = match id {
                mlua::Value::Nil => vec![],
                mlua::Value::String(s) => vec![s.to_str()?.to_string()],
                mlua::Value::Table(t) => {
                    t.sequence_values::<String>().collect::<mlua::Result<_>>()?
                }
                other => {
                    return Err(mlua::Error::runtime(format!(
                        "cancel: an id from emit_at / emit_after, not a {}",
                        other.type_name()
                    )));
                }
            };
            let slot = cancel_call.lock().slot;
            let mut guard = state.lock();
            let State { store, writes } = &mut *guard;
            let mut any = false;
            for id in ids {
                let seq: u64 = id
                    .parse()
                    .map_err(|_| mlua::Error::runtime(format!("cancel: {id:?} isn't an id")))?;
                let key = out_key(slot, seq);
                if store
                    .get(writes, &key)
                    .map_err(mlua::Error::runtime)?
                    .is_some()
                {
                    store.remove(writes, &key).map_err(mlua::Error::runtime)?;
                    any = true;
                }
            }
            Ok(any)
        })?,
    )
}

fn user_timer_key(slot: Option<u32>, time: i64, key: &str, name: &str) -> String {
    format!("tim:{}{}:{key}:{name}", space(slot), pad(time))
}

fn timer_index(name: &str, key: &str) -> String {
    format!("tmi:{name}:{key}")
}

/// `set_timer(name, time)`: the current group's timer `name` runs
/// `on_timer` at `time` (epoch ms; replaces one of that name);
/// `clear_timer(name)` removes it. Returns whether one was replaced / removed.
fn install_timers(
    lua: &mlua::Lua,
    globals: &mlua::Table,
    state: SharedState,
    call: SharedCall,
    enabled: bool,
) -> mlua::Result<()> {
    let target = move |name: &str| -> mlua::Result<(String, Option<u32>)> {
        if !enabled {
            return Err(mlua::Error::runtime(
                "timers need an on_timer script (what runs when one is due)",
            ));
        }
        if name.is_empty()
            || name.len() > MAX_TIMER_NAME
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(mlua::Error::runtime(format!(
                "a timer's name is 1 to {MAX_TIMER_NAME} letters, digits, _ or -, not {name:?}"
            )));
        }
        let call = call.lock();
        let key = call
            .key
            .clone()
            .ok_or_else(|| mlua::Error::runtime("timers are set per group: in step or on_timer"))?;
        Ok((key, call.slot))
    };
    // Removes `name`'s timer of `key`, if any, within the changes.
    fn clear(
        store: &Store,
        writes: &mut Writes,
        slot: Option<u32>,
        name: &str,
        key: &str,
    ) -> mlua::Result<bool> {
        let index = timer_index(name, key);
        let old = store.get(writes, &index).map_err(mlua::Error::runtime)?;
        let Some(Value::I64(time)) = old else {
            return Ok(false);
        };
        store
            .remove(writes, &user_timer_key(slot, time, key, name))
            .map_err(mlua::Error::runtime)?;
        store.remove(writes, &index).map_err(mlua::Error::runtime)?;
        Ok(true)
    }
    let set_target = target.clone();
    let set_state = state.clone();
    globals.raw_set(
        "set_timer",
        lua.create_function(move |_, (name, time): (String, i64)| {
            let (key, slot) = set_target(&name)?;
            if time > now_ms().saturating_add(MAX_SCHEDULE_AHEAD_MS) {
                return Err(mlua::Error::runtime(
                    "a timer can be set at most a year ahead",
                ));
            }
            let mut guard = set_state.lock();
            let State { store, writes } = &mut *guard;
            let replaced = clear(store, writes, slot, &name, &key)?;
            let value = Value::Object(vec![
                ("key".into(), Value::String(key.clone())),
                ("name".into(), Value::String(name.clone())),
                ("time".into(), Value::I64(time)),
            ]);
            store
                .put(
                    writes,
                    &user_timer_key(slot, time, &key, &name),
                    value,
                    None,
                )
                .map_err(mlua::Error::runtime)?;
            store
                .put(writes, &timer_index(&name, &key), Value::I64(time), None)
                .map_err(mlua::Error::runtime)?;
            Ok(replaced)
        })?,
    )?;
    globals.raw_set(
        "clear_timer",
        lua.create_function(move |_, name: String| {
            let (key, slot) = target(&name)?;
            let mut guard = state.lock();
            let State { store, writes } = &mut *guard;
            clear(store, writes, slot, &name, &key)
        })?,
    )
}

fn session_key(key: &str) -> String {
    format!("ses:{key}")
}

/// A window as a value (stored in the timer index, passed to `finish`).
fn window_value(key: &str, start: i64, end: i64) -> Value {
    Value::Object(vec![
        ("key".into(), Value::String(key.into())),
        ("start_time".into(), Value::I64(start)),
        ("end_time".into(), Value::I64(end)),
    ])
}

fn field(v: &Value, name: &str) -> Option<Value> {
    match v {
        Value::Object(fields) => fields
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone()),
        _ => None,
    }
}

fn int(v: &Value, name: &str) -> Option<i64> {
    match field(v, name)? {
        Value::I64(n) => Some(n),
        Value::U64(n) => i64::try_from(n).ok(),
        Value::I32(n) => Some(n.into()),
        _ => None,
    }
}

impl Accumulator {
    pub fn new(
        code: Code,
        key: impl Into<Grouping>,
        window: Window,
        output: SchemaDefinition,
        late_close: LateClose,
        limits: Limits,
        store: Store,
    ) -> Result<Self, String> {
        let state = Arc::new(Mutex::new(State {
            store,
            writes: Writes::default(),
        }));
        let host_state = state.clone();
        let call = SharedCall::default();
        let timers = code.on_timer.is_some();
        if timers && !matches!(window, Window::None { .. }) {
            return Err("timers (on_timer) are only for running aggregates (no windows)".into());
        }
        let (host_call, host_output) = (call.clone(), output.clone());
        let runtime = Runtime::with_host(limits, &move |lua, globals| {
            host::install_state(lua, globals, host_state.clone())?;
            host::install_helpers(lua, globals)?;
            install_emit_all(lua, globals)?;
            install_pass_through(lua, globals)?;
            install_schedule(
                lua,
                globals,
                host_state.clone(),
                host_call.clone(),
                host_output.clone(),
            )?;
            install_timers(lua, globals, host_state.clone(), host_call.clone(), timers)
        })?;
        let chunk = |label: &str, code: &str, params: &[&str]| {
            runtime
                .chunk_with(label, code, params)
                .map_err(|e| format!("{label}: {e}"))
        };
        let init = code
            .init
            .map(|c| chunk("init", c, &INIT_PARAMS))
            .transpose()?;
        let step = chunk("step", code.step, &STEP_PARAMS)?;
        let finish = code
            .finish
            .map(|c| chunk("finish", c, &FINISH_PARAMS))
            .transpose()?;
        let on_timer = code
            .on_timer
            .map(|c| chunk("on_timer", c, &ON_TIMER_PARAMS))
            .transpose()?;
        Ok(Self {
            runtime,
            init,
            step,
            finish,
            on_timer,
            key: key.into(),
            window,
            output,
            late_close,
            state,
            undeclared: HashSet::new(),
            started: now_ms(),
            call,
        })
    }

    /// One input at time `now`: `step` for each window it belongs to. Its
    /// outputs go back tied to the input; a session it ends is closed (its
    /// outputs queued). Exactly once, like the script transform.
    pub fn process_at(
        &mut self,
        payload: &PluginPayload,
        meta: Option<&EventMetadata>,
        now: i64,
    ) -> Result<Vec<PluginPayload>, String> {
        self.process_in(payload, meta, now, None)
    }

    /// [`process_at`](Self::process_at) for an input of `slot` (a
    /// partitioned scene's): its state requests name the slot, and the
    /// timers and outputs it sets are the slot's.
    pub fn process_in(
        &mut self,
        payload: &PluginPayload,
        meta: Option<&EventMetadata>,
        now: i64,
        slot: Option<u32>,
    ) -> Result<Vec<PluginPayload>, String> {
        let event_id = meta
            .map(|m| m.event_id.as_str())
            .filter(|id| !id.is_empty());
        self.state.lock().store.set_slot(slot);
        let state = self.state.clone();
        host::process_once(&state, event_id, || {
            *self.call.lock() = Call {
                input: Some(payload.clone()),
                slot,
                ..Call::default()
            };
            let outputs = self.apply(payload, meta, now);
            *self.call.lock() = Call::default();
            outputs
        })
    }

    /// The slot of the current call.
    fn slot(&self) -> Option<u32> {
        self.call.lock().slot
    }

    /// Starts a timer-task call about `slot` (its state requests name it).
    fn enter(&mut self, slot: Option<u32>) {
        self.state.lock().store.set_slot(slot);
        *self.call.lock() = Call {
            slot,
            ..Call::default()
        };
    }

    /// An output to send at `due` (ms), within the current changes.
    fn queue_output(&mut self, due: i64, output: PluginPayload) -> Result<(), String> {
        let slot = self.slot();
        let mut guard = self.state.lock();
        let State { store, writes } = &mut *guard;
        queue(store, writes, slot, due, Value::from_payload(&output)).map(|_| ())
    }

    fn apply(
        &mut self,
        payload: &PluginPayload,
        meta: Option<&EventMetadata>,
        now: i64,
    ) -> Result<Vec<PluginPayload>, String> {
        let input = Value::from_payload(payload);
        let key = self.key_of(&input);
        self.call.lock().key = Some(key.clone());
        // (start, end) of each window to step; end None = no timer.
        let slots: Vec<(i64, Option<i64>)> = match self.window {
            Window::None { .. } => vec![(0, None)],
            Window::Tumbling { .. } | Window::Hopping { .. } => self
                .window
                .covering(now)
                .into_iter()
                .map(|(s, e)| (s, Some(e)))
                .collect(),
            Window::Session { gap } => {
                let open = self.get(&session_key(&key))?;
                let (start, old_end) = match open
                    .as_ref()
                    .and_then(|s| Some((int(s, "start_time")?, int(s, "end_time")?)))
                {
                    Some((start, end)) if now < end => (start, Some(end)),
                    Some((start, end)) => {
                        // The timer hasn't closed it yet: close it now.
                        self.close(&key, start, end, false)?;
                        (now, None)
                    }
                    None => (now, None),
                };
                let end = now + gap;
                if let Some(old) = old_end {
                    self.remove(&timer_key(self.slot(), old, start, &key))?;
                }
                self.put(
                    &timer_key(self.slot(), end, start, &key),
                    window_value(&key, start, end),
                    None,
                )?;
                self.put(&session_key(&key), window_value(&key, start, end), None)?;
                vec![(start, None)]
            }
        };
        let idle_ttl = match self.window {
            Window::None { idle_ttl } => idle_ttl,
            _ => None,
        };
        let mut emitted = vec![];
        for (start, end) in slots {
            let skey = state_key(start, &key);
            let current = match self.get(&skey)? {
                Some(state) => state,
                None => {
                    if let Some(end) = end {
                        self.put(
                            &timer_key(self.slot(), end, start, &key),
                            window_value(&key, start, end),
                            None,
                        )?;
                    }
                    self.initial(&key)?
                }
            };
            let results = self.runtime.call_with(
                &self.step,
                vec![
                    Arg::Plain(&current),
                    Arg::ReadOnly(&input),
                    Arg::Meta(meta),
                    Arg::Lua(mlua::Value::String(self.runtime_string(&key)?)),
                ],
            )?;
            let mut results = results.into_iter();
            let new_state = results.next().unwrap_or(mlua::Value::Nil);
            let emit = results.next().unwrap_or(mlua::Value::Nil);
            if new_state.is_nil() {
                self.remove(&skey)?;
            } else {
                let value =
                    lua::from_lua_lossless(new_state).map_err(|e| format!("step's state: {e}"))?;
                self.put(&skey, value, idle_ttl)?;
            }
            emitted.extend(outputs_with(
                emit,
                &self.output,
                &mut self.undeclared,
                Some(payload),
            )?);
        }
        Ok(emitted)
    }

    /// Closes the windows that ended by `now` (at most a batch): `finish`
    /// runs (unless a late window is dropped), its outputs are queued, and
    /// the window's state goes, in one commit. Returns how many closed.
    pub fn close_due(&mut self, now: i64) -> Result<usize, String> {
        self.close_due_in(now, None)
    }

    /// [`close_due`](Self::close_due) for `slot`'s windows and timers.
    pub fn close_due_in(&mut self, now: i64, slot: Option<u32>) -> Result<usize, String> {
        self.enter(slot);
        let fired = self.fire_timers(now)?;
        let from = format!("win:{}", space(slot));
        let due =
            self.state
                .lock()
                .store
                .scan(&from, &format!("{from}{}", pad(now + 1)), CLOSE_BATCH)?;
        if due.is_empty() {
            return Ok(fired);
        }
        self.state.lock().writes.clear();
        self.enter(slot);
        let result = (|| {
            for (timer, window) in &due {
                let (Some(Value::String(key)), Some(start), Some(end)) = (
                    field(window, "key"),
                    int(window, "start_time"),
                    int(window, "end_time"),
                ) else {
                    log::warn!("dropping a malformed window timer {timer:?}");
                    self.remove(timer)?;
                    continue;
                };
                let late = end < self.started;
                self.close(&key, start, end, late && self.late_close == LateClose::Drop)?;
            }
            Ok::<(), String>(())
        })();
        let mut guard = self.state.lock();
        let committed = result.and_then(|()| {
            let State { store, writes } = &mut *guard;
            store.commit(writes, None, &[]).map_err(String::from)
        });
        guard.writes.clear();
        committed.map(|()| fired + due.len())
    }

    /// Runs `on_timer` for the timers due by `now` (at most a batch), one
    /// commit for all: the new states, queued outputs, the timers removed. A
    /// timer that was due before this run started is dropped without a run
    /// when late windows are (`late_close`). Returns how many ran.
    fn fire_timers(&mut self, now: i64) -> Result<usize, String> {
        let Some(on_timer) = self.on_timer.clone() else {
            return Ok(0);
        };
        let slot = self.slot();
        let from = format!("tim:{}", space(slot));
        let due =
            self.state
                .lock()
                .store
                .scan(&from, &format!("{from}{}", pad(now + 1)), CLOSE_BATCH)?;
        if due.is_empty() {
            return Ok(0);
        }
        self.state.lock().writes.clear();
        let result = (|| {
            for (timer, value) in &due {
                self.remove(timer)?;
                let (Some(Value::String(key)), Some(Value::String(name)), Some(time)) = (
                    field(value, "key"),
                    field(value, "name"),
                    int(value, "time"),
                ) else {
                    log::warn!("dropping a malformed timer {timer:?}");
                    continue;
                };
                // only if it's still this timer (not replaced since)
                let index = timer_index(&name, &key);
                if self.get(&index)?.and_then(|v| match v {
                    Value::I64(t) => Some(t),
                    _ => None,
                }) == Some(time)
                {
                    self.remove(&index)?;
                }
                if time < self.started && self.late_close == LateClose::Drop {
                    continue;
                }
                *self.call.lock() = Call {
                    key: Some(key.clone()),
                    slot,
                    ..Call::default()
                };
                let skey = state_key(0, &key);
                let state = self.get(&skey)?.unwrap_or(Value::Null);
                let results = self.runtime.call_with(
                    &on_timer,
                    vec![
                        Arg::Plain(&state),
                        Arg::Lua(mlua::Value::String(self.runtime_string(&key)?)),
                        Arg::Lua(mlua::Value::String(self.runtime_string(&name)?)),
                        Arg::Lua(mlua::Value::Integer(time)),
                    ],
                )?;
                let mut results = results.into_iter();
                let new_state = results.next().unwrap_or(mlua::Value::Nil);
                let emit = results.next().unwrap_or(mlua::Value::Nil);
                if new_state.is_nil() {
                    self.remove(&skey)?;
                } else {
                    let value = lua::from_lua_lossless(new_state)
                        .map_err(|e| format!("on_timer's state: {e}"))?;
                    let ttl = match self.window {
                        Window::None { idle_ttl } => idle_ttl,
                        _ => None,
                    };
                    self.put(&skey, value, ttl)?;
                }
                for output in outputs_with(emit, &self.output, &mut self.undeclared, None)? {
                    self.queue_output(now_ms(), output)?;
                }
            }
            Ok::<(), String>(())
        })();
        self.enter(slot);
        let mut guard = self.state.lock();
        let committed = result.and_then(|()| {
            let State { store, writes } = &mut *guard;
            store.commit(writes, None, &[]).map_err(String::from)
        });
        guard.writes.clear();
        committed.map(|()| due.len())
    }

    /// One window's end (within the current changes): `finish` unless
    /// `discard`, outputs queued, its state, timer and session removed.
    fn close(&mut self, key: &str, start: i64, end: i64, discard: bool) -> Result<(), String> {
        let skey = state_key(start, key);
        let finished = match (&self.finish, discard) {
            (Some(finish), false) => {
                let state = self.get(&skey)?.unwrap_or(Value::Null);
                let window = window_value(key, start, end);
                let results = self.runtime.call_with(
                    finish,
                    vec![
                        Arg::Plain(&state),
                        Arg::Lua(mlua::Value::String(self.runtime_string(key)?)),
                        Arg::ReadOnly(&window),
                    ],
                )?;
                results.into_iter().next().unwrap_or(mlua::Value::Nil)
            }
            _ => mlua::Value::Nil,
        };
        for output in outputs_with(finished, &self.output, &mut self.undeclared, None)? {
            self.queue_output(now_ms(), output)?;
        }
        self.remove(&skey)?;
        self.remove(&timer_key(self.slot(), end, start, key))?;
        if let Some(open) = self.get(&session_key(key))?
            && int(&open, "start_time") == Some(start)
        {
            self.remove(&session_key(key))?;
        }
        Ok(())
    }

    /// Queued outputs due by `now` (closed windows', scheduled ones),
    /// oldest first.
    pub fn pending(&self, now: i64, limit: usize) -> Result<Vec<(String, PluginPayload)>, String> {
        self.pending_in(now, limit, None)
    }

    /// [`pending`](Self::pending) of `slot`.
    pub fn pending_in(
        &self,
        now: i64,
        limit: usize,
        slot: Option<u32>,
    ) -> Result<Vec<(String, PluginPayload)>, String> {
        let until = out_key(
            slot,
            u64::try_from(now + 1).unwrap_or(0).saturating_mul(1000),
        );
        let mut state = self.state.lock();
        state.store.set_slot(slot);
        state
            .store
            .scan(&format!("out:{}", space(slot)), &until, limit)?
            .into_iter()
            .map(|(k, v)| Ok((k, v.into_payload()?)))
            .collect()
    }

    /// Removes queued outputs once they're sent.
    pub fn sent(&mut self, keys: &[String]) -> Result<(), String> {
        self.sent_in(keys, None)
    }

    /// [`sent`](Self::sent), of `slot`.
    pub fn sent_in(&mut self, keys: &[String], slot: Option<u32>) -> Result<(), String> {
        self.enter(slot);
        let mut guard = self.state.lock();
        let State { store, writes } = &mut *guard;
        writes.clear();
        for k in keys {
            store.remove(writes, k)?;
        }
        let result = store.commit(writes, None, &[]).map_err(String::from);
        writes.clear();
        result
    }

    fn key_of(&self, input: &Value) -> String {
        let value = match &self.key {
            Grouping::All => None,
            Grouping::Field(path) => path.get(input),
            Grouping::Payload => Some(input),
        };
        match value {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(Value::Bool(b)) => b.to_string(),
            Some(Value::I32(n)) => n.to_string(),
            Some(Value::I64(n)) => n.to_string(),
            Some(Value::U32(n)) => n.to_string(),
            Some(Value::U64(n)) => n.to_string(),
            Some(other) => flwrs_types::json::encode(other).unwrap_or_default(),
        }
    }

    fn initial(&self, key: &str) -> Result<Value, String> {
        let Some(init) = &self.init else {
            return Ok(Value::Null);
        };
        let results = self.runtime.call_with(
            init,
            vec![Arg::Lua(mlua::Value::String(self.runtime_string(key)?))],
        )?;
        let state = results.into_iter().next().unwrap_or(mlua::Value::Nil);
        lua::from_lua_lossless(state).map_err(|e| format!("init's state: {e}"))
    }

    fn runtime_string(&self, s: &str) -> Result<mlua::LuaString, String> {
        self.runtime
            .lua()
            .create_string(s)
            .map_err(|e| e.to_string())
    }

    fn get(&self, key: &str) -> Result<Option<Value>, String> {
        let guard = self.state.lock();
        guard.store.get(&guard.writes, key)
    }

    fn put(&self, key: &str, value: Value, ttl: Option<i64>) -> Result<(), String> {
        let mut guard = self.state.lock();
        let State { store, writes } = &mut *guard;
        store.put(writes, key, value, ttl)
    }

    fn remove(&self, key: &str) -> Result<(), String> {
        let mut guard = self.state.lock();
        let State { store, writes } = &mut *guard;
        store.remove(writes, key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flwrs_plugin::schema::rules::parse_json;
    use flwrs_script_transform::store::StateSettings;

    const STEP: &str = "state.n = state.n + 1; state.sum = state.sum + payload.v
        return state, { key = key, n = state.n }";
    const FINISH: &str =
        "return { key = key, n = state.n, sum = state.sum, start = window.start_time }";

    fn acc(window: Window, late_close: LateClose) -> Accumulator {
        let output = parse_json(
            r#"{"fields": [{"key": "key", "type": "STRING"}, {"key": "n", "type": "I64"},
                {"key": "sum", "type": "F64"}, {"key": "start", "type": "I64"}]}"#,
        )
        .unwrap();
        Accumulator::new(
            Code {
                init: Some("return { n = 0, sum = 0 }"),
                step: STEP,
                finish: Some(FINISH),
                on_timer: None,
            },
            Some(Path::parse("device").unwrap()),
            window,
            output,
            late_close,
            Limits::default(),
            Store::memory(StateSettings::default()).unwrap(),
        )
        .unwrap()
    }

    fn input(device: &str, v: f64) -> PluginPayload {
        Value::Object(vec![
            ("device".into(), Value::String(device.into())),
            ("v".into(), Value::F64(v)),
        ])
        .into_payload()
        .unwrap()
    }

    fn meta(id: &str) -> EventMetadata {
        EventMetadata {
            event_id: id.into(),
            ..Default::default()
        }
    }

    fn n_of(p: &PluginPayload) -> Value {
        field(&Value::from_payload(p), "n").unwrap()
    }

    fn pending(a: &mut Accumulator) -> Vec<Value> {
        let items = a.pending(i64::MAX / 2000, 100).unwrap();
        let keys: Vec<String> = items.iter().map(|(k, _)| k.clone()).collect();
        a.sent(&keys).unwrap();
        items.iter().map(|(_, p)| Value::from_payload(p)).collect()
    }

    #[test]
    fn a_running_aggregate_per_key_exactly_once() {
        let mut a = acc(Window::None { idle_ttl: None }, LateClose::Run);
        let out = a
            .process_at(&input("x", 1.0), Some(&meta("e1")), 0)
            .unwrap();
        assert_eq!(n_of(&out[0]), Value::I64(1));
        let out = a
            .process_at(&input("x", 2.0), Some(&meta("e2")), 0)
            .unwrap();
        assert_eq!(n_of(&out[0]), Value::I64(2));
        // a redelivery doesn't step again
        let out = a
            .process_at(&input("x", 2.0), Some(&meta("e2")), 0)
            .unwrap();
        assert_eq!(n_of(&out[0]), Value::I64(2));
        let out = a
            .process_at(&input("y", 5.0), Some(&meta("e3")), 0)
            .unwrap();
        assert_eq!(n_of(&out[0]), Value::I64(1), "keys are separate");
        // no windows: nothing ever closes
        assert_eq!(a.close_due(i64::MAX / 2).unwrap(), 0);
    }

    #[test]
    fn tumbling_windows_close_on_time() {
        let mut a = acc(Window::Tumbling { size: 1_000 }, LateClose::Run);
        a.process_at(&input("x", 1.0), None, 100).unwrap();
        a.process_at(&input("x", 2.0), None, 900).unwrap();
        a.process_at(&input("y", 7.0), None, 950).unwrap();
        assert_eq!(a.close_due(999).unwrap(), 0);
        assert_eq!(a.close_due(1_000).unwrap(), 2);
        let mut out = pending(&mut a);
        out.sort_by_key(|v| format!("{v:?}"));
        assert_eq!(field(&out[0], "sum"), Some(Value::F64(3.0)));
        assert_eq!(field(&out[0], "start"), Some(Value::I64(0)));
        assert_eq!(field(&out[1], "key"), Some(Value::String("y".into())));
        assert!(
            a.pending(i64::MAX / 2000, 10).unwrap().is_empty(),
            "sent ones are gone"
        );
        // the next window starts over
        let out = a.process_at(&input("x", 1.0), None, 1_500).unwrap();
        assert_eq!(n_of(&out[0]), Value::I64(1));
    }

    #[test]
    fn hopping_windows_each_get_the_event() {
        let mut a = acc(
            Window::Hopping {
                size: 3_000,
                hop: 1_000,
            },
            LateClose::Run,
        );
        let out = a.process_at(&input("x", 1.0), None, 2_500).unwrap();
        assert_eq!(out.len(), 3, "one step per window");
        assert_eq!(a.close_due(3_000).unwrap(), 1);
        assert_eq!(field(&pending(&mut a)[0], "start"), Some(Value::I64(0)));
        assert_eq!(a.close_due(5_000).unwrap(), 2);
    }

    #[test]
    fn sessions_stay_open_while_events_come() {
        let mut a = acc(Window::Session { gap: 1_000 }, LateClose::Run);
        a.process_at(&input("x", 1.0), None, 0).unwrap();
        a.process_at(&input("x", 1.0), None, 800).unwrap(); // extends to 1800
        assert_eq!(a.close_due(1_000).unwrap(), 0);
        // past the gap: the old session closes, a new one starts
        let out = a.process_at(&input("x", 1.0), None, 2_500).unwrap();
        assert_eq!(n_of(&out[0]), Value::I64(1));
        let closed = pending(&mut a);
        assert_eq!(field(&closed[0], "n"), Some(Value::I64(2)));
        assert_eq!(a.close_due(3_500).unwrap(), 1);
        assert_eq!(field(&pending(&mut a)[0], "start"), Some(Value::I64(2_500)));
    }

    #[test]
    fn late_windows_can_be_dropped() {
        // (these windows ended long before the engine started: "late")
        let mut a = acc(Window::Tumbling { size: 1_000 }, LateClose::Drop);
        a.process_at(&input("x", 1.0), None, 100).unwrap();
        assert_eq!(a.close_due(1_000).unwrap(), 1);
        assert!(pending(&mut a).is_empty());
    }

    fn plain(step: &str, key: Grouping) -> Accumulator {
        let output = parse_json(r#"{"fields": [{"key": "n", "type": "I64"}]}"#).unwrap();
        Accumulator::new(
            Code {
                init: None,
                step,
                finish: None,
                on_timer: None,
            },
            key,
            Window::None { idle_ttl: None },
            output,
            LateClose::Run,
            Limits::default(),
            Store::memory(StateSettings::default()).unwrap(),
        )
        .unwrap()
    }

    fn n_payload(n: i64) -> PluginPayload {
        Value::Object(vec![("n".into(), Value::I64(n))])
            .into_payload()
            .unwrap()
    }

    #[test]
    fn scheduled_outputs_wait_for_their_time_exactly_once() {
        let mut a = plain(
            "emit_at(payload.n * 1000, { n = payload.n })
             emit_after(-0, emit_all({ { n = -1 } }))
             return nil",
            Grouping::All,
        );
        let now = now_ms();
        let due = now + 60_000;
        let input = n_payload(due / 1000);
        assert!(
            a.process_at(&input, Some(&meta("e1")), now)
                .unwrap()
                .is_empty()
        );
        // a redelivery schedules nothing more
        a.process_at(&input, Some(&meta("e1")), now).unwrap();
        let ready = a.pending(now_ms(), 10).unwrap();
        assert_eq!(ready.len(), 1, "only the one due now");
        assert_eq!(n_of(&ready[0].1), Value::I64(-1));
        a.sent(&[ready[0].0.clone()]).unwrap();
        assert!(a.pending(due - 1000, 10).unwrap().is_empty());
        let later = a.pending(due, 10).unwrap();
        assert_eq!(later.len(), 1);
        assert_eq!(n_of(&later[0].1), Value::I64(due / 1000));
    }

    #[test]
    fn scheduling_is_checked() {
        for (step, error) in [
            ("emit_after(-5, { n = 1 })", "negative"),
            ("emit_after(400 * 24 * 3600 * 1000, { n = 1 })", "a year"),
            ("emit_after(1, { n = 'x' })", "output 1"),
        ] {
            let mut a = plain(step, Grouping::All);
            let e = a.process_at(&n_payload(1), None, 0).unwrap_err();
            assert!(e.contains(error), "{step}: {e}");
            assert!(a.pending(i64::MAX / 2000, 10).unwrap().is_empty(), "{step}");
        }
    }

    #[test]
    fn scheduled_outputs_can_be_cancelled_and_pass_events_through() {
        // a debounce: each event replaces the one waiting
        let mut a = plain(
            "cancel(state)
             return emit_after(60000, pass_through())",
            Grouping::All,
        );
        let input = |n: i64, extra: &str| {
            Value::Object(vec![
                ("n".into(), Value::I64(n)),
                ("extra".into(), Value::Bytes(extra.as_bytes().to_vec())),
            ])
            .into_payload()
            .unwrap()
        };
        a.process_at(&input(1, "a"), None, 0).unwrap();
        a.process_at(&input(2, "b"), None, 0).unwrap();
        let waiting = a.pending(now_ms() + 120_000, 10).unwrap();
        assert_eq!(waiting.len(), 1, "the first was cancelled");
        let sorted = |p: &PluginPayload| {
            let mut f = p.fields.clone();
            f.sort_by(|a, b| a.key.cmp(&b.key));
            f
        };
        assert_eq!(
            sorted(&waiting[0].1),
            sorted(&input(2, "b")),
            "passed through unchanged, undeclared field and type kept"
        );
        // reschedule moves one; a gone one gives nil
        let mut a = plain(
            "if state then return reschedule(state, payload.n) or 'gone' end
             return emit_at(payload.n, { n = 1 })",
            Grouping::All,
        );
        let far = now_ms() + 600_000;
        a.process_at(&n_payload(far), None, 0).unwrap();
        a.process_at(&n_payload(far + 60_000), None, 0).unwrap();
        assert!(a.pending(far, 10).unwrap().is_empty(), "moved later");
        assert_eq!(a.pending(far + 60_000, 10).unwrap().len(), 1);
        // ids from emit_all are a list; cancel takes it
        let mut a = plain(
            "if state then cancel(state); return nil end
             return emit_after(60000, emit_all({ { n = 1 }, { n = 2 } }))",
            Grouping::All,
        );
        a.process_at(&n_payload(1), None, 0).unwrap();
        assert_eq!(a.pending(now_ms() + 120_000, 10).unwrap().len(), 2);
        a.process_at(&n_payload(1), None, 0).unwrap();
        assert!(a.pending(now_ms() + 120_000, 10).unwrap().is_empty());
        // a failed call schedules and cancels nothing
        let mut a = plain(
            "emit_after(60000, { n = 1 }); if payload.n == 2 then error('no') end",
            Grouping::All,
        );
        a.process_at(&n_payload(1), None, 0).unwrap();
        a.process_at(&n_payload(2), None, 0).unwrap_err();
        assert_eq!(a.pending(now_ms() + 120_000, 10).unwrap().len(), 1);
    }

    fn with_timer(step: &str, on_timer: &str) -> Accumulator {
        let output = parse_json(
            r#"{"fields": [{"key": "n", "type": "I64"}, {"key": "key", "type": "STRING"}]}"#,
        )
        .unwrap();
        Accumulator::new(
            Code {
                init: None,
                step,
                finish: None,
                on_timer: Some(on_timer),
            },
            Some(Path::parse("k").unwrap()),
            Window::None { idle_ttl: None },
            output,
            LateClose::Run,
            Limits::default(),
            Store::memory(StateSettings::default()).unwrap(),
        )
        .unwrap()
    }

    fn keyed(k: &str, n: i64) -> PluginPayload {
        Value::Object(vec![
            ("k".into(), Value::String(k.into())),
            ("n".into(), Value::I64(n)),
        ])
        .into_payload()
        .unwrap()
    }

    #[test]
    fn timers_run_on_timer_per_group() {
        // counts per group; a timer from the first event outputs the count
        let mut a = with_timer(
            "if not state then set_timer('flush', payload.n) end
             return (state or 0) + 1",
            "return nil, { key = key, n = state }",
        );
        a.process_at(&keyed("a", 1_000), Some(&meta("1")), 0)
            .unwrap();
        a.process_at(&keyed("a", 9_999), Some(&meta("2")), 0)
            .unwrap();
        a.process_at(&keyed("b", 2_000), Some(&meta("3")), 0)
            .unwrap();
        assert_eq!(a.close_due(999).unwrap(), 0);
        assert_eq!(a.close_due(1_500).unwrap(), 1);
        let out = pending(&mut a);
        assert_eq!(field(&out[0], "key"), Some(Value::String("a".into())));
        assert_eq!(field(&out[0], "n"), Some(Value::I64(2)));
        // the state went with nil; a new event starts over and sets a new timer
        a.process_at(&keyed("a", 3_000), Some(&meta("4")), 0)
            .unwrap();
        assert_eq!(a.close_due(5_000).unwrap(), 2);
        let mut out: Vec<_> = pending(&mut a).iter().map(|v| field(v, "n")).collect();
        out.sort_by_key(|v| format!("{v:?}"));
        assert_eq!(out, [Some(Value::I64(1)), Some(Value::I64(1))]);
    }

    #[test]
    fn timers_and_outputs_stay_in_their_slot() {
        // group a's events come in slot 1, b's in slot 2
        let mut a = with_timer(
            "if not state then set_timer('flush', payload.n) end
             emit_after(0, { key = key, n = 0 })
             return (state or 0) + 1",
            "return nil, { key = key, n = state }",
        );
        a.process_in(&keyed("a", 1_000), Some(&meta("1")), 0, Some(1))
            .unwrap();
        a.process_in(&keyed("b", 1_000), Some(&meta("2")), 0, Some(2))
            .unwrap();
        // without a slot (no SLOTS) nothing of theirs is seen
        assert_eq!(a.close_due(5_000).unwrap(), 0);
        assert!(a.pending(now_ms(), 10).unwrap().is_empty());
        // each slot's timer fires there only
        assert_eq!(a.close_due_in(5_000, Some(1)).unwrap(), 1);
        let keys = |slot| {
            a.pending_in(now_ms(), 10, slot)
                .unwrap()
                .iter()
                .map(|(_, p)| field(&Value::from_payload(p), "key"))
                .collect::<Vec<_>>()
        };
        let a1 = keys(Some(1));
        assert_eq!(a1.len(), 2, "the scheduled output and the timer's");
        assert!(a1.iter().all(|k| *k == Some(Value::String("a".into()))));
        assert_eq!(keys(Some(2)), [Some(Value::String("b".into()))]);
        assert_eq!(a.close_due_in(5_000, Some(2)).unwrap(), 1);
        let sent: Vec<String> = a
            .pending_in(now_ms(), 10, Some(1))
            .unwrap()
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        a.sent_in(&sent, Some(1)).unwrap();
        assert!(a.pending_in(now_ms(), 10, Some(1)).unwrap().is_empty());
        assert_eq!(a.pending_in(now_ms(), 10, Some(2)).unwrap().len(), 2);
    }

    #[test]
    fn timers_can_be_replaced_and_cleared() {
        let mut a = with_timer(
            "if payload.n < 0 then clear_timer('t') else set_timer('t', payload.n) end
             return 1",
            "return 1, { key = key, n = time }",
        );
        a.process_at(&keyed("a", 1_000), None, 0).unwrap();
        a.process_at(&keyed("a", 5_000), None, 0).unwrap(); // replaces it
        assert_eq!(a.close_due(2_000).unwrap(), 0);
        assert_eq!(a.close_due(5_000).unwrap(), 1);
        assert_eq!(field(&pending(&mut a)[0], "n"), Some(Value::I64(5_000)));
        a.process_at(&keyed("a", 6_000), None, 0).unwrap();
        a.process_at(&keyed("a", -1), None, 0).unwrap();
        assert_eq!(a.close_due(10_000).unwrap(), 0);
        // checks
        for (step, error) in [
            ("set_timer('a:b', 1)", "name"),
            ("set_timer('', 1)", "name"),
        ] {
            let mut a = with_timer(step, "return nil");
            let e = a.process_at(&keyed("a", 1), None, 0).unwrap_err();
            assert!(e.contains(error), "{step}: {e}");
        }
        let mut a = plain("set_timer('t', 1)", Grouping::All);
        let e = a.process_at(&n_payload(1), None, 0).unwrap_err();
        assert!(e.contains("need an on_timer"), "{e}");
    }

    #[test]
    fn whole_payloads_can_be_the_key() {
        let mut a = plain(
            "local n = (state or 0) + 1
             return n, { n = n }",
            Grouping::Payload,
        );
        let n =
            |a: &mut Accumulator, v: i64| n_of(&a.process_at(&n_payload(v), None, 0).unwrap()[0]);
        assert_eq!(n(&mut a, 7), Value::I64(1));
        assert_eq!(n(&mut a, 7), Value::I64(2));
        assert_eq!(n(&mut a, 8), Value::I64(1));
    }

    #[test]
    fn nil_state_forgets_the_key() {
        let output = parse_json(r#"{"fields": [{"key": "n", "type": "I64"}]}"#).unwrap();
        let mut a = Accumulator::new(
            Code {
                init: None,
                step: "local n = (state or 0) + 1
                       if n == 3 then return nil, { n = n } end
                       return n",
                finish: None,
                on_timer: None,
            },
            None,
            Window::None { idle_ttl: None },
            output,
            LateClose::Run,
            Limits::default(),
            Store::memory(StateSettings::default()).unwrap(),
        )
        .unwrap();
        for _ in 0..2 {
            assert!(a.process_at(&input("x", 0.0), None, 0).unwrap().is_empty());
        }
        let out = a.process_at(&input("x", 0.0), None, 0).unwrap();
        assert_eq!(n_of(&out[0]), Value::I64(3));
        // forgotten: counting starts over
        a.process_at(&input("x", 0.0), None, 0).unwrap();
        assert!(a.get(&state_key(0, "")).unwrap() == Some(Value::I64(1)));
    }

    #[test]
    fn a_failing_step_changes_nothing() {
        let output = parse_json(r#"{"fields": [{"key": "n", "type": "I64"}]}"#).unwrap();
        let mut a = Accumulator::new(
            Code {
                init: None,
                step: "if payload.v > 10 then error('too big') end return (state or 0) + 1",
                finish: None,
                on_timer: None,
            },
            None,
            Window::Tumbling { size: 1_000 },
            output,
            LateClose::Run,
            Limits::default(),
            Store::memory(StateSettings::default()).unwrap(),
        )
        .unwrap();
        assert!(
            a.process_at(&input("x", 99.0), Some(&meta("e1")), 100)
                .unwrap_err()
                .contains("too big")
        );
        // no state, no timer was left behind
        assert_eq!(a.close_due(10_000).unwrap(), 0);
    }
}

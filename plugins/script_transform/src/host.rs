//! What scripts get besides the sandbox's standard libraries: the state
//! functions (`load`, `store`, `delete`), `time.now()`, and `log.info` /
//! `log.warn` (rate-limited). Shared with the accumulator.

use crate::store::{CommitError, Store, Writes, parse_duration_ms};
use flwrs_plugin::plugin::trace;
use flwrs_plugin::schema::payload::PluginPayload;
use flwrs_types::lua::mlua::{self, Lua, Table};
use flwrs_types::lua::{self, LogLevel};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The store and the current input's changes, shared with the host functions.
pub struct State {
    pub store: Store,
    pub writes: Writes,
}

pub type SharedState = Arc<Mutex<State>>;

/// One input, exactly once: a redelivery (an `event_id` already committed)
/// gets the stored outputs and `run` isn't called; otherwise `run` computes
/// the outputs with its changes in `writes`, and both are committed at once.
/// If another delivery committed the event meanwhile, its outputs stand and
/// this one's changes are dropped. An error leaves the state as it was.
///
/// An input that neither read nor changed the state commits nothing (a
/// commit per event would be most of a stateless script's cost): its
/// redelivery runs `run` again.
pub fn process_once(
    state: &SharedState,
    event_id: Option<&str>,
    run: impl FnOnce() -> Result<Vec<PluginPayload>, String>,
) -> Result<Vec<PluginPayload>, String> {
    if let Some(id) = event_id
        && let Some(outputs) = state.lock().store.applied(id)?
    {
        log::debug!("event {id} was already applied: sending its outputs again");
        return Ok(outputs);
    }
    {
        let mut guard = state.lock();
        guard.writes.clear();
        guard.store.start_input();
    }
    let result = trace::span("run script").run_sync(run);
    let mut guard = state.lock();
    let State { store, writes } = &mut *guard;
    let committed = match result {
        Ok(outputs) if !store.used() => Ok(outputs),
        Ok(outputs) => match store.commit(writes, event_id, &outputs) {
            Ok(()) => Ok(outputs),
            Err(CommitError::AlreadyApplied) => {
                let id = event_id.unwrap_or_default();
                log::debug!("event {id} was applied by another delivery: sending its outputs");
                Ok(store.applied(id)?.unwrap_or_default())
            }
            Err(e) => Err(e.into()),
        },
        Err(e) => Err(e),
    };
    writes.clear();
    committed
}

fn runtime_error(e: String) -> mlua::Error {
    mlua::Error::runtime(e)
}

/// Installs `load(key)`, `store(key, value [, {ttl = "10m"}])` and
/// `delete(key)`.
pub fn install_state(lua: &Lua, globals: &Table, state: SharedState) -> mlua::Result<()> {
    let s = state.clone();
    globals.raw_set(
        "load",
        lua.create_function(move |lua, key: String| {
            let guard = s.lock();
            let value = guard
                .store
                .get(&guard.writes, &key)
                .map_err(runtime_error)?;
            drop(guard);
            match value {
                Some(v) => lua::plain_lua(lua, &v),
                None => Ok(mlua::Value::Nil),
            }
        })?,
    )?;
    let s = state.clone();
    globals.raw_set(
        "store",
        lua.create_function(
            move |_, (key, value, opts): (String, mlua::Value, Option<Table>)| {
                let ttl = match opts {
                    None => None,
                    Some(opts) => match opts.raw_get::<Option<String>>("ttl")? {
                        None => None,
                        Some(text) => Some(
                            parse_duration_ms(&text)
                                .map_err(|e| runtime_error(format!("store: ttl {e}")))?,
                        ),
                    },
                };
                if value.is_nil() {
                    return Err(runtime_error(
                        "store: the value is nil (use delete to remove a key)".into(),
                    ));
                }
                let value = lua::from_lua_lossless(value)
                    .map_err(|e| runtime_error(format!("store {key:?}: {e}")))?;
                let mut guard = s.lock();
                let State { store, writes } = &mut *guard;
                store
                    .put(writes, &key, value, ttl)
                    .map_err(|e| runtime_error(format!("store: {e}")))
            },
        )?,
    )?;
    globals.raw_set(
        "delete",
        lua.create_function(move |_, key: String| {
            let mut guard = state.lock();
            let State { store, writes } = &mut *guard;
            store
                .remove(writes, &key)
                .map_err(|e| runtime_error(format!("delete: {e}")))
        })?,
    )?;
    Ok(())
}

/// Installs `time` and `log`. Log lines go to the plugin's log (and so to
/// the hub), at most [`LOG_BURST`] per [`LOG_WINDOW`]; the rest are counted
/// and reported once the window ends.
pub fn install_helpers(lua: &Lua, globals: &Table) -> mlua::Result<()> {
    globals.raw_set("time", lua::time_library(lua)?)?;
    let limiter = Arc::new(Mutex::new(LogLimiter::default()));
    let sink = Arc::new(move |level: LogLevel, text: String| {
        let mut l = limiter.lock();
        if let Some(dropped) = l.allow() {
            if dropped > 0 {
                log::warn!(
                    "script: {dropped} log lines were dropped (more than {LOG_BURST} per {}s)",
                    LOG_WINDOW.as_secs()
                );
            }
            match level {
                LogLevel::Info => log::info!("script: {text}"),
                LogLevel::Warn => log::warn!("script: {text}"),
            }
        }
    });
    globals.raw_set("log", lua::log_library(lua, sink)?)?;
    Ok(())
}

pub const LOG_BURST: u32 = 20;
pub const LOG_WINDOW: Duration = Duration::from_secs(10);

#[derive(Default)]
struct LogLimiter {
    start: Option<Instant>,
    sent: u32,
    dropped: u64,
}

impl LogLimiter {
    /// `Some(dropped since the last allowed line)` if this line may go out.
    fn allow(&mut self) -> Option<u64> {
        let now = Instant::now();
        if self
            .start
            .is_none_or(|s| now.duration_since(s) >= LOG_WINDOW)
        {
            self.start = Some(now);
            self.sent = 0;
        }
        if self.sent < LOG_BURST {
            self.sent += 1;
            Some(std::mem::take(&mut self.dropped))
        } else {
            self.dropped += 1;
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_limiter_counts_what_it_drops() {
        let mut l = LogLimiter::default();
        for _ in 0..LOG_BURST {
            assert_eq!(l.allow(), Some(0));
        }
        assert_eq!(l.allow(), None);
        assert_eq!(l.allow(), None);
        l.start = Some(Instant::now() - LOG_WINDOW);
        assert_eq!(l.allow(), Some(2));
    }

    fn shared() -> SharedState {
        Arc::new(Mutex::new(State {
            store: Store::memory(Default::default()).unwrap(),
            writes: Writes::default(),
        }))
    }

    fn payload(n: i64) -> PluginPayload {
        flwrs_types::value::Value::Object(
            [("n".to_string(), flwrs_types::value::Value::I64(n))].into(),
        )
        .into_payload()
        .unwrap()
    }

    /// One delivery: counts in the state, outputs its count.
    fn deliver(state: &SharedState, id: &str) -> Result<Vec<PluginPayload>, String> {
        process_once(state, Some(id), || {
            let mut guard = state.lock();
            let State { store, writes } = &mut *guard;
            let n = match store.get(writes, "n")? {
                Some(flwrs_types::value::Value::I64(n)) => n,
                _ => 0,
            } + 1;
            store.put(writes, "n", flwrs_types::value::Value::I64(n), None)?;
            Ok(vec![payload(n)])
        })
    }

    fn count(state: &SharedState) -> Option<flwrs_types::value::Value> {
        let guard = state.lock();
        guard.store.get(&Writes::default(), "n").unwrap()
    }

    #[test]
    fn a_redelivery_gets_the_stored_outputs_and_changes_nothing() {
        let state = shared();
        assert_eq!(deliver(&state, "e1").unwrap(), [payload(1)]);
        assert_eq!(
            deliver(&state, "e1").unwrap(),
            [payload(1)],
            "stored outputs"
        );
        assert_eq!(count(&state), Some(flwrs_types::value::Value::I64(1)));
        assert_eq!(deliver(&state, "e2").unwrap(), [payload(2)]);
    }

    #[test]
    fn an_input_that_leaves_the_state_alone_isnt_recorded() {
        let state = shared();
        for run in 1..=2 {
            let outputs = process_once(&state, Some("e1"), || Ok(vec![payload(run)])).unwrap();
            assert_eq!(outputs, [payload(run)], "delivery {run} ran");
        }
        assert_eq!(state.lock().store.applied("e1").unwrap(), None);
    }

    /// What it read may have changed by the time of a redelivery.
    #[test]
    fn an_input_that_only_reads_the_state_is_recorded() {
        let state = shared();
        let read = |id: &str| {
            process_once(&state, Some(id), || {
                let guard = state.lock();
                let n = guard.store.get(&guard.writes, "n")?;
                Ok(vec![payload(n.is_some() as i64)])
            })
            .unwrap()
        };
        assert_eq!(read("e1"), [payload(0)]);
        deliver(&state, "e2").unwrap();
        assert_eq!(read("e1"), [payload(0)], "the stored outputs");
        assert_eq!(read("e3"), [payload(1)]);
    }

    #[test]
    fn another_delivery_committing_first_wins() {
        let state = shared();
        let outputs = process_once(&state, Some("e1"), || {
            // Meanwhile, another delivery of e1 commits (as an instance sharing
            // the state would).
            deliver(&state, "e1")?;
            let mut guard = state.lock();
            let State { store, writes } = &mut *guard;
            store.put(writes, "n", flwrs_types::value::Value::I64(100), None)?;
            Ok(vec![payload(100)])
        })
        .unwrap();
        assert_eq!(outputs, [payload(1)], "the first commit's outputs");
        assert_eq!(
            count(&state),
            Some(flwrs_types::value::Value::I64(1)),
            "this one's changes dropped"
        );
    }
}

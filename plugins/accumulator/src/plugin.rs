//! The SDK's `Transform` around the engine, and the timer task: it closes the
//! windows that ended and sends their outputs, each confirmed by the hub
//! before it leaves the queue (at-least-once). Kept on the server, its state
//! follows a partitioned scene's slots (`SLOTS`): each event's state is its
//! slot's, and the timer task works only on the slots held here.

use crate::engine::Accumulator;
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, TransformError};
use flwrs_plugin::plugin::slots::Slots;
use flwrs_plugin::plugin::trace::SpanKind;
use flwrs_plugin::schema::payload::{PluginPayload, SchemaDefinition};
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::transform::local_sink::LocalSink;
use flwrs_plugin::transform::plugin::Transform;
use flwrs_script_transform::config::OnError;
use flwrs_script_transform::store::{NodeStore, now_ms};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Duration;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// How often windows are checked for closing.
pub const TICK: Duration = Duration::from_millis(100);
/// Window outputs sent per tick at most.
const SEND_BATCH: usize = 100;

pub type Shared = Arc<Mutex<Accumulator>>;

pub struct AccumulatorTransform {
    pub engine: Shared,
    pub input: SchemaDefinition,
    pub output: SchemaDefinition,
    pub on_error: OnError,
    timers: bool,
    /// The `server` or `database` state backend's handle.
    node: Option<Arc<NodeStore>>,
    /// The slots held here (offered with the server's state).
    slots: Option<Slots>,
}

impl AccumulatorTransform {
    pub fn new(
        engine: Accumulator,
        input: SchemaDefinition,
        output: SchemaDefinition,
        on_error: OnError,
        node: Option<Arc<NodeStore>>,
    ) -> Self {
        Self {
            engine: Arc::new(Mutex::new(engine)),
            input,
            output,
            on_error,
            timers: false,
            slots: node
                .as_ref()
                .filter(|n| n.keeps_slots())
                .map(|_| Slots::new()),
            node,
        }
    }
}

impl Transform for AccumulatorTransform {
    fn initialize(
        &mut self,
        plugin_id: String,
        _: LogLevel,
        sink: LocalSink,
    ) -> Result<InitializeRequest, InitializeError> {
        if !self.timers {
            self.timers = true;
            tokio::spawn(run_timers(self.engine.clone(), sink, self.slots.clone()));
        }
        let request = InitializeRequest::new()
            .with_id(plugin_id)
            .with_version(VERSION.to_string())
            .with_in_schema(self.input.clone().into())
            .with_out_schema(self.output.clone().into());
        let request = match &self.slots {
            Some(slots) => request.with_slots(slots.clone()),
            None => request,
        };
        Ok(match &self.node {
            Some(node) => node.attach(request),
            None => request,
        })
    }

    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }

    fn version(&self) -> String {
        VERSION.to_string()
    }

    fn process_event(&mut self, event: InboundEvent) -> Result<Vec<PluginPayload>, TransformError> {
        let result = with_engine(&self.engine, |engine| {
            engine.process_in(
                &event.payload,
                event.metadata.as_ref(),
                now_ms(),
                event.slot,
            )
        });
        match result {
            Ok(outputs) => Ok(outputs),
            Err(e) => flwrs_script_transform::plugin::rejected(e, self.on_error),
        }
    }
}

/// Runs `f` on the engine. The wait for the lock blocks this thread, and
/// whoever holds it may be waiting on the state store, whose own tasks (a
/// database connection's) need a worker: so the runtime is told before the
/// wait, not only in the store's calls, and hands this worker's tasks over.
/// On a single-threaded runtime nothing waits (the state is a local file).
fn with_engine<T>(engine: &Shared, f: impl FnOnce(&mut Accumulator) -> T) -> T {
    let run = || f(&mut engine.lock());
    match tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()) {
        Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(run),
        _ => run(),
    }
}

/// What the timer task works on: each slot held here, or (no slots: the
/// hub didn't enable `SLOTS`) everything.
fn timer_slots(slots: Option<&Slots>) -> Vec<Option<u32>> {
    match slots.map(Slots::held) {
        Some(held) if held.enabled => held.iter().map(Some).collect(),
        _ => vec![None],
    }
}

/// Closes due windows and sends queued outputs, every [`TICK`], slot by slot.
/// A send that fails (disconnected, a NACK) stays queued for the next tick.
async fn run_timers(engine: Shared, sink: LocalSink, slots: Option<Slots>) {
    loop {
        tokio::time::sleep(TICK).await;
        for slot in timer_slots(slots.as_ref()) {
            tick(&engine, &sink, slot).await;
        }
    }
}

async fn tick(engine: &Shared, sink: &LocalSink, slot: Option<u32>) {
    let batch = with_engine(engine, |engine| {
        if let Err(e) = engine.close_due_in(now_ms(), slot) {
            log::warn!("closing windows failed (retried): {e}");
        }
        engine.pending_in(now_ms(), SEND_BATCH, slot)
    });
    let batch = match batch {
        Ok(batch) => batch,
        Err(e) => {
            log::warn!("reading queued window outputs failed: {e}");
            return;
        }
    };
    let mut sent = vec![];
    for (key, payload) in batch {
        // An output no input leads to starts a trace of its own.
        let mut span = sink.begin(SpanKind::Internal, "timer");
        let sink = sink.under(&span);
        let confirmed = match slot {
            Some(slot) => span.run(sink.emit_confirmed_in_slot(slot, payload)).await,
            None => span.run(sink.emit_confirmed(payload)).await,
        };
        match confirmed {
            Ok(()) => sent.push(key),
            Err(e) => {
                log::debug!("a window output wasn't taken yet ({e}); retried");
                break;
            }
        }
    }
    if !sent.is_empty()
        && let Err(e) = with_engine(engine, |engine| engine.sent_in(&sent, slot))
    {
        log::warn!("removing sent window outputs failed (they may be sent again): {e}");
    }
}

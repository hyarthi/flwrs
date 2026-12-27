use crate::plugin::core::{InboundEvent, InitializeRequest};
use crate::plugin::error::{InitializeError, ShutdownError, SinkError};
use crate::plugin::slots::{Claim, SlotRange};
use crate::schema::protocol::log_level::Enum as LogLevel;

/// A plugin that consumes events, e.g. writes them somewhere.
pub trait Sink {
    /// Called once before connecting to the hub. Returns the plugin's
    /// identity and the schema of payloads it accepts.
    fn initialize(
        &mut self,
        plugin_id: String,
        log_level: LogLevel,
    ) -> Result<InitializeRequest, InitializeError>;

    fn shutdown(&mut self) -> Result<(), ShutdownError>;

    /// Called once when the run ends (after the hub's `Shutdown`, or a
    /// rejection), before `shutdown` and the `Exit`: finish asynchronous work
    /// here, e.g. stop a server and let its requests end (what they send
    /// still goes out). The default does nothing. Unlike blocking in
    /// `shutdown`, this works on a single-threaded runtime too.
    #[allow(async_fn_in_trait)]
    async fn drain(&mut self) {}

    /// Called once when the hub's `Shutdown` arrives, before the runner
    /// finishes the events it has (then [`Sink::shutdown`] follows). A sink
    /// whose `consume_event` can wait a long time (e.g. for a subscriber to
    /// take the event) should make those calls return soon, e.g. with a
    /// retryable error: the hub delivers the events again on the next run,
    /// and the stop isn't held up until the hub's grace period runs out.
    /// The default does nothing.
    fn shutdown_started(&self) {}

    fn version(&self) -> String;

    /// `SLOTS` (offered with `InitializeRequest::with_slots`): the hub
    /// claimed slots for this plugin here, before any of their events. Load
    /// what's kept for them, if anything. The default does nothing.
    #[allow(async_fn_in_trait)]
    async fn claim_slots(&self, claim: Claim) {
        let _ = claim;
    }

    /// `SLOTS`: the hub moves these slots elsewhere. Every event of them
    /// received before is done; save what's kept in memory for them and let
    /// it go. The runner answers the hub when this returns. The default does
    /// nothing.
    #[allow(async_fn_in_trait)]
    async fn release_slots(&self, ranges: &[SlotRange]) {
        let _ = ranges;
    }

    /// Handles one event. The event is acknowledged to the hub when the
    /// future returns `Ok`, so finish the work (e.g. wait for the response)
    /// before returning. An error is logged and the event is rejected: the
    /// hub delivers it again later if the error is [`SinkError::retryable`],
    /// and gives up on it otherwise. The sink keeps running either way.
    ///
    /// The runner handles up to
    /// [`SinkRunnerConfig::max_concurrent`](crate::sink::runner::SinkRunnerConfig::max_concurrent)
    /// events at once (1 by default: one at a time, in order), so this takes
    /// `&self`; keep mutable state behind a `Mutex` or similar. If the
    /// connection drops, unfinished calls are cancelled (the future is
    /// dropped) and the hub delivers those events again.
    ///
    /// The hub may deliver an event more than once (after a crash, a
    /// reconnect or a retry): `event.attempt > 1` says it may be a duplicate,
    /// and `event.metadata.event_id` identifies it.
    #[allow(async_fn_in_trait)]
    async fn consume_event(&self, event: InboundEvent) -> Result<(), SinkError>;
}

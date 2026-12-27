use crate::plugin::core::InitializeRequest;
use crate::plugin::error::{InitializeError, ShutdownError, SourceError};
use crate::plugin::slots::{Claim, SlotRange};
use crate::schema::protocol::log_level::Enum as LogLevel;
use crate::source::local_sink::LocalSink;

/// A plugin that produces events, e.g. a trigger, a poller or a listener.
pub trait Source {
    /// Called once after connecting to the hub. Keep `sink` to emit events
    /// from [`Source::run`]. Returns the plugin's identity and output schema.
    fn initialize(
        &mut self,
        plugin_id: String,
        log_level: LogLevel,
        sink: LocalSink,
    ) -> Result<InitializeRequest, InitializeError>;

    /// Called after `run` has been stopped.
    fn shutdown(&mut self) -> Result<(), ShutdownError>;

    /// Called once when the run ends (after the hub's `Shutdown`, or a
    /// rejection), before `shutdown` and the `Exit`: finish asynchronous work
    /// here, e.g. stop a server and let its requests end (what they send
    /// still goes out). The default does nothing. Unlike blocking in
    /// `shutdown`, this works on a single-threaded runtime too.
    #[allow(async_fn_in_trait)]
    async fn drain(&mut self) {}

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

    /// Produces events. The future is dropped when the hub asks for shutdown.
    /// Return `Ok` when the source is exhausted; an `Err` is reported to the
    /// hub and `run` is restarted after a short delay.
    #[allow(async_fn_in_trait)]
    async fn run(&self) -> Result<(), SourceError>;
}

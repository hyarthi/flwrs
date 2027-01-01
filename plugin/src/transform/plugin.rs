use crate::plugin::core::{InboundEvent, InitializeRequest};
use crate::plugin::error::{InitializeError, ShutdownError, TransformError};
use crate::plugin::slots::{Claim, SlotRange};
use crate::schema::payload::PluginPayload;
use crate::schema::protocol::log_level::Enum as LogLevel;
use crate::transform::local_sink::LocalSink;
use std::sync::Arc;

/// Handles one event, on any thread ([`Transform::handler`]).
pub type Handler =
    Arc<dyn Fn(InboundEvent) -> Result<Vec<PluginPayload>, TransformError> + Send + Sync>;

/// A plugin that turns incoming events into outgoing ones.
pub trait Transform {
    /// Called once before connecting to the hub. Returns the plugin's
    /// identity and its input and output schemas.
    fn initialize(
        &mut self,
        plugin_id: String,
        log_level: LogLevel,
        sink: LocalSink,
    ) -> Result<InitializeRequest, InitializeError>;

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
    async fn claim_slots(&mut self, claim: Claim) {
        let _ = claim;
    }

    /// `SLOTS`: the hub moves these slots elsewhere. Every event of them
    /// received before is done; save what's kept in memory for them and let
    /// it go. The runner answers the hub when this returns. The default does
    /// nothing.
    #[allow(async_fn_in_trait)]
    async fn release_slots(&mut self, ranges: &[SlotRange]) {
        let _ = ranges;
    }

    /// For a transform whose events have nothing to do with each other: what
    /// handles one, in place of [`Self::process_event`], on several threads at
    /// once (`TransformRunnerConfig::max_concurrent`). Outputs still go out in
    /// the order of their inputs. Handing an event to another thread has its
    /// price: it pays off from about 0.1 ms of work each. Asked for once, after `initialize`. The
    /// default, `None`: one event at a time.
    fn handler(&self) -> Option<Handler> {
        None
    }

    /// Processes one event and returns its outputs: none (to filter it out),
    /// one, or several. The runner sends them to the hub tied to this input,
    /// so they continue its trace, then acknowledges the input.
    ///
    /// An error is logged and the input is rejected: the hub delivers it
    /// again later if the error is [`TransformError::retryable`], and gives
    /// up on it otherwise. The transform keeps running either way.
    fn process_event(&mut self, event: InboundEvent) -> Result<Vec<PluginPayload>, TransformError>;
}

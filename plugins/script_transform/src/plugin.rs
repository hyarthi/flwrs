//! The SDK's `Transform`, around the engine.

use crate::config::OnError;
use crate::engine::Engine;
use crate::store::{NodeStore, UNAVAILABLE};
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, TransformError};
use flwrs_plugin::plugin::slots::Slots;
use flwrs_plugin::schema::payload::{PluginPayload, SchemaDefinition};
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::transform::local_sink::LocalSink;
use flwrs_plugin::transform::plugin::Transform;
use std::sync::Arc;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct ScriptTransform {
    pub engine: Engine,
    pub input: SchemaDefinition,
    pub output: SchemaDefinition,
    pub on_error: OnError,
    /// The `server` or `database` state backend's handle.
    pub node: Option<Arc<NodeStore>>,
}

/// What an event the plugin couldn't process becomes: a store that didn't
/// answer is always retried; else `on_error` says.
pub fn rejected(e: String, on_error: OnError) -> Result<Vec<PluginPayload>, TransformError> {
    if e.contains(UNAVAILABLE) {
        return Err(TransformError::retryable(e));
    }
    match on_error {
        OnError::Nack => Err(TransformError::new(e)),
        OnError::NackRetry => Err(TransformError::retryable(e)),
        OnError::Drop => {
            log::warn!("dropped an event the script failed on: {e}");
            Ok(vec![])
        }
    }
}

impl Transform for ScriptTransform {
    fn initialize(
        &mut self,
        plugin_id: String,
        _: LogLevel,
        _: LocalSink,
    ) -> Result<InitializeRequest, InitializeError> {
        let request = InitializeRequest::new()
            .with_id(plugin_id)
            .with_version(VERSION.to_string())
            .with_in_schema(self.input.clone().into())
            .with_out_schema(self.output.clone().into());
        Ok(match &self.node {
            // Kept on the server, its state follows the slots of a
            // partitioned scene (`SLOTS`): each event's requests name its
            // slot. Nothing is kept here, so its slot hooks do nothing.
            Some(node) if node.keeps_slots() => node.attach(request).with_slots(Slots::new()),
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
        match self
            .engine
            .process_in(&event.payload, event.metadata.as_ref(), event.slot)
        {
            Ok(outputs) => Ok(outputs),
            Err(e) => rejected(e, self.on_error),
        }
    }
}

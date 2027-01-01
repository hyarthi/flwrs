//! The SDK's `Transform`, around the engine. Blobs are read and made
//! through the hub in place (`block_in_place`: the runtime has at least two
//! threads).

use crate::blobs::Hub;
use crate::engine::{Engine, Outcome};
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, TransformError};
use flwrs_plugin::schema::payload::{PluginPayload, SchemaDefinition};
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::transform::local_sink::LocalSink;
use flwrs_plugin::transform::plugin::{Handler, Transform};
use std::sync::Arc;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct Crypto {
    pub engine: Arc<Engine>,
    pub input: SchemaDefinition,
    pub output: SchemaDefinition,
    /// The hub's blob store (set in `initialize`).
    pub blobs: Hub,
}

impl Transform for Crypto {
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
        self.blobs = Hub(request.blobs());
        Ok(request)
    }

    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }

    fn version(&self) -> String {
        VERSION.to_string()
    }

    fn process_event(&mut self, event: InboundEvent) -> Result<Vec<PluginPayload>, TransformError> {
        handle(&self.engine, &self.blobs, event)
    }

    fn handler(&self) -> Option<Handler> {
        let engine = self.engine.clone();
        let blobs = self.blobs.clone();
        Some(Arc::new(move |event| handle(&engine, &blobs, event)))
    }
}

/// One event, on its own: several may be handled at once.
fn handle(
    engine: &Engine,
    blobs: &Hub,
    event: InboundEvent,
) -> Result<Vec<PluginPayload>, TransformError> {
    match engine.process(&event.payload, blobs) {
        Outcome::Out(p) => Ok(vec![p]),
        Outcome::Dropped(why) => {
            log::warn!("dropped: {why}");
            Ok(vec![])
        }
        Outcome::Refused(why) => Err(TransformError::new(why)),
        Outcome::Retry(why) => Err(TransformError::retryable(why)),
    }
}

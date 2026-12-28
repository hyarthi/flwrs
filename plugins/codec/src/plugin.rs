//! The SDK's `Transform`, around the engine.

use crate::blobs::Hub;
use crate::engine::Engine;
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, TransformError};
use flwrs_plugin::schema::payload::{PluginPayload, SchemaDefinition};
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::transform::local_sink::LocalSink;
use flwrs_plugin::transform::plugin::Transform;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct Codec {
    pub engine: Engine,
    pub input: SchemaDefinition,
    pub output: SchemaDefinition,
}

impl Transform for Codec {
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
        // Blob references are read and made through the hub, in place
        // (`block_in_place`: the runtime has at least two threads).
        self.engine.set_blobs(Box::new(Hub(request.blobs())));
        Ok(request)
    }

    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }

    fn version(&self) -> String {
        VERSION.to_string()
    }

    fn process_event(&mut self, event: InboundEvent) -> Result<Vec<PluginPayload>, TransformError> {
        match self.engine.process(&event.payload) {
            Ok(outcome) => {
                for why in &outcome.dropped {
                    log::warn!("dropped: {why}");
                }
                Ok(outcome.outputs)
            }
            Err(e) if e.retry => Err(TransformError::retryable(e.message)),
            Err(e) => Err(TransformError::new(e.message)),
        }
    }
}

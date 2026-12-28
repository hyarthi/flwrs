//! The `Transform`: each event through the engine, on the runtime's thread
//! (`block_in_place` + the runtime's handle: the plugin runs on a
//! multi-threaded runtime of at least 2 threads).

use crate::engine::{Engine, Meta, Outcome};
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, TransformError};
use flwrs_plugin::schema::payload::{PluginPayload, SchemaDefinition};
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::transform::local_sink::LocalSink;
use flwrs_plugin::transform::plugin::Transform;
use flwrs_types::value::Value;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct FileOps {
    pub engine: Engine,
    pub input: SchemaDefinition,
    pub output: SchemaDefinition,
}

impl Transform for FileOps {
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
        // Blobs: `write` from a BLOB_REF, `read` with `binary_as: blob`.
        self.engine.set_blobs(request.blobs());
        Ok(request)
    }

    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }

    fn version(&self) -> String {
        VERSION.to_string()
    }

    fn process_event(&mut self, event: InboundEvent) -> Result<Vec<PluginPayload>, TransformError> {
        let payload = Value::from_payload(&event.payload);
        let m = event.metadata.as_ref();
        let meta = Meta {
            event_id: m.map_or("", |m| m.event_id.as_str()),
            trace_id: m.map_or("", |m| m.trace_id.as_str()),
            create_time: m
                .and_then(|m| m.create_time.as_ref())
                .and_then(|t| jiff::Timestamp::new(t.seconds, t.nanos).ok()),
        };
        let handle = tokio::runtime::Handle::current();
        let engine = &mut self.engine;
        let outcome =
            tokio::task::block_in_place(|| handle.block_on(engine.process(payload, meta)));
        match outcome {
            Outcome::Out(p) => Ok(vec![p]),
            Outcome::Dropped(_) => Ok(vec![]),
            Outcome::Refused {
                message,
                retry: true,
            } => Err(TransformError::retryable(message)),
            Outcome::Refused { message, .. } => Err(TransformError::new(message)),
        }
    }
}

//! The `Transform`: each event through the engine, on the runtime's thread
//! (`block_in_place` on a multi-threaded runtime: a Redis round trip or a
//! SQLite commit blocks).

use crate::engine::{Engine, Outcome};
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, TransformError};
use flwrs_plugin::plugin::slots::Slots;
use flwrs_plugin::schema::payload::{PluginPayload, SchemaDefinition};
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::transform::local_sink::LocalSink;
use flwrs_plugin::transform::plugin::Transform;
use flwrs_types::value::Value;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct Kv {
    pub engine: Engine,
    pub input: SchemaDefinition,
    pub output: SchemaDefinition,
    /// The server and database backends' handle (what the hub is asked
    /// for: the state, or the ownership epoch).
    pub node: Option<std::sync::Arc<flwrs_plugin_kit::state::node::NodeStore>>,
}

impl Transform for Kv {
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
            // Kept on the server, its keys follow the slots of a node that
            // several instances run (`SLOTS`); nothing is kept here.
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
        let event_id = event
            .metadata
            .as_ref()
            .map(|m| m.event_id.clone())
            .unwrap_or_default();
        let slot = event.slot;
        let payload = Value::from_payload(&event.payload);
        let run = || self.engine.process_in(payload, &event_id, slot);
        let outcome = match tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()) {
            Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(run),
            _ => run(),
        };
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

//! The SDK's `Sink`, around the engine: each event acknowledged once it's
//! sent (by the mode's rules), NACKed retryable when it may go later.

use crate::engine::{Engine, Failure};
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SinkError};
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::sink::plugin::Sink;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct NatsSink {
    pub engine: Engine,
    pub in_schema: SchemaDefinition,
}

impl Sink for NatsSink {
    fn initialize(
        &mut self,
        plugin_id: String,
        _: LogLevel,
    ) -> Result<InitializeRequest, InitializeError> {
        let request = InitializeRequest::new()
            .with_id(plugin_id)
            .with_version(VERSION.to_string())
            .with_in_schema(self.in_schema.clone().into());
        self.engine.set_blobs(request.blobs());
        Ok(request)
    }

    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }

    fn version(&self) -> String {
        VERSION.to_string()
    }

    async fn consume_event(&self, event: InboundEvent) -> Result<(), SinkError> {
        let id = event
            .metadata
            .as_ref()
            .map(|m| m.event_id.as_str())
            .unwrap_or_default();
        self.engine
            .deliver(id, &event.payload)
            .await
            .map_err(|Failure { message, retry }| match retry {
                true => SinkError::retryable(message),
                false => SinkError::new(message),
            })
    }
}

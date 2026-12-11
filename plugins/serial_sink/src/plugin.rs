//! The serial sink as an SDK `Sink`: each event a command, acknowledged once
//! its exchange ends.

use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SinkError};
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::sink::plugin::Sink;
use flwrs_plugin_kit::serial::commander::{Commander, Done};
use flwrs_plugin_kit::serial::packet::hex;
use std::sync::Arc;

pub struct SerialSink {
    pub commander: Arc<Commander>,
    pub in_schema: SchemaDefinition,
}

impl Sink for SerialSink {
    fn initialize(
        &mut self,
        plugin_id: String,
        _: LogLevel,
    ) -> Result<InitializeRequest, InitializeError> {
        Ok(InitializeRequest::new()
            .with_id(plugin_id)
            .with_version(self.version())
            .with_in_schema(self.in_schema.clone().into()))
    }

    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        self.commander.link.stop();
        Ok(())
    }

    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").into()
    }

    async fn consume_event(&self, event: InboundEvent) -> Result<(), SinkError> {
        match self.commander.run_async(event).await {
            Ok(Done::Exchanged { command, exchanged }) => {
                if log::log_enabled!(log::Level::Debug) {
                    let replies: Vec<String> =
                        exchanged.replies.iter().map(|r| hex(&r.bytes)).collect();
                    log::debug!(
                        "{}: wrote {}; reply {}",
                        command.event.name.as_deref().unwrap_or("raw command"),
                        hex(&command.bytes),
                        if replies.is_empty() {
                            "-".into()
                        } else {
                            replies.join(" | ")
                        }
                    );
                }
                Ok(())
            }
            Ok(Done::Skipped) => Ok(()),
            Err(f) if f.retry => Err(SinkError::retryable(f.message)),
            Err(f) => Err(SinkError::new(f.message)),
        }
    }
}

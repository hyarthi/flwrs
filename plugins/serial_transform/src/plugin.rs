//! The serial transform as an SDK `Transform`: each input a command, its
//! replies the outputs; a task sends the link's events of messages nobody
//! asked for (new traces).

use crate::RAW_COMMAND;
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, TransformError};
use flwrs_plugin::plugin::trace::SpanKind;
use flwrs_plugin::schema::payload::{PluginPayload, SchemaDefinition};
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::transform::local_sink::LocalSink;
use flwrs_plugin::transform::plugin::Transform;
use flwrs_plugin_kit::serial::commander::{Commander, Done};
use flwrs_plugin_kit::serial::event::Shape;
use std::sync::Arc;
use std::time::Duration;

pub struct SerialTransform {
    pub commander: Arc<Commander>,
    pub shape: Shape,
    pub in_schema: SchemaDefinition,
    pub out_schema: SchemaDefinition,
    unsolicited: Option<tokio::task::JoinHandle<()>>,
}

impl SerialTransform {
    pub fn new(
        commander: Arc<Commander>,
        shape: Shape,
        in_schema: SchemaDefinition,
        out_schema: SchemaDefinition,
    ) -> Self {
        Self {
            commander,
            shape,
            in_schema,
            out_schema,
            unsolicited: None,
        }
    }
}

/// Sends the queue's events in order, each leaving the queue once sent.
async fn send_unsolicited(commander: Arc<Commander>, sink: LocalSink) {
    let queue = commander.link.queue().clone();
    loop {
        let (seq, event) = queue.front().await;
        let mut span = sink.begin(SpanKind::Consumer, "receive");
        let traced = sink.under(&span);
        match span.run(traced.emit(event)).await {
            Ok(()) => queue.done(seq),
            Err(e) => {
                log::debug!(
                    "an event of a message nobody asked for wasn't sent: {e}; trying again"
                );
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

impl Transform for SerialTransform {
    fn initialize(
        &mut self,
        plugin_id: String,
        _: LogLevel,
        sink: LocalSink,
    ) -> Result<InitializeRequest, InitializeError> {
        if let Some(old) = self.unsolicited.take() {
            old.abort();
        }
        self.unsolicited = Some(tokio::spawn(send_unsolicited(self.commander.clone(), sink)));
        Ok(InitializeRequest::new()
            .with_id(plugin_id)
            .with_version(self.version())
            .with_in_schema(self.in_schema.clone().into())
            .with_out_schema(self.out_schema.clone().into()))
    }

    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        if let Some(task) = self.unsolicited.take() {
            task.abort();
        }
        self.commander.link.stop();
        Ok(())
    }

    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").into()
    }

    /// Blocks for the exchange (the SDK's transforms are synchronous): in
    /// place on a multi-threaded runtime, so the plugin's other tasks run on.
    fn process_event(&mut self, event: InboundEvent) -> Result<Vec<PluginPayload>, TransformError> {
        match self.commander.run_in_place(&event) {
            Ok(Done::Exchanged { command, exchanged }) => {
                let name = command.event.name.as_deref().unwrap_or(RAW_COMMAND);
                let packet = &self.commander.packet;
                Ok(exchanged
                    .replies
                    .iter()
                    .map(|reply| reply.payload(packet, self.shape, Some(name)))
                    .collect())
            }
            Ok(Done::Skipped) => Ok(Vec::new()),
            Err(f) if f.retry => Err(TransformError::retryable(f.message)),
            Err(f) => Err(TransformError::new(f.message)),
        }
    }
}

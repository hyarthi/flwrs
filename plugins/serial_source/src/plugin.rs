//! The serial source as an SDK `Source`: sends the link's queued events.

use flwrs_plugin::plugin::core::InitializeRequest;
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SourceError};
use flwrs_plugin::plugin::trace::SpanKind;
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::source::local_sink::LocalSink;
use flwrs_plugin::source::plugin::Source;
use flwrs_plugin_kit::serial::link::{Link, Queue};
use std::sync::Arc;

pub struct SerialSource {
    pub queue: Arc<Queue>,
    pub out_schema: SchemaDefinition,
    pub link: Option<Link>,
    pub sink: Option<LocalSink>,
}

impl SerialSource {
    pub fn new(link: Link, out_schema: SchemaDefinition) -> Self {
        Self {
            queue: link.queue().clone(),
            out_schema,
            link: Some(link),
            sink: None,
        }
    }
}

impl Source for SerialSource {
    fn initialize(
        &mut self,
        plugin_id: String,
        _: LogLevel,
        sink: LocalSink,
    ) -> Result<InitializeRequest, InitializeError> {
        self.sink = Some(sink);
        Ok(InitializeRequest::new()
            .with_id(plugin_id)
            .with_version(self.version())
            .with_out_schema(self.out_schema.clone().into()))
    }

    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        if let Some(link) = self.link.take() {
            link.stop();
        }
        Ok(())
    }

    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").into()
    }

    /// Sends queued events in order. An event leaves the queue only once
    /// it's sent, so one whose send was cut short (a lost connection) goes
    /// again after the reconnect.
    async fn run(&self) -> Result<(), SourceError> {
        let sink = self
            .sink
            .as_ref()
            .ok_or_else(|| SourceError::new("run before initialize"))?;
        loop {
            let (seq, event) = self.queue.front().await;
            let mut span = sink.begin(SpanKind::Consumer, "receive", None);
            let sink = sink.under(&span);
            span.run(sink.emit(event)).await?;
            self.queue.done(seq);
        }
    }
}

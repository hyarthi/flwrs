//! The SDK's `Source`, around the engine.

use crate::engine::{Engine, Output, Ticket};
use flwrs_plugin::plugin::core::InitializeRequest;
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SourceError};
use flwrs_plugin::plugin::trace::SpanKind;
use flwrs_plugin::schema::payload::{PluginPayload, field_value::Value};
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::source::local_sink::LocalSink;
use flwrs_plugin::source::plugin::Source;
use std::sync::OnceLock;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct FileSource {
    pub engine: Engine,
    pub sink: OnceLock<LocalSink>,
    /// The node's state store (`server`, `database`): what the hub is asked
    /// for (the state, or the ownership epoch).
    pub node: Option<std::sync::Arc<flwrs_plugin_kit::state::node::NodeStore>>,
    /// Its slots (the engine reads them to split the files by slot).
    pub slots: flwrs_plugin::plugin::slots::Slots,
}

struct Hub<'a>(&'a LocalSink);

impl Output for Hub<'_> {
    async fn send(
        &self,
        payload: PluginPayload,
        since: std::time::SystemTime,
    ) -> Result<Ticket, SourceError> {
        let mut span = self.0.begin(SpanKind::Client, "read", None).since(since);
        if span.is_recorded()
            && let Some(Value::String(path)) = payload
                .fields
                .iter()
                .find(|f| f.key == "path")
                .and_then(|f| f.value.as_ref())
                .and_then(|v| v.value.as_ref())
        {
            span.set("file.path", path);
        }
        let sink = self.0.under(&span);
        span.end();
        let confirmation = sink.emit_tracked(payload).await?;
        Ok(Box::pin(confirmation.confirmed()))
    }
}

impl Source for FileSource {
    fn initialize(
        &mut self,
        plugin_id: String,
        _: LogLevel,
        sink: LocalSink,
    ) -> Result<InitializeRequest, InitializeError> {
        let _ = self.sink.set(sink);
        let request = InitializeRequest::new()
            .with_id(plugin_id)
            .with_version(VERSION.to_string())
            .with_out_schema(self.engine.out_schema().clone().into())
            .with_slots(self.slots.clone());
        // Content as blobs (`binary_as: blob`) is made through the hub.
        self.engine.set_blobs(request.blobs());
        Ok(match &self.node {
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

    async fn run(&self) -> Result<(), SourceError> {
        let sink = self
            .sink
            .get()
            .ok_or_else(|| SourceError::new("not initialized"))?;
        self.engine.run(&Hub(sink)).await
    }
}

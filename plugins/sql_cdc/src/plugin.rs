//! The SDK's `Source`, around the engine.

use crate::engine::{Engine, Output, Ticket};
use flwrs_plugin::plugin::core::InitializeRequest;
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SourceError};
use flwrs_plugin::plugin::slots::Slots;
use flwrs_plugin::plugin::trace::SpanKind;
use flwrs_plugin::schema::payload::{PluginPayload, field_value::Value};
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::source::local_sink::LocalSink;
use flwrs_plugin::source::plugin::Source;
use std::sync::OnceLock;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct SqlCdc {
    pub engine: Engine,
    pub sink: OnceLock<LocalSink>,
    /// The node's state store (`server`, `database`): what the hub is asked
    /// for (the state, or the ownership epoch).
    pub node: Option<std::sync::Arc<flwrs_plugin_kit::state::node::NodeStore>>,
}

struct Hub<'a>(&'a LocalSink);

impl Output for Hub<'_> {
    async fn send(&self, payload: PluginPayload) -> Result<Ticket, SourceError> {
        let mut span = self.0.begin(SpanKind::Consumer, "change", None);
        if span.is_recorded() {
            for (field, attribute) in [
                ("op", "db.operation.name"),
                ("schema", "db.namespace"),
                ("table", "db.collection.name"),
            ] {
                let value = payload.fields.iter().find(|f| f.key == field);
                if let Some(Value::String(text)) = value
                    .and_then(|f| f.value.as_ref())
                    .and_then(|v| v.value.as_ref())
                {
                    span.set(attribute, text);
                }
            }
        }
        let sink = self.0.under(&span);
        let confirmation = sink.emit_tracked(payload).await?.within(span);
        Ok(Box::pin(confirmation.confirmed()))
    }
}

impl Source for SqlCdc {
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
            .with_out_schema(self.engine.out_schema().clone().into());
        Ok(match &self.node {
            // Its place is fenced by slot 0 (`SLOTS`): the instance holding
            // that is the one running the node.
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

    async fn run(&self) -> Result<(), SourceError> {
        let sink = self
            .sink
            .get()
            .ok_or_else(|| SourceError::new("not initialized"))?;
        let result = self.engine.run(&Hub(sink)).await;
        if let Err(e) = &result {
            log::warn!("{e}");
        }
        result
    }
}

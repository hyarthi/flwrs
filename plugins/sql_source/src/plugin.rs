//! The SDK's `Source`, around the engine.

use crate::engine::{Engine, Output, Ticket};
use flwrs_plugin::plugin::core::InitializeRequest;
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SourceError};
use flwrs_plugin::plugin::trace::SpanKind;
use flwrs_plugin::schema::payload::PluginPayload;
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::source::local_sink::LocalSink;
use flwrs_plugin::source::plugin::Source;
use std::sync::OnceLock;
use std::time::SystemTime;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct SqlSource {
    pub engine: Engine,
    pub sink: OnceLock<LocalSink>,
    /// The node's state store (`server`, `database`): what the hub is asked
    /// for (the state, or the ownership epoch).
    pub node: Option<std::sync::Arc<flwrs_plugin_kit::state::node::NodeStore>>,
    /// Its slots (the engine reads them to split the rows by slot).
    pub slots: flwrs_plugin::plugin::slots::Slots,
}

struct Hub<'a>(&'a LocalSink);

impl Output for Hub<'_> {
    async fn send(
        &self,
        payload: PluginPayload,
        (from, to): (SystemTime, SystemTime),
    ) -> Result<Ticket, SourceError> {
        // Each row starts a trace, with the query that found it.
        let span = self.0.begin(SpanKind::Client, "query", None);
        let sink = self.0.under(&span);
        span.since(from).until(to).end();
        let confirmation = sink.emit_tracked(payload).await?;
        Ok(Box::pin(confirmation.confirmed()))
    }
}

impl Source for SqlSource {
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
        let result = self.engine.run(&Hub(sink)).await;
        if let Err(e) = &result {
            log::warn!("{e}");
        }
        result
    }
}

//! The SDK's `Source`, around the engine.

use crate::engine::{Engine, Output, Ticket};
use flwrs_plugin::plugin::core::InitializeRequest;
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SourceError};
use flwrs_plugin::plugin::slots::Slots;
use flwrs_plugin::plugin::trace::{Span, SpanKind};
use flwrs_plugin::schema::payload::PluginPayload;
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::source::local_sink::LocalSink;
use flwrs_plugin::source::plugin::Source;
use std::sync::OnceLock;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct NatsSource {
    pub engine: Engine,
    pub sink: OnceLock<LocalSink>,
    /// The node's state store (`server`, `database`: a watch's place):
    /// what the hub is asked for (the state, or the ownership epoch).
    pub node: Option<std::sync::Arc<flwrs_plugin_kit::state::node::NodeStore>>,
}

struct Hub<'a>(&'a LocalSink);

impl Hub<'_> {
    /// The first span of a message's trace: from here until the hub has it.
    fn received(&self, traceparent: Option<&str>) -> Span {
        self.0
            .begin(SpanKind::Consumer, "receive", traceparent)
            .with("messaging.system", "nats")
    }
}

impl Output for Hub<'_> {
    async fn send(
        &self,
        payload: PluginPayload,
        traceparent: Option<&str>,
    ) -> Result<Ticket, SourceError> {
        let span = self.received(traceparent);
        let confirmation = self
            .0
            .under(&span)
            .emit_tracked(payload)
            .await?
            .within(span);
        Ok(Box::pin(confirmation.confirmed()))
    }

    async fn emit(
        &self,
        payload: PluginPayload,
        traceparent: Option<&str>,
    ) -> Result<(), SourceError> {
        let mut span = self.received(traceparent);
        let sink = self.0.under(&span);
        span.run(sink.emit(payload)).await
    }
}

impl Source for NatsSource {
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

    /// A watch's place written before the plugin exits (its run was
    /// cancelled: what it confirmed since the last write).
    async fn drain(&mut self) {
        if let Err(e) = self.engine.flush() {
            log::warn!("{e}");
        }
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

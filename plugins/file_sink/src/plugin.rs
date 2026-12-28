//! The SDK's `Sink`, around the engine.

use crate::engine::{Engine, Meta};
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SinkError};
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::sink::plugin::Sink;
use flwrs_types::value::Value;
use std::sync::Arc;
use std::time::Duration;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct FileSink {
    pub engine: Arc<Engine>,
    pub in_schema: SchemaDefinition,
    /// Writes the batches that are due, every second.
    ticker: Option<tokio::task::JoinHandle<()>>,
}

impl FileSink {
    pub fn new(engine: Engine, in_schema: SchemaDefinition) -> Self {
        FileSink {
            engine: Arc::new(engine),
            in_schema,
            ticker: None,
        }
    }
}

impl Sink for FileSink {
    fn initialize(
        &mut self,
        plugin_id: String,
        _: LogLevel,
    ) -> Result<InitializeRequest, InitializeError> {
        if self.ticker.is_none() {
            let engine = self.engine.clone();
            self.ticker = Some(tokio::spawn(async move {
                let mut every = tokio::time::interval(Duration::from_secs(1));
                every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    every.tick().await;
                    engine.tick().await;
                }
            }));
        }
        let request = InitializeRequest::new()
            .with_id(plugin_id)
            .with_version(VERSION.to_string())
            .with_in_schema(self.in_schema.clone().into());
        // Content given as a blob reference is read through the hub.
        self.engine.set_blobs(request.blobs());
        Ok(request)
    }

    async fn drain(&mut self) {
        if let Some(ticker) = self.ticker.take() {
            ticker.abort();
        }
        self.engine.flush().await;
    }

    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }

    fn version(&self) -> String {
        VERSION.to_string()
    }

    async fn consume_event(&self, event: InboundEvent) -> Result<(), SinkError> {
        let value = Value::from_payload(&event.payload);
        let meta = event.metadata.as_ref();
        let meta = Meta {
            event_id: meta.map_or("", |m| m.event_id.as_str()),
            trace_id: meta.map_or("", |m| m.trace_id.as_str()),
            create_time: meta
                .and_then(|m| m.create_time.as_ref())
                .and_then(|t| jiff::Timestamp::new(t.seconds, t.nanos).ok()),
        };
        self.engine.consume(&value, meta).await.map_err(|e| {
            if e.retry {
                SinkError::retryable(e.message)
            } else {
                SinkError::new(e.message)
            }
        })
    }
}

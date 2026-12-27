//! The SDK's `Sink`: each event becomes a record (its value encoded by the
//! codec when one is set), acknowledged once the brokers have it (or its
//! transaction committed). Records that can't be made are refused for
//! good; a broker error that may pass is a retryable refusal.

use crate::producer::{Failure, Writer};
use crate::schema::record_of;
use crate::settings::Settings;
use flwrs_codec::engine::Engine;
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SinkError};
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::sink::plugin::Sink;
use flwrs_types::value::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct KafkaSink {
    settings: Arc<Settings>,
    in_schema: SchemaDefinition,
    codec: Option<Arc<Engine>>,
    node: String,
    transactional_id: String,
    writer: Option<Writer>,
    /// Events the codec dropped (`on_error: drop`).
    dropped: AtomicU64,
}

impl KafkaSink {
    /// `in_schema`: the node's (configured, else made from the settings);
    /// `codec`: the codec's engine when values are encoded;
    /// `transactional_id`: for transactions.
    pub fn new(
        settings: Settings,
        in_schema: SchemaDefinition,
        codec: Option<Engine>,
        node: String,
        transactional_id: String,
    ) -> Self {
        Self {
            settings: Arc::new(settings),
            in_schema,
            codec: codec.map(Arc::new),
            node,
            transactional_id,
            writer: None,
            dropped: AtomicU64::new(0),
        }
    }

    /// The event's payload, encoded by the codec if there is one; `None`:
    /// dropped by it.
    async fn encoded(&self, event: &InboundEvent) -> Result<Option<Value>, SinkError> {
        let Some(engine) = &self.codec else {
            return Ok(Some(Value::from_payload(&event.payload)));
        };
        let engine = engine.clone();
        let payload = event.payload.clone();
        let outcome = tokio::task::spawn_blocking(move || engine.process(&payload))
            .await
            .map_err(|e| SinkError::retryable(e.to_string()))?;
        match outcome {
            Ok(mut outcome) => {
                for why in &outcome.dropped {
                    let n = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                    log::warn!("an event doesn't encode ({why}); dropped ({n} so far)");
                }
                Ok(outcome.outputs.pop().map(|p| Value::from_payload(&p)))
            }
            Err(f) if f.retry => Err(SinkError::retryable(f.message)),
            Err(f) => Err(SinkError::new(f.message)),
        }
    }
}

impl Sink for KafkaSink {
    fn initialize(
        &mut self,
        plugin_id: String,
        _: LogLevel,
    ) -> Result<InitializeRequest, InitializeError> {
        // The producer outlives hub reconnects; it connects with the first
        // record.
        if self.writer.is_none() {
            self.writer = Some(Writer::new(
                self.settings.clone(),
                self.node.clone(),
                self.transactional_id.clone(),
            ));
        }
        Ok(InitializeRequest::new()
            .with_id(plugin_id)
            .with_version(VERSION.to_string())
            .with_in_schema(self.in_schema.clone().into()))
    }

    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }

    async fn drain(&mut self) {
        if let Some(writer) = self.writer.take() {
            writer.close().await;
        }
    }

    fn version(&self) -> String {
        VERSION.to_string()
    }

    async fn consume_event(&self, event: InboundEvent) -> Result<(), SinkError> {
        let Some(payload) = self.encoded(&event).await? else {
            return Ok(());
        };
        let record = record_of(&payload, &self.settings).map_err(SinkError::new)?;
        let writer = self
            .writer
            .as_ref()
            .ok_or_else(|| SinkError::retryable("not initialized"))?;
        writer
            .write(record)
            .await
            .map_err(|Failure { message, retry }| {
                if retry {
                    SinkError::retryable(message)
                } else {
                    SinkError::new(message)
                }
            })
    }
}

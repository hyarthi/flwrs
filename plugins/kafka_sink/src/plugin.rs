//! The SDK's `Sink`: each event becomes a record (its value encoded by the
//! codec when one is set), acknowledged once the brokers have it (or its
//! transaction committed). Records that can't be made are refused for
//! good; a broker error that may pass is a retryable refusal. A value
//! given as a blob reference is read from the hub's store first.

use crate::producer::{Failure, Writer};
use crate::schema::record_of;
use crate::settings::Settings;
use flwrs_codec::engine::Engine;
use flwrs_plugin::plugin::blob::Blobs;
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SinkError};
use flwrs_plugin::plugin::trace::{self, Span};
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::sink::plugin::Sink;
use flwrs_plugin_kit::binary::BinaryError;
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
    /// Reads values given as blobs.
    blobs: Blobs,
}

/// The payload with its `value` read, when it's a blob reference (a null
/// value stays a tombstone).
pub async fn with_value_read(payload: Value, blobs: &Blobs) -> Result<Value, SinkError> {
    let Value::Object(mut fields) = payload else {
        return Ok(payload);
    };
    for (key, value) in &mut fields {
        if key == "value"
            && let Value::Blob(blob) = value
        {
            let data = blobs.read(blob).await.map_err(|e| {
                let BinaryError { message, retryable } = BinaryError::from(e);
                let message = format!("value: {message}");
                match retryable {
                    true => SinkError::retryable(message),
                    false => SinkError::new(message),
                }
            })?;
            *value = Value::Bytes(data);
        }
    }
    Ok(Value::Object(fields))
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
            blobs: Blobs::new(),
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
        let request = InitializeRequest::new()
            .with_id(plugin_id)
            .with_version(VERSION.to_string())
            .with_in_schema(self.in_schema.clone().into());
        self.blobs = request.blobs();
        Ok(request)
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
        let payload = with_value_read(payload, &self.blobs).await?;
        let mut record = record_of(&payload, &self.settings).map_err(SinkError::new)?;
        let mut span = trace::producer("publish")
            .with("messaging.system", "kafka")
            .with("messaging.destination.name", record.topic.to_string());
        carry(&mut record, &span);
        let writer = self
            .writer
            .as_ref()
            .ok_or_else(|| SinkError::retryable("not initialized"))?;
        span.run(async {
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
        })
        .await
    }
}

/// Sends a recorded trace on in the record's `traceparent` header.
fn carry(record: &mut flwrs_plugin_kit::kafka::krafka::Record, span: &Span) {
    use flwrs_plugin_kit::kafka::krafka::Headers;
    const TRACEPARENT: &str = "traceparent";
    let carried = record
        .headers
        .iter()
        .find(|(k, _)| *k == TRACEPARENT)
        .and_then(|(_, v)| std::str::from_utf8(v.as_ref()?).ok());
    if let Some(value) = span.traceparent_over(carried) {
        let mut headers = Headers::with_capacity(record.headers.len() + 1);
        for (key, value) in record.headers.iter().filter(|(k, _)| *k != TRACEPARENT) {
            headers.append(key.to_string(), value.cloned());
        }
        headers.append(TRACEPARENT, Some(value.into_bytes().into()));
        record.headers = headers;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flwrs_plugin::schema::payload::BlobRef;

    #[test]
    fn only_blob_values_are_read() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let blobs = Blobs::new();
        let event = |value: Value| {
            Value::Object(vec![
                ("key".into(), Value::String("k".into())),
                ("value".into(), value),
            ])
        };
        rt.block_on(async {
            for kept in [Value::Null, Value::Bytes(b"v".to_vec())] {
                let payload = event(kept);
                assert_eq!(
                    with_value_read(payload.clone(), &blobs).await.unwrap(),
                    payload
                );
            }
            // Without a hub the blob can't be read: refused, not sent as is.
            let blob = event(Value::Blob(BlobRef {
                id: "b".into(),
                size: 1,
                ..Default::default()
            }));
            let e = with_value_read(blob, &blobs).await.unwrap_err();
            assert!(e.to_string().starts_with("value: blob:"), "{e}");
        });
    }
}

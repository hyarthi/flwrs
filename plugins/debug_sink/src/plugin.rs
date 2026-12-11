//! The sink: each event is logged (and acked once it's committed), then
//! handed to the event log's followers.

use crate::settings::Settings;
use crate::store::{Received, Store, now_ms, search_text};
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest, SchemaDefinition};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SinkError};
use flwrs_plugin::plugin::event_log::EventLog;
use flwrs_plugin::schema::protocol::EventLogFeatures;
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::sink::plugin::Sink;
use prost::Message;
use std::sync::Arc;

/// A log line's payload is cut here.
const MAX_LOG_LINE: usize = 1024;

pub struct DebugSink {
    store: Arc<Store>,
    log: EventLog,
    settings: Settings,
}

impl DebugSink {
    pub fn new(settings: Settings) -> Result<Self, String> {
        let store = Arc::new(Store::open(settings.clone())?);
        let log = EventLog::new(
            store.clone(),
            EventLogFeatures {
                text_search: settings.text_search == crate::settings::TextSearch::On,
            },
        );
        Ok(Self {
            store,
            log,
            settings,
        })
    }
}

impl Sink for DebugSink {
    fn initialize(
        &mut self,
        id: String,
        _log_level: LogLevel,
    ) -> Result<InitializeRequest, InitializeError> {
        Ok(InitializeRequest::new()
            .with_id(id)
            .with_version(env!("CARGO_PKG_VERSION").into())
            .with_in_schema(SchemaDefinition::from(self.settings.in_schema.clone()))
            .with_event_log(self.log.clone()))
    }

    async fn consume_event(&self, event: InboundEvent) -> Result<(), SinkError> {
        let received = Received {
            receive_ms: now_ms(),
            size: event.payload.encoded_len() as u32,
            metadata: event.metadata.unwrap_or_default(),
            attempt: event.attempt,
            payload: event.payload,
        };
        let store = self.store.clone();
        let entry = tokio::task::spawn_blocking(move || store.append(received))
            .await
            .map_err(|e| SinkError::retryable(format!("logging the event failed: {e}")))?
            .map_err(|e| SinkError::retryable(format!("logging the event failed: {e}")))?;
        if self.settings.log_events {
            let meta = entry.metadata.clone().unwrap_or_default();
            let mut text = entry
                .payload
                .as_ref()
                .map(search_text)
                .unwrap_or_else(|| "(payload not kept)".into());
            if text.len() > MAX_LOG_LINE {
                let mut end = MAX_LOG_LINE;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
                text.push('…');
            }
            log::info!(
                "#{} from {} (trace {}): {text}",
                entry.log_seq,
                meta.origin_node_id,
                meta.trace_id
            );
        }
        self.log.appended(std::slice::from_ref(&entry));
        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }

    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").into()
    }
}

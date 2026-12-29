//! The SDK's `Source`: records from the inbox become events (decoded by the
//! codec when one is set), sent with several in flight; each is settled by
//! its confirmation, in order, and the reader commits past it.

use crate::inbox::{Inbox, Item, Outcome};
use crate::reader::Reader;
use crate::schema::payload;
use crate::settings::Settings;
use flwrs_codec::engine::Engine;
use flwrs_plugin::plugin::core::{InitializeRequest, Unconfirmed};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SourceError};
use flwrs_plugin::plugin::trace::SpanKind;
use flwrs_plugin::schema::payload::{PluginPayload, SchemaDefinition};
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::source::local_sink::{Confirmation, LocalSink};
use flwrs_plugin::source::plugin::Source;
use flwrs_types::value::coerce_payload;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;
use tokio::sync::mpsc;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct KafkaSource {
    settings: Arc<Settings>,
    out_schema: SchemaDefinition,
    codec: Option<Arc<Engine>>,
    inbox: Arc<Inbox>,
    reader: Option<Reader>,
    sink: Option<LocalSink>,
    node: String,
    /// Events the hub refused for good (their records committed anyway).
    refused: AtomicU64,
    /// Records the codec dropped.
    dropped: AtomicU64,
}

impl KafkaSource {
    /// `out_schema`: the node's (configured, else made from the settings);
    /// `codec`: the codec's engine when values are decoded.
    pub fn new(
        settings: Settings,
        out_schema: SchemaDefinition,
        codec: Option<Engine>,
        node: String,
    ) -> Self {
        let share = settings.mode == crate::settings::Mode::Share;
        Self {
            settings: Arc::new(settings),
            out_schema,
            codec: codec.map(Arc::new),
            inbox: Arc::new(Inbox::new(share)),
            reader: None,
            sink: None,
            node,
            refused: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    /// The record's event, or none (the codec dropped it); an error that
    /// may pass ends the run (the record is sent again).
    async fn event_of(&self, item: &Item) -> Result<Option<PluginPayload>, SourceError> {
        let s = &self.settings;
        let raw = payload(
            &item.record,
            SystemTime::now(),
            s.key_as_text,
            s.value_as_text,
        );
        let Some(engine) = &self.codec else {
            let shaped = coerce_payload(raw, &self.out_schema).map_err(SourceError::new)?;
            return shaped.into_payload().map(Some).map_err(SourceError::new);
        };
        let input = raw.into_payload().map_err(SourceError::new)?;
        let engine = engine.clone();
        let outcome = tokio::task::spawn_blocking(move || engine.process(&input))
            .await
            .map_err(|e| SourceError::new(e.to_string()))?;
        match outcome {
            Ok(mut outcome) => {
                for why in &outcome.dropped {
                    let n = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                    log::warn!(
                        "{}-{}@{} doesn't decode ({why}); dropped ({n} so far)",
                        item.record.topic,
                        item.record.partition,
                        item.record.offset
                    );
                }
                Ok(outcome.outputs.pop())
            }
            Err(f) if f.retry => Err(SourceError::new(f.message)),
            Err(f) => {
                let n = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                log::warn!(
                    "{}-{}@{} doesn't decode ({}); dropped ({n} so far)",
                    item.record.topic,
                    item.record.partition,
                    item.record.offset,
                    f.message
                );
                Ok(None)
            }
        }
    }
}

impl Source for KafkaSource {
    fn initialize(
        &mut self,
        plugin_id: String,
        _: LogLevel,
        sink: LocalSink,
    ) -> Result<InitializeRequest, InitializeError> {
        self.sink = Some(sink);
        // The consumer outlives hub reconnects (and `run` restarts).
        if self.reader.is_none() {
            self.reader = Some(Reader::start(
                self.settings.clone(),
                self.node.clone(),
                self.inbox.clone(),
            ));
        }
        Ok(InitializeRequest::new()
            .with_id(plugin_id)
            .with_version(VERSION.to_string())
            .with_out_schema(self.out_schema.clone().into()))
    }

    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        Ok(())
    }

    async fn drain(&mut self) {
        if let Some(reader) = &mut self.reader {
            reader.stop().await;
        }
    }

    fn version(&self) -> String {
        VERSION.to_string()
    }

    async fn run(&self) -> Result<(), SourceError> {
        let Some(sink) = &self.sink else {
            return Err(SourceError::new("not initialized"));
        };
        // A previous run's records that weren't confirmed go first.
        self.inbox.requeue_unconfirmed();
        let (confirmations, mut pending) = mpsc::unbounded_channel::<(u64, Confirmation)>();
        let send = async {
            loop {
                let item = self.inbox.next().await.map_err(SourceError::new)?;
                match self.event_of(&item).await? {
                    Some(event) => {
                        // The producer's trace, if the record carries one.
                        let traceparent = item
                            .record
                            .headers
                            .iter()
                            .find(|(k, _)| *k == "traceparent")
                            .and_then(|(_, v)| std::str::from_utf8(v.as_ref()?).ok());
                        let span = sink
                            .begin(SpanKind::Consumer, "receive", traceparent)
                            .with("messaging.system", "kafka")
                            .with("messaging.destination.name", item.record.topic.to_string());
                        let confirmation =
                            sink.under(&span).emit_tracked(event).await?.within(span);
                        if confirmations.send((item.id, confirmation)).is_err() {
                            return Ok::<(), SourceError>(());
                        }
                    }
                    None => self.inbox.settle(item.id, Outcome::Done),
                }
            }
        };
        let confirm = async {
            while let Some((id, confirmation)) = pending.recv().await {
                match confirmation.confirmed().await {
                    Ok(()) => self.inbox.settle(id, Outcome::Done),
                    Err(Unconfirmed::Refused {
                        reason,
                        retry: false,
                    }) => {
                        // The hub won't take it: committed anyway, or the
                        // partition would stop here for good.
                        let n = self.refused.fetch_add(1, Ordering::Relaxed) + 1;
                        log::warn!(
                            "the hub refused an event ({reason}); its record is skipped ({n} so far)"
                        );
                        self.inbox.settle(id, Outcome::Refused);
                    }
                    // Not taken yet: `run` restarts and sends it again.
                    Err(e) => return Err(SourceError::new(e.to_string())),
                }
            }
            Ok(())
        };
        tokio::try_join!(send, confirm).map(|_| ())
    }
}

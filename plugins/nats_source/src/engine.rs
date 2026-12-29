//! Messages in, events out, by mode:
//!
//! - core: subscriptions (a queue group if set); each message emitted as it
//!   comes, at most once (core NATS keeps nothing);
//! - jetstream: a pull consumer; each message acknowledged once the hub
//!   confirmed its events, NAKed (after `nak_delay`) when the hub refused
//!   them for now or the connection was lost, terminated when refused for
//!   good (with a WARN);
//! - kv / object: an ordered consumer on the bucket's stream, from the last
//!   confirmed revision on (a checkpoint: in the node folder, or the node's
//!   state on the server or in a database); a refusal for now or a lost
//!   connection starts the watch again from there.

use crate::checkpoint::{self, Checkpoint};
use crate::schema::DATA;
use crate::settings::{Deliver, Emit, JetStream, Mode, Settings, Start};
use async_nats::jetstream::{self, AckKind, consumer};
use flwrs_codec::engine::Engine as Codec;
use flwrs_codec::formats::Failure;
use flwrs_plugin::plugin::core::Unconfirmed;
use flwrs_plugin::plugin::error::SourceError;
use flwrs_plugin::schema::payload::{PluginPayload, SchemaDefinition};
use flwrs_plugin_kit::nats::async_nats;
use flwrs_plugin_kit::nats::values::{headers_value, now_value, time_value};
use flwrs_types::value::Value;
use futures_util::StreamExt;
use futures_util::stream::SelectAll;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// The hub's answer to one event, once it comes.
pub type Ticket = Pin<Box<dyn Future<Output = Result<(), Unconfirmed>> + Send>>;

/// Where events go (the hub, through the SDK's `LocalSink`; tests: a list).
pub trait Output: Sync {
    /// Sends the event (waiting for credit); the ticket resolves with the
    /// hub's answer. `traceparent`: the trace its message came with.
    fn send(
        &self,
        payload: PluginPayload,
        traceparent: Option<&str>,
    ) -> impl Future<Output = Result<Ticket, SourceError>> + Send;
    /// Sends the event (waiting for credit), not waiting for an answer.
    fn emit(
        &self,
        payload: PluginPayload,
        traceparent: Option<&str>,
    ) -> impl Future<Output = Result<(), SourceError>> + Send;
}

/// A message's W3C trace context, if its publisher sent one.
fn traceparent(headers: Option<&async_nats::HeaderMap>) -> Option<&str> {
    headers?.get("traceparent").map(|v| v.as_str())
}

/// How an ephemeral consumer is kept while the plugin is away from the hub.
const EPHEMERAL_IDLE: Duration = Duration::from_secs(300);

/// What a message's events came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settled {
    /// Every event confirmed (or none to send).
    Confirmed,
    /// Some refused for now, or the hub was lost: the message again.
    Again(String),
    /// Refused for good.
    Refused(String),
}

/// Awaits the tickets in order.
pub async fn settle(tickets: Vec<Ticket>) -> Settled {
    let mut refused = None;
    for ticket in tickets {
        match ticket.await {
            Ok(()) => {}
            Err(Unconfirmed::Refused {
                reason,
                retry: false,
            }) => refused = Some(reason),
            Err(other) => return Settled::Again(other.to_string()),
        }
    }
    match refused {
        Some(r) => Settled::Refused(r),
        None => Settled::Confirmed,
    }
}

pub struct Engine {
    settings: Settings,
    client: async_nats::Client,
    js: jetstream::Context,
    out: SchemaDefinition,
    codec: Option<Codec>,
    checkpoint: Checkpoint,
    ephemeral: tokio::sync::Mutex<Option<consumer::PullConsumer>>,
}

fn err(what: &str, e: impl std::fmt::Display) -> SourceError {
    SourceError::new(format!("{what}: {e}"))
}

/// A message's events could not be made.
enum Unmade {
    Again(String),
    Refused(String),
}

impl Engine {
    /// The engine for checked settings, the node's out schema and its codec
    /// (if any), on `client`; KV and object watches keep their place in
    /// `checkpoint`.
    pub fn new(
        settings: Settings,
        client: async_nats::Client,
        out: SchemaDefinition,
        codec: Option<Codec>,
        checkpoint: Checkpoint,
    ) -> Engine {
        let js = settings.connection.jetstream(client.clone());
        Engine {
            settings,
            client,
            js,
            out,
            codec,
            checkpoint,
            ephemeral: tokio::sync::Mutex::new(None),
        }
    }

    /// A KV or object store watch's place: the last confirmed revision.
    pub fn place(&self) -> Option<u64> {
        self.checkpoint.place()
    }

    /// Writes a KV or object store watch's place, if it moved (the plugin
    /// stopping).
    pub fn flush(&self) -> Result<(), SourceError> {
        self.checkpoint.flush().map_err(SourceError::new)
    }

    pub fn out_schema(&self) -> &SchemaDefinition {
        &self.out
    }

    /// Reads until something fails (the runner starts it again).
    pub async fn run(&self, out: &impl Output) -> Result<(), SourceError> {
        match &self.settings.mode {
            Mode::Core {
                subjects,
                queue_group,
            } => self.core(out, subjects, queue_group.as_deref()).await,
            Mode::JetStream(js) => self.jetstream(out, js).await,
            Mode::Kv { .. } | Mode::Object { .. } => {
                let result = self.watch(out).await;
                result.and(self.flush())
            }
        }
    }

    /// A message's fields → its events (decoded by the codec, if any).
    fn payloads(&self, fields: Vec<(String, Value)>) -> Result<Vec<PluginPayload>, Unmade> {
        let data_missing = fields.iter().any(|(k, v)| k == DATA && *v == Value::Null);
        let shaped = |v: Value| {
            flwrs_types::value::coerce_payload(v, &self.out)
                .and_then(Value::into_payload)
                .map_err(Unmade::Refused)
        };
        match &self.codec {
            // No data (an object over the limit): nothing to decode.
            Some(_) if data_missing => {
                let fields = fields.into_iter().filter(|(k, _)| k != DATA).collect();
                Ok(vec![shaped(Value::Object(fields))?])
            }
            None => Ok(vec![shaped(Value::Object(fields))?]),
            Some(codec) => {
                let payload = Value::Object(fields)
                    .into_payload()
                    .map_err(Unmade::Refused)?;
                match codec.process(&payload) {
                    Ok(outcome) => {
                        for why in &outcome.dropped {
                            log::warn!("dropped: {why}");
                        }
                        Ok(outcome.outputs)
                    }
                    Err(Failure {
                        message,
                        retry: true,
                    }) => Err(Unmade::Again(message)),
                    Err(Failure { message, .. }) => Err(Unmade::Refused(message)),
                }
            }
        }
    }

    fn data(&self, bytes: &[u8]) -> Value {
        match self.settings.as_text {
            true => Value::String(String::from_utf8_lossy(bytes).into_owned()),
            false => Value::Bytes(bytes.to_vec()),
        }
    }

    async fn core(
        &self,
        out: &impl Output,
        subjects: &[String],
        queue_group: Option<&str>,
    ) -> Result<(), SourceError> {
        let mut subscriptions = SelectAll::new();
        for subject in subjects {
            let sub = match queue_group {
                Some(q) => {
                    self.client
                        .queue_subscribe(subject.clone(), q.to_string())
                        .await
                }
                None => self.client.subscribe(subject.clone()).await,
            };
            subscriptions.push(sub.map_err(|e| err("subscribe", e))?);
        }
        log::info!(
            "subscribed to {}{}",
            subjects.join(", "),
            queue_group
                .map(|q| format!(" (queue group {q})"))
                .unwrap_or_default()
        );
        while let Some(message) = subscriptions.next().await {
            let fields = vec![
                (
                    "subject".to_string(),
                    Value::String(message.subject.to_string()),
                ),
                (
                    "reply".to_string(),
                    message
                        .reply
                        .as_ref()
                        .map_or(Value::Null, |r| Value::String(r.to_string())),
                ),
                (
                    "headers".to_string(),
                    headers_value(message.headers.as_ref()),
                ),
                ("receive_time".to_string(), now_value()),
                (DATA.to_string(), self.data(&message.payload)),
            ];
            match self.payloads(fields) {
                Ok(payloads) => {
                    for payload in payloads {
                        out.emit(payload, traceparent(message.headers.as_ref()))
                            .await?;
                    }
                }
                Err(Unmade::Again(why) | Unmade::Refused(why)) => {
                    log::warn!("a message on {} left out: {why}", message.subject)
                }
            }
        }
        Err(SourceError::new(
            "the subscriptions ended (the connection closed)",
        ))
    }

    /// The pull consumer: made (or updated) at each start; an ephemeral one
    /// kept across runs (made again only once the server dropped it).
    async fn consumer(&self, s: &JetStream) -> Result<consumer::PullConsumer, SourceError> {
        let stream = self
            .js
            .get_stream(&s.stream)
            .await
            .map_err(|e| err(&format!("stream {}", s.stream), e))?;
        if let (true, Some(name)) = (s.bind, &s.consumer) {
            return stream
                .get_consumer(name)
                .await
                .map_err(|e| err(&format!("consumer {name}"), e));
        }
        let mut kept = self.ephemeral.lock().await;
        if s.consumer.is_none()
            && let Some(c) = kept.as_ref()
        {
            if c.get_info().await.is_ok() {
                return Ok(c.clone());
            }
            log::warn!("the ephemeral consumer is gone: making a new one");
        }
        let deliver_policy = match s.deliver {
            Deliver::All => consumer::DeliverPolicy::All,
            Deliver::Last => consumer::DeliverPolicy::Last,
            Deliver::New => consumer::DeliverPolicy::New,
            Deliver::LastPerSubject => consumer::DeliverPolicy::LastPerSubject,
            Deliver::ByStartSequence => consumer::DeliverPolicy::ByStartSequence {
                start_sequence: s.start_sequence.unwrap_or(1),
            },
            Deliver::ByStartTime => consumer::DeliverPolicy::ByStartTime {
                start_time: async_nats::datetime::parse_rfc3339(
                    s.start_time.as_deref().unwrap_or_default(),
                )
                .map_err(|e| err("start_time", e))?,
            },
        };
        let (filter_subject, filter_subjects) = match s.filter_subjects.as_slice() {
            [one] => (one.clone(), vec![]),
            many => (String::new(), many.to_vec()),
        };
        let config = consumer::pull::Config {
            durable_name: s.consumer.clone(),
            description: Some("flwrs NATS source".into()),
            deliver_policy,
            ack_policy: consumer::AckPolicy::Explicit,
            ack_wait: s.ack_wait,
            max_deliver: s.max_deliver.unwrap_or(-1),
            filter_subject,
            filter_subjects,
            max_ack_pending: s.max_ack_pending,
            inactive_threshold: match s.consumer {
                None => EPHEMERAL_IDLE,
                Some(_) => Duration::ZERO,
            },
            ..Default::default()
        };
        let made = stream
            .create_consumer(config)
            .await
            .map_err(|e| err("the consumer", e))?;
        if s.consumer.is_none() {
            *kept = Some(made.clone());
        }
        Ok(made)
    }

    async fn jetstream(&self, out: &impl Output, s: &JetStream) -> Result<(), SourceError> {
        let consumer = self.consumer(s).await?;
        let batch = self
            .settings
            .max_in_flight
            .min(s.max_ack_pending.max(1) as usize);
        let mut messages = consumer
            .stream()
            .max_messages_per_batch(batch)
            .heartbeat(Duration::from_secs(5))
            .expires(Duration::from_secs(30))
            .messages()
            .await
            .map_err(|e| err("the consumer's messages", e))?;
        log::info!(
            "reading stream {} with consumer {}",
            s.stream,
            consumer.cached_info().name
        );
        let window = Arc::new(tokio::sync::Semaphore::new(self.settings.max_in_flight));
        while let Some(message) = messages.next().await {
            let message = message.map_err(|e| err("the consumer", e))?;
            let permit = window
                .clone()
                .acquire_owned()
                .await
                .map_err(|e| err("window", e))?;
            let fields = {
                let info = message
                    .info()
                    .map_err(|e| err("the message's metadata", e))?;
                vec![
                    (
                        "subject".to_string(),
                        Value::String(message.subject.to_string()),
                    ),
                    (
                        "headers".to_string(),
                        headers_value(message.headers.as_ref()),
                    ),
                    ("stream".to_string(), Value::String(info.stream.to_string())),
                    (
                        "consumer".to_string(),
                        Value::String(info.consumer.to_string()),
                    ),
                    (
                        "stream_sequence".to_string(),
                        Value::U64(info.stream_sequence),
                    ),
                    (
                        "consumer_sequence".to_string(),
                        Value::U64(info.consumer_sequence),
                    ),
                    ("delivered".to_string(), Value::I64(info.delivered)),
                    ("pending".to_string(), Value::U64(info.pending)),
                    ("timestamp".to_string(), time_value(info.published)),
                    ("receive_time".to_string(), now_value()),
                    (DATA.to_string(), self.data(&message.payload)),
                ]
            };
            let tickets = match self.payloads(fields) {
                Ok(payloads) => {
                    let mut tickets = Vec::with_capacity(payloads.len());
                    for payload in payloads {
                        let trace = traceparent(message.headers.as_ref());
                        match out.send(payload, trace).await {
                            Ok(t) => tickets.push(t),
                            Err(e) => {
                                // The hub is gone: this message again, later.
                                let _ = message.ack_with(AckKind::Nak(None)).await;
                                return Err(e);
                            }
                        }
                    }
                    tickets
                }
                Err(Unmade::Again(why)) => {
                    log::warn!(
                        "a message on {} is taken again later: {why}",
                        message.subject
                    );
                    let _ = message.ack_with(AckKind::Nak(Some(s.nak_delay))).await;
                    continue;
                }
                Err(Unmade::Refused(why)) => {
                    log::warn!("a message on {} left out: {why}", message.subject);
                    let _ = message.ack_with(AckKind::Term).await;
                    continue;
                }
            };
            let nak_delay = s.nak_delay;
            tokio::spawn(async move {
                let kind = match settle(tickets).await {
                    Settled::Confirmed => AckKind::Ack,
                    Settled::Again(why) => {
                        log::debug!("message {} again: {why}", message.subject);
                        AckKind::Nak(Some(nak_delay))
                    }
                    Settled::Refused(why) => {
                        log::warn!(
                            "the hub refused a message on {} for good (not delivered again): {why}",
                            message.subject
                        );
                        AckKind::Term
                    }
                };
                if let Err(e) = message.ack_with(kind).await {
                    log::warn!("acknowledging a message on {}: {e}", message.subject);
                }
                drop(permit);
            });
        }
        Err(SourceError::new("the consumer's messages ended"))
    }

    /// A KV bucket's or object store's changes, from the checkpoint on.
    async fn watch(&self, out: &impl Output) -> Result<(), SourceError> {
        let (bucket, filters, start, ignore_deletes) = match &self.settings.mode {
            Mode::Kv {
                bucket,
                keys,
                start,
                ignore_deletes,
            } => (bucket, Some(keys), *start, *ignore_deletes),
            Mode::Object {
                bucket,
                start,
                ignore_deletes,
                ..
            } => (bucket, None, *start, *ignore_deletes),
            _ => unreachable!("watch is for kv and object"),
        };
        let (stream, subjects, prefix, objects) = match filters {
            Some(keys) => {
                let store = self
                    .js
                    .get_key_value(bucket)
                    .await
                    .map_err(|e| err(&format!("bucket {bucket}"), e))?;
                let subjects = keys
                    .iter()
                    .map(|k| format!("{}{k}", store.prefix))
                    .collect();
                (store.stream.clone(), subjects, store.prefix.clone(), None)
            }
            None => {
                let store = self
                    .js
                    .get_object_store(bucket)
                    .await
                    .map_err(|e| err(&format!("object store {bucket}"), e))?;
                let stream = self
                    .js
                    .get_stream(format!("OBJ_{bucket}"))
                    .await
                    .map_err(|e| err(&format!("object store {bucket}"), e))?;
                let prefix = format!("$O.{bucket}.M.");
                (stream, vec![format!("{prefix}>")], prefix, Some(store))
            }
        };
        let place = self.checkpoint.load().map_err(SourceError::new)?;
        let deliver_policy = match place {
            Some(seq) => consumer::DeliverPolicy::ByStartSequence {
                start_sequence: seq + 1,
            },
            None => match start {
                Start::Current => consumer::DeliverPolicy::LastPerSubject,
                Start::History => consumer::DeliverPolicy::All,
                Start::New => consumer::DeliverPolicy::New,
            },
        };
        let (filter_subject, filter_subjects) = match subjects.as_slice() {
            [one] => (one.clone(), vec![]),
            many => (String::new(), many.to_vec()),
        };
        let ordered = stream
            .create_consumer(consumer::push::OrderedConfig {
                deliver_subject: self.client.new_inbox(),
                description: Some("flwrs NATS source watch".into()),
                filter_subject,
                filter_subjects,
                deliver_policy,
                replay_policy: consumer::ReplayPolicy::Instant,
                ..Default::default()
            })
            .await
            .map_err(|e| err("the watch", e))?;
        let mut messages = ordered.messages().await.map_err(|e| err("the watch", e))?;
        log::info!("watching {bucket}");
        let (tx, mut rx) =
            tokio::sync::mpsc::channel::<(u64, Vec<Ticket>)>(self.settings.max_in_flight);
        let read = async {
            while let Some(message) = messages.next().await {
                let message = message.map_err(|e| err("the watch", e))?;
                let info = message
                    .info()
                    .map_err(|e| err("the change's metadata", e))?;
                let (seq, published) = (info.stream_sequence, info.published);
                let key = message
                    .subject
                    .strip_prefix(prefix.as_str())
                    .unwrap_or(&message.subject)
                    .to_string();
                let fields = match &objects {
                    None => self.kv_fields(bucket, key, seq, published, &message, ignore_deletes),
                    Some(store) => {
                        self.object_fields(store, seq, published, &message, ignore_deletes)
                            .await?
                    }
                };
                let mut tickets = vec![];
                match fields.map(|f| self.payloads(f)) {
                    None => {}
                    Some(Ok(payloads)) => {
                        for payload in payloads {
                            tickets.push(out.send(payload, None).await?);
                        }
                    }
                    Some(Err(Unmade::Again(why))) => {
                        return Err(SourceError::new(format!("revision {seq}: {why}")));
                    }
                    Some(Err(Unmade::Refused(why))) => {
                        log::warn!("{bucket}: revision {seq} left out: {why}")
                    }
                }
                if tx.send((seq, tickets)).await.is_err() {
                    break;
                }
            }
            Err(SourceError::new("the watch ended"))
        };
        let confirm = async {
            loop {
                // Quiet for a while: the place written, if it moved.
                let Ok(next) = tokio::time::timeout(checkpoint::EVERY, rx.recv()).await else {
                    self.flush()?;
                    continue;
                };
                let Some((seq, tickets)) = next else { break };
                match settle(tickets).await {
                    Settled::Confirmed => {}
                    Settled::Refused(why) => log::warn!(
                        "{bucket}: the hub refused revision {seq} for good (not sent again): {why}"
                    ),
                    Settled::Again(why) => {
                        return Err(SourceError::new(format!(
                            "{bucket}: revision {seq} again: {why}"
                        )));
                    }
                }
                self.checkpoint.confirm(seq).map_err(SourceError::new)?;
            }
            Ok(())
        };
        tokio::select! {
            r = read => r,
            r = confirm => r,
        }
    }

    fn kv_fields(
        &self,
        bucket: &str,
        key: String,
        seq: u64,
        published: async_nats::datetime::DateTime,
        message: &jetstream::Message,
        ignore_deletes: bool,
    ) -> Option<Vec<(String, Value)>> {
        let header = |name: &str| {
            message
                .headers
                .as_ref()
                .and_then(|h| h.get(name))
                .map(|v| v.as_str().to_string())
        };
        let operation = match (
            header("KV-Operation").as_deref(),
            header("Nats-Marker-Reason").as_deref(),
        ) {
            (Some("DEL"), _) | (_, Some("Remove")) => "delete",
            (Some("PURGE"), _) | (_, Some("MaxAge" | "Purge")) => "purge",
            _ => "put",
        };
        if ignore_deletes && operation != "put" {
            return None;
        }
        let data = match operation {
            "put" => self.data(&message.payload),
            _ => Value::Null,
        };
        Some(vec![
            ("bucket".into(), Value::String(bucket.into())),
            ("key".into(), Value::String(key)),
            ("revision".into(), Value::U64(seq)),
            ("operation".into(), Value::String(operation.into())),
            ("timestamp".into(), time_value(published)),
            ("receive_time".into(), now_value()),
            (DATA.into(), data),
        ])
    }

    async fn object_fields(
        &self,
        store: &jetstream::object_store::ObjectStore,
        seq: u64,
        published: async_nats::datetime::DateTime,
        message: &jetstream::Message,
        ignore_deletes: bool,
    ) -> Result<Option<Vec<(String, Value)>>, SourceError> {
        let info: jetstream::object_store::ObjectInfo =
            match serde_json::from_slice(&message.payload) {
                Ok(i) => i,
                Err(e) => {
                    log::warn!("revision {seq}: not an object's metadata: {e}");
                    return Ok(None);
                }
            };
        if ignore_deletes && info.deleted {
            return Ok(None);
        }
        let Mode::Object {
            emit,
            max_object_bytes,
            ..
        } = &self.settings.mode
        else {
            unreachable!("objects in object mode")
        };
        let metadata: BTreeMap<String, Value> = info
            .metadata
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        let mut fields = vec![
            ("bucket".to_string(), Value::String(info.bucket.clone())),
            ("name".to_string(), Value::String(info.name.clone())),
            (
                "description".to_string(),
                info.description.clone().map_or(Value::Null, Value::String),
            ),
            ("size".to_string(), Value::U64(info.size as u64)),
            ("chunks".to_string(), Value::U64(info.chunks as u64)),
            (
                "digest".to_string(),
                info.digest.clone().map_or(Value::Null, Value::String),
            ),
            (
                "modified".to_string(),
                info.modified.map_or(Value::Null, time_value),
            ),
            ("deleted".to_string(), Value::Bool(info.deleted)),
            ("metadata".to_string(), Value::Map(metadata)),
            ("headers".to_string(), headers_value(info.headers.as_ref())),
            ("revision".to_string(), Value::U64(seq)),
            ("timestamp".to_string(), time_value(published)),
            ("receive_time".to_string(), now_value()),
        ];
        if *emit == Emit::Content {
            let data = if info.deleted {
                Value::Null
            } else if info.size as u64 > *max_object_bytes {
                log::warn!(
                    "object {}: {} bytes, over max_object_bytes: sent without its data",
                    info.name,
                    info.size
                );
                Value::Null
            } else {
                match self.read_object(store, &info.name).await {
                    Ok(bytes) => self.data(&bytes),
                    // Replaced or deleted meanwhile: a later revision says so.
                    Err(e) => {
                        log::warn!("object {}: {e}: sent without its data", info.name);
                        Value::Null
                    }
                }
            };
            fields.push((DATA.to_string(), data));
        }
        Ok(Some(fields))
    }

    async fn read_object(
        &self,
        store: &jetstream::object_store::ObjectStore,
        name: &str,
    ) -> Result<Vec<u8>, String> {
        use tokio::io::AsyncReadExt;
        let mut object = store.get(name).await.map_err(|e| e.to_string())?;
        let mut bytes = vec![];
        object
            .read_to_end(&mut bytes)
            .await
            .map_err(|e| e.to_string())?;
        Ok(bytes)
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;

//! An event → a message, sent by the node's mode; the outcome sorted into
//! done, worth trying again (the hub redelivers) and refused for good.
//! Data given as a blob reference is read from the hub's store first.

use crate::schema::DATA;
use crate::settings::{Mode, Operation, Settings};
use flwrs_codec::engine::Engine as Codec;
use flwrs_codec::formats::Failure as CodecFailure;
use flwrs_plugin::plugin::blob::Blobs;
use flwrs_plugin::plugin::trace;
use flwrs_plugin::schema::payload::{BlobRef, PluginPayload};
use flwrs_plugin_kit::binary::BinaryError;
use flwrs_plugin_kit::nats as kit;
use flwrs_plugin_kit::nats::async_nats::{self, HeaderMap, jetstream};
use flwrs_plugin_kit::nats::request::{self, Failure as RequestFailure};
use flwrs_plugin_kit::nats::subject::{self, Allowed};
use flwrs_plugin_kit::nats::values::headers_from;
use flwrs_types::value::Value;
use jetstream::context::PublishErrorKind;
use std::collections::HashMap;
use tokio::sync::OnceCell;

use kit::request::CONNECT_GRACE;

/// Why an event wasn't sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub message: String,
    /// Worth sending again later.
    pub retry: bool,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl Failure {
    fn again(message: impl Into<String>) -> Failure {
        Failure {
            message: message.into(),
            retry: true,
        }
    }

    fn refused(message: impl Into<String>) -> Failure {
        Failure {
            message: message.into(),
            retry: false,
        }
    }
}

/// An event's fields, as read.
#[derive(Default)]
struct Fields {
    subject: Option<String>,
    headers: Option<Value>,
    data: Vec<u8>,
    /// The data as a blob, read before it's sent (into `data`).
    blob: Option<BlobRef>,
    msg_id: Option<String>,
    expected_last_sequence: Option<u64>,
    key: Option<String>,
    operation: Option<String>,
    revision: Option<u64>,
    name: Option<String>,
    description: Option<String>,
    metadata: HashMap<String, String>,
    reply: Option<String>,
}

fn fields_of(payload: &PluginPayload) -> Result<Fields, String> {
    let Value::Object(values) = Value::from_payload(payload) else {
        unreachable!("a payload is an object")
    };
    let mut f = Fields::default();
    for (key, value) in values {
        let wrong = |expected: &str| format!("{key} must be {expected}, not {}", value.type_name());
        let text = |v: &Value| match v {
            Value::String(s) if s.is_empty() => Ok(None),
            Value::String(s) => Ok(Some(s.clone())),
            _ => Err(wrong("a string")),
        };
        if value == Value::Null {
            continue;
        }
        match key.as_str() {
            "subject" => f.subject = text(&value)?,
            "msg_id" => f.msg_id = text(&value)?,
            "key" => f.key = text(&value)?,
            "operation" => f.operation = text(&value)?,
            "name" => f.name = text(&value)?,
            "description" => f.description = text(&value)?,
            "reply" => f.reply = text(&value)?,
            "headers" => f.headers = Some(value),
            DATA => match value {
                Value::Bytes(b) => f.data = b,
                Value::String(s) => f.data = s.into_bytes(),
                Value::Blob(b) => f.blob = Some(b),
                _ => return Err(wrong("bytes, a string or a blob")),
            },
            "expected_last_sequence" | "revision" => {
                let n = match value {
                    Value::U64(n) => n,
                    Value::U32(n) => n.into(),
                    Value::I64(n) if n >= 0 => n as u64,
                    Value::I32(n) if n >= 0 => n as u64,
                    _ => return Err(wrong("a positive integer")),
                };
                match key.as_str() {
                    "revision" => f.revision = Some(n),
                    _ => f.expected_last_sequence = Some(n),
                }
            }
            "metadata" => {
                let Value::Map(map) = value else {
                    return Err(wrong("a map of strings"));
                };
                for (k, v) in map {
                    let Value::String(v) = v else {
                        return Err(format!("metadata.{k} must be a string"));
                    };
                    f.metadata.insert(k, v);
                }
            }
            _ => {}
        }
    }
    Ok(f)
}

pub struct Engine {
    settings: Settings,
    client: async_nats::Client,
    js: jetstream::Context,
    codec: Option<Codec>,
    allowed: Allowed,
    kv: OnceCell<jetstream::kv::Store>,
    objects: OnceCell<jetstream::object_store::ObjectStore>,
    /// Reads data given as blobs.
    blobs: Blobs,
}

impl Engine {
    /// The engine for checked settings and the codec (if any), on `client`.
    pub fn new(settings: Settings, client: async_nats::Client, codec: Option<Codec>) -> Engine {
        let js = settings.connection.jetstream(client.clone());
        let allowed = Allowed::new(&settings.allowed_subjects)
            .unwrap_or_else(|_| Allowed::new(&[]).expect("no filters"));
        Engine {
            settings,
            client,
            js,
            codec,
            allowed,
            kv: OnceCell::new(),
            objects: OnceCell::new(),
            blobs: Blobs::new(),
        }
    }

    /// The plugin's blobs (from its `Initialize` request).
    pub fn set_blobs(&mut self, blobs: Blobs) {
        self.blobs = blobs;
    }

    /// The event's data read from the hub's store when it's a blob; a blob
    /// larger than the server takes in a message (but for the object
    /// store, which sends it in chunks) is refused before it's read.
    async fn read_blob(&self, f: &mut Fields) -> Result<(), Failure> {
        let Some(blob) = f.blob.take() else {
            return Ok(());
        };
        if self.settings.mode != Mode::Object {
            self.connected().await?;
            let max = self.client.server_info().max_payload as u64;
            if max > 0 && blob.size > max {
                return Err(Failure::refused(format!(
                    "data: the blob holds {} bytes, the server takes at most {max} in a message",
                    blob.size
                )));
            }
        }
        f.data = self.blobs.read(&blob).await.map_err(|e| {
            let BinaryError { message, retryable } = BinaryError::from(e);
            Failure {
                message: format!("data: {message}"),
                retry: retryable,
            }
        })?;
        Ok(())
    }

    /// Connected to the server, or (after a short wait: the first events
    /// may come before the connection is made) worth trying again later.
    async fn connected(&self) -> Result<(), Failure> {
        if self.client.connection_state() == async_nats::connection::State::Connected
            || kit::wait_connected(&self.client, CONNECT_GRACE).await
        {
            return Ok(());
        }
        Err(Failure::again("not connected to the NATS server"))
    }

    /// The payload as sent: encoded by the codec, if any.
    fn encoded(&self, payload: &PluginPayload) -> Result<PluginPayload, Failure> {
        let Some(codec) = &self.codec else {
            return Ok(payload.clone());
        };
        match codec.process(payload) {
            Ok(mut outcome) => {
                if let Some(why) = outcome.dropped.first() {
                    return Err(Failure::refused(format!("the codec: {why}")));
                }
                match outcome.outputs.len() {
                    1 => Ok(outcome.outputs.remove(0)),
                    n => Err(Failure::refused(format!(
                        "the codec made {n} messages, not one"
                    ))),
                }
            }
            Err(CodecFailure { message, retry }) => Err(Failure {
                message: format!("the codec: {message}"),
                retry,
            }),
        }
    }

    /// The subject: the event's (within `allowed_subjects`), else the
    /// setting's.
    fn subject(&self, event: Option<String>) -> Result<String, Failure> {
        match event {
            Some(s) => {
                if self.allowed.is_empty() {
                    return Err(Failure::refused(format!(
                        "the event names subject {s:?}, but events may name their subject only within allowed_subjects, and none are set"
                    )));
                }
                subject::check(&s, false).map_err(Failure::refused)?;
                self.allowed.admit(&s).map_err(Failure::refused)?;
                Ok(s)
            }
            None => self.settings.subject.clone().ok_or_else(|| {
                Failure::refused("the event names no subject, and the node has none")
            }),
        }
    }

    fn headers(&self, event: Option<&Value>) -> Result<HeaderMap, Failure> {
        let mut headers = self.settings.headers.clone();
        if let Some(h) = event {
            headers_from(h, &mut headers).map_err(Failure::refused)?;
        }
        request::carry(&mut headers, trace::current().as_ref());
        Ok(headers)
    }

    /// Sends one event (its id names a JetStream message).
    pub async fn deliver(&self, event_id: &str, payload: &PluginPayload) -> Result<(), Failure> {
        let payload = self.encoded(payload)?;
        let mut f = fields_of(&payload).map_err(Failure::refused)?;
        self.read_blob(&mut f).await?;
        // A request has a span of its own.
        let name = match self.settings.mode {
            Mode::Request => return self.send(event_id, f).await,
            Mode::Kv => "kv",
            Mode::Object => "put object",
            Mode::Publish | Mode::Reply | Mode::Jetstream => "publish",
        };
        let mut span = trace::producer(name).with("messaging.system", "nats");
        let to = f.subject.as_ref().or(self.settings.subject.as_ref());
        if let Some(to) = to.or(self.settings.bucket.as_ref()) {
            span.set("messaging.destination.name", to);
        }
        span.run(self.send(event_id, f)).await
    }

    async fn send(&self, event_id: &str, f: Fields) -> Result<(), Failure> {
        match self.settings.mode {
            Mode::Publish => {
                let subject = self.subject(f.subject.clone())?;
                let headers = self.headers(f.headers.as_ref())?;
                self.publish(subject, headers, f.data).await
            }
            Mode::Reply => {
                let reply = f.reply.clone().ok_or_else(|| {
                    Failure::refused("the event has no reply subject (a request's `reply`)")
                })?;
                subject::check(&reply, false).map_err(Failure::refused)?;
                let headers = self.headers(f.headers.as_ref())?;
                self.publish(reply, headers, f.data).await
            }
            Mode::Request => {
                let subject = self.subject(f.subject.clone())?;
                let headers = self.headers(f.headers.as_ref())?;
                request::request(
                    &self.client,
                    subject,
                    headers,
                    f.data,
                    self.settings.request_timeout,
                )
                .await
                .map(|_| ())
                .map_err(|RequestFailure { message, retry, .. }| Failure { message, retry })
            }
            Mode::Jetstream => self.jetstream(event_id, f).await,
            Mode::Kv => self.kv(f).await,
            Mode::Object => self.object(f).await,
        }
    }

    async fn publish(
        &self,
        subject: String,
        headers: HeaderMap,
        data: Vec<u8>,
    ) -> Result<(), Failure> {
        self.connected().await?;
        self.client
            .publish_with_headers(subject.clone(), headers, data.into())
            .await
            .map_err(|e| Failure::again(format!("{subject}: {e}")))?;
        if self.settings.flush {
            tokio::time::timeout(self.settings.connection.api_timeout(), self.client.flush())
                .await
                .map_err(|_| Failure::again("the server didn't answer in time"))?
                .map_err(|e| Failure::again(e.to_string()))?;
        }
        Ok(())
    }

    async fn jetstream(&self, event_id: &str, f: Fields) -> Result<(), Failure> {
        self.connected().await?;
        let subject = self.subject(f.subject.clone())?;
        let headers = self.headers(f.headers.as_ref())?;
        let mut message = jetstream::message::PublishMessage::build()
            .payload(f.data.into())
            .headers(headers);
        let id = f.msg_id.or_else(|| {
            (self.settings.deduplicate && !event_id.is_empty()).then(|| event_id.into())
        });
        if let Some(id) = id {
            message = message.message_id(id);
        }
        if let Some(stream) = &self.settings.expected_stream {
            message = message.expected_stream(stream.as_str());
        }
        if let Some(seq) = f.expected_last_sequence {
            message = message.expected_last_sequence(seq);
        }
        let ack = self
            .js
            .send_publish(subject.clone(), message)
            .await
            .map_err(|e| Failure::again(format!("{subject}: {e}")))?
            .await;
        match ack {
            Ok(ack) => {
                if ack.duplicate {
                    log::debug!("{subject}: a duplicate of {} (kept once)", ack.sequence);
                }
                Ok(())
            }
            Err(e) => {
                let message = format!("{subject}: {e}");
                match e.kind() {
                    PublishErrorKind::WrongLastSequence
                    | PublishErrorKind::WrongLastMessageId
                    | PublishErrorKind::MaxPayloadExceeded => Err(Failure::refused(message)),
                    _ => Err(Failure::again(message)),
                }
            }
        }
    }

    async fn kv_store(&self) -> Result<&jetstream::kv::Store, Failure> {
        let bucket = self.settings.bucket.as_deref().unwrap_or_default();
        self.kv
            .get_or_try_init(|| async {
                self.js
                    .get_key_value(bucket)
                    .await
                    .map_err(|e| Failure::again(format!("bucket {bucket}: {e}")))
            })
            .await
    }

    async fn kv(&self, f: Fields) -> Result<(), Failure> {
        self.connected().await?;
        let key = f
            .key
            .or_else(|| self.settings.key.clone())
            .ok_or_else(|| Failure::refused("the event names no key, and the node has none"))?;
        subject::check(&key, false).map_err(|e| Failure::refused(format!("key: {e}")))?;
        let operation = match &f.operation {
            Some(o) => Operation::parse(o).map_err(Failure::refused)?,
            None => self.settings.operation,
        };
        let store = self.kv_store().await?;
        let failed = |e: &dyn std::fmt::Display, final_: bool| Failure {
            message: format!("{key}: {e}"),
            retry: !final_,
        };
        use jetstream::kv::{CreateErrorKind, UpdateErrorKind};
        match operation {
            Operation::Put => store
                .put(&key, f.data.into())
                .await
                .map(|_| ())
                .map_err(|e| failed(&e, false)),
            Operation::Create => store
                .create(&key, f.data.into())
                .await
                .map(|_| ())
                .map_err(|e| {
                    let final_ = matches!(
                        e.kind(),
                        CreateErrorKind::AlreadyExists | CreateErrorKind::InvalidKey
                    );
                    failed(&e, final_)
                }),
            Operation::Update => {
                let revision = f.revision.ok_or_else(|| {
                    Failure::refused(format!("{key}: an update needs the event's revision"))
                })?;
                store
                    .update(&key, f.data.into(), revision)
                    .await
                    .map(|_| ())
                    .map_err(|e| {
                        let final_ = matches!(
                            e.kind(),
                            UpdateErrorKind::WrongLastRevision | UpdateErrorKind::InvalidKey
                        );
                        failed(&e, final_)
                    })
            }
            Operation::Delete => store
                .delete_expect_revision(&key, f.revision)
                .await
                .map_err(|e| failed(&e, false)),
            Operation::Purge => store
                .purge_expect_revision(&key, f.revision)
                .await
                .map_err(|e| failed(&e, false)),
        }
    }

    async fn object(&self, f: Fields) -> Result<(), Failure> {
        self.connected().await?;
        let name = f
            .name
            .or_else(|| self.settings.name.clone())
            .ok_or_else(|| Failure::refused("the event names no object, and the node has none"))?;
        let bucket = self.settings.bucket.as_deref().unwrap_or_default();
        let store = self
            .objects
            .get_or_try_init(|| async {
                self.js
                    .get_object_store(bucket)
                    .await
                    .map_err(|e| Failure::again(format!("object store {bucket}: {e}")))
            })
            .await?;
        let headers = self.headers(f.headers.as_ref())?;
        let meta = jetstream::object_store::ObjectMetadata {
            name: name.clone(),
            description: f.description,
            metadata: f.metadata,
            headers: (!headers.is_empty()).then_some(headers),
            ..Default::default()
        };
        let mut data: &[u8] = &f.data;
        store.put(meta, &mut data).await.map(|_| ()).map_err(|e| {
            use jetstream::object_store::PutErrorKind;
            let final_ = matches!(e.kind(), PutErrorKind::InvalidName);
            Failure {
                message: format!("{name}: {e}"),
                retry: !final_,
            }
        })
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;

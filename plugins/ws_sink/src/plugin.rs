//! The SDK's `Sink`: each event becomes one WebSocket message, acknowledged
//! once it's written (`ack: write`) or once the server replied (`ack: reply`).

use crate::config::{MessageType, Settings, within};
use crate::conn::{Failure, Pool, new_id};
use crate::json_path;
use flwrs_plugin::plugin::blob::Blobs;
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest, SchemaDefinition};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SinkError};
use flwrs_plugin::plugin::trace::{self, Span};
use flwrs_plugin::schema::payload::field_value::Value as Pb;
use flwrs_plugin::schema::payload::{FieldValue, PluginPayload};
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::sink::plugin::Sink;
use flwrs_plugin_kit::binary::{self, BinaryError};
use flwrs_types::value::Value;
use std::sync::Arc;
use tokio_tungstenite::tungstenite::Message;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The input schema, as packaged.
pub const IN_SCHEMA: &str = include_str!("../schema/in.json");

pub fn in_schema() -> SchemaDefinition {
    flwrs_plugin::schema::rules::parse_json(IN_SCHEMA)
        .expect("schema/in.json is valid (tested)")
        .into()
}

/// What an event asks for, checked.
#[derive(Debug, PartialEq)]
pub struct Outgoing {
    pub url: String,
    pub message: Message,
    /// ack reply: the id the reply must carry.
    pub id: Option<String>,
}

pub struct WsSink {
    settings: Arc<Settings>,
    pool: Option<Arc<Pool>>,
    blobs: Blobs,
}

/// The event with its message's bytes in `data`: `data` (bytes or text; a
/// blob reference too, from an unmapped edge) or `data_blob` (a blob
/// reference, or bytes from a producer of bytes), blobs read from the hub's
/// store. An event setting both is refused for good.
pub async fn with_data(
    payload: &PluginPayload,
    blobs: &Blobs,
) -> Result<PluginPayload, BinaryError> {
    let set = |key: &str| {
        payload
            .fields
            .iter()
            .position(|f| f.key == key && f.value.as_ref().is_some_and(|v| v.value.is_some()))
    };
    let (data, blob) = (set("data"), set("data_blob"));
    let at = match (data, blob) {
        (Some(_), Some(_)) => {
            return Err(BinaryError {
                message: "both data and data_blob are set: send one".into(),
                retryable: false,
            });
        }
        (Some(i), None) | (None, Some(i)) => i,
        (None, None) => return Ok(payload.clone()),
    };
    let value = payload.fields[at].value.as_ref().expect("set");
    let mut out = payload.clone();
    if blob.is_none() && !binary::is_blob(value) {
        return Ok(out);
    }
    if !matches!(
        value.value,
        Some(Pb::Bytes(_) | Pb::String(_) | Pb::BlobRef(_))
    ) {
        return Err(BinaryError {
            message: "data_blob must be a blob reference (or bytes)".into(),
            retryable: false,
        });
    }
    let bytes = binary::read(value, blobs).await?.unwrap_or_default();
    out.fields[at].key = "data".into();
    out.fields[at].value = Some(FieldValue {
        value: Some(Pb::Bytes(bytes)),
    });
    Ok(out)
}

impl WsSink {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings: Arc::new(settings),
            pool: None,
            blobs: Blobs::new(),
        }
    }

    /// Puts a recorded trace's `traceparent` into the JSON at
    /// `traceparent_path`, if set. A message it can't go into (not a JSON
    /// object, too large with it) goes out as it is.
    fn carry(&self, message: &mut Message, span: &Span) {
        let Some(path) = self.settings.traceparent_path.as_ref() else {
            return;
        };
        let data: &[u8] = match &*message {
            Message::Text(t) => t.as_bytes(),
            Message::Binary(b) => b,
            _ => return,
        };
        if !span.is_recorded() {
            return;
        }
        let Ok(mut json) = serde_json::from_slice::<serde_json::Value>(data) else {
            return;
        };
        let carried = json_path::get(&json, path).and_then(|v| v.as_str());
        let Some(value) = span.traceparent_over(carried) else {
            return;
        };
        if json_path::set(&mut json, path, value.into()).is_err() {
            return;
        }
        let text = json.to_string();
        if text.len() <= self.settings.max_message_bytes {
            *message = match message {
                Message::Binary(_) => Message::Binary(text.into_bytes().into()),
                _ => Message::Text(text.into()),
            };
        }
    }

    /// The message for an event, or why it can never be sent.
    pub fn outgoing(&self, payload: &PluginPayload) -> Result<Outgoing, String> {
        let s = &self.settings;
        let Value::Object(fields) = Value::from_payload(payload) else {
            unreachable!("a payload is an object")
        };
        let (mut url, mut data, mut kind, mut id) = (None, vec![], s.message_type, None);
        for (key, value) in fields {
            match (key.as_str(), value) {
                (_, Value::Null) => {}
                ("url", Value::String(u)) if u.is_empty() => {}
                ("url", Value::String(u)) => url = Some(u),
                ("data", Value::Bytes(b)) => data = b,
                ("data", Value::String(t)) => data = t.into_bytes(),
                ("message_type", Value::String(t)) => {
                    kind = match t.as_str() {
                        "text" => MessageType::Text,
                        "binary" => MessageType::Binary,
                        "" => kind,
                        other => {
                            return Err(format!(
                                "message_type must be text or binary, not {other:?}"
                            ));
                        }
                    }
                }
                ("correlation_id", Value::String(c)) if !c.is_empty() => id = Some(c),
                ("correlation_id", Value::String(_)) => {}
                (k @ ("url" | "data" | "message_type" | "correlation_id"), v) => {
                    return Err(format!("{k} has the wrong type ({})", v.type_name()));
                }
                _ => {}
            }
        }
        let url = match url {
            None => s.url.clone(),
            Some(u) if u == s.url => u,
            Some(u) if s.allowed_urls.is_empty() => {
                return Err(format!(
                    "the event names url {u:?}, but events may name their url only within allowed_urls, and none are set"
                ));
            }
            Some(u) => {
                crate::config::check_url(&u)?;
                if !s.allowed_urls.iter().any(|p| within(p, &u)) {
                    return Err(format!("url {u:?} isn't within allowed_urls"));
                }
                u
            }
        };
        let id = match &s.reply {
            None => None,
            Some(reply) => {
                let id = id.unwrap_or_else(new_id);
                match &reply.request_id_path {
                    Some(path) => {
                        let mut json: serde_json::Value =
                            serde_json::from_slice(&data).map_err(|e| {
                                format!(
                                    "ack reply puts the id into the data, which must be JSON: {e}"
                                )
                            })?;
                        json_path::set(&mut json, path, serde_json::Value::String(id.clone()))
                            .map_err(|e| format!("request_id_path: {e}"))?;
                        data = serde_json::to_vec(&json).expect("JSON serializes");
                    }
                    // The data carries the id already (the event's correlation_id).
                    None if payload_has_id(payload) => {}
                    None => {
                        return Err(
                            "ack reply without request_id_path needs the event's correlation_id"
                                .into(),
                        );
                    }
                }
                Some(id)
            }
        };
        if data.len() > s.max_message_bytes {
            return Err(format!(
                "the message is too large: {} bytes, max_message_bytes is {}",
                data.len(),
                s.max_message_bytes
            ));
        }
        let message = match kind {
            MessageType::Binary => Message::Binary(data.into()),
            MessageType::Text => {
                let text = String::from_utf8(data)
                    .map_err(|_| "a text message must be UTF-8".to_string())?;
                Message::Text(text.into())
            }
        };
        Ok(Outgoing { url, message, id })
    }
}

fn payload_has_id(payload: &PluginPayload) -> bool {
    matches!(Value::from_payload(payload), Value::Object(fields)
        if fields.iter().any(|(k, v)| k == "correlation_id" && matches!(v, Value::String(s) if !s.is_empty())))
}

impl Sink for WsSink {
    fn initialize(
        &mut self,
        plugin_id: String,
        _: LogLevel,
    ) -> Result<InitializeRequest, InitializeError> {
        if self.pool.is_none() {
            self.pool = Some(Pool::start(self.settings.clone()));
        }
        let request = InitializeRequest::new()
            .with_id(plugin_id)
            .with_version(VERSION.to_string())
            .with_in_schema(in_schema());
        self.blobs = request.blobs();
        Ok(request)
    }

    fn shutdown(&mut self) -> Result<(), ShutdownError> {
        if let Some(pool) = &self.pool {
            pool.close_all();
        }
        Ok(())
    }

    fn version(&self) -> String {
        VERSION.to_string()
    }

    async fn consume_event(&self, event: InboundEvent) -> Result<(), SinkError> {
        let failure = |Failure { message, retryable }| {
            if retryable {
                SinkError::retryable(message)
            } else {
                SinkError::new(message)
            }
        };
        let payload = with_data(&event.payload, &self.blobs).await.map_err(|e| {
            failure(Failure {
                message: format!("reading the data: {e}"),
                retryable: e.retryable,
            })
        })?;
        let mut outgoing = self.outgoing(&payload).map_err(SinkError::new)?;
        let mut span = trace::producer("send");
        self.carry(&mut outgoing.message, &span);
        let pool = self
            .pool
            .as_ref()
            .ok_or_else(|| SinkError::retryable("not started yet"))?;
        let conn = pool.get(&outgoing.url).map_err(failure)?;
        let reply = self.settings.reply.as_ref().zip(outgoing.id);
        span.run(async { conn.send(outgoing.message, reply).await.map_err(failure) })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Args;
    use clap::Parser;

    fn sink(extra: &[&str]) -> WsSink {
        let dir = tempfile::tempdir().unwrap();
        let allowed = dir.path().join("allowed.json");
        std::fs::write(&allowed, r#"["ws://other/api/"]"#).unwrap();
        let allowed = allowed.to_string_lossy().into_owned();
        let mut argv = vec![
            "s",
            "--id",
            "n",
            "--port",
            "1",
            "--url",
            "ws://main/x",
            "--allowed-urls",
            &allowed,
        ];
        argv.extend_from_slice(extra);
        WsSink::new(
            Args::try_parse_from(argv)
                .unwrap()
                .settings_with(None)
                .unwrap(),
        )
    }

    fn payload(fields: Vec<(&str, Value)>) -> PluginPayload {
        Value::Object(
            fields
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        )
        .into_payload()
        .unwrap()
    }

    #[test]
    fn the_schema_file_is_valid() {
        let schema = flwrs_plugin::schema::rules::parse_json(IN_SCHEMA).unwrap();
        assert!(flwrs_plugin::schema::rules::check_well_formed(&schema).is_empty());
    }

    #[test]
    fn a_recorded_trace_goes_into_the_json() {
        let recorder = trace::Recorder::default();
        let span = recorder.context().start(trace::SpanKind::Producer, "p");
        let carried = |s: &WsSink, text: &str| {
            let mut m = Message::Text(text.to_string().into());
            s.carry(&mut m, &span);
            m.into_text().unwrap().to_string()
        };
        let s = sink(&["--traceparent-path", "meta.trace"]);
        let ours = span.traceparent().unwrap();
        assert_eq!(
            carried(&s, "{}"),
            format!(r#"{{"meta":{{"trace":"{ours}"}}}}"#)
        );
        for untouched in ["plain text", "[1]"] {
            assert_eq!(carried(&s, untouched), untouched);
        }
        assert_eq!(carried(&sink(&[]), "{}"), "{}");
    }

    #[test]
    fn builds_messages() {
        let s = sink(&[]);
        let o = s
            .outgoing(&payload(vec![("data", Value::String("hi".into()))]))
            .unwrap();
        assert_eq!(
            (o.url.as_str(), o.message, o.id),
            ("ws://main/x", Message::Text("hi".into()), None)
        );
        let o = s
            .outgoing(&payload(vec![
                ("url", Value::String("ws://other/api/7".into())),
                ("data", Value::Bytes(vec![0xff])),
                ("message_type", Value::String("binary".into())),
            ]))
            .unwrap();
        assert_eq!(o.message, Message::Binary(vec![0xff].into()));
        let bad_text = payload(vec![("data", Value::Bytes(vec![0xff]))]);
        assert!(s.outgoing(&bad_text).unwrap_err().contains("UTF-8"));
        for url in ["ws://other/apix", "ws://evil/api/", "http://other/api/"] {
            assert!(
                s.outgoing(&payload(vec![("url", Value::String(url.into()))]))
                    .is_err(),
                "{url}"
            );
        }
    }

    #[test]
    fn reply_ids() {
        let s = sink(&[
            "--ack",
            "reply",
            "--reply-id-path",
            "id",
            "--request-id-path",
            "id",
        ]);
        let o = s
            .outgoing(&payload(vec![("data", Value::String(r#"{"x":1}"#.into()))]))
            .unwrap();
        let id = o.id.unwrap();
        let Message::Text(text) = o.message else {
            panic!()
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            serde_json::json!({"x": 1, "id": id})
        );
        let o = s
            .outgoing(&payload(vec![
                ("data", Value::String(r#"{"x":1}"#.into())),
                ("correlation_id", Value::String("c7".into())),
            ]))
            .unwrap();
        assert_eq!(o.id.as_deref(), Some("c7"));
        assert!(
            s.outgoing(&payload(vec![("data", Value::String("not json".into()))]))
                .unwrap_err()
                .contains("JSON")
        );
        let s = sink(&["--ack", "reply", "--reply-id-path", "id"]);
        assert!(
            s.outgoing(&payload(vec![("data", Value::String("{}".into()))]))
                .unwrap_err()
                .contains("correlation_id")
        );
    }

    #[tokio::test]
    async fn data_from_either_field_but_not_both() {
        let blobs = Blobs::new();
        let blob = || {
            Value::Blob(flwrs_plugin::schema::payload::BlobRef {
                id: "b1".into(),
                size: 2,
                ..Default::default()
            })
        };
        // Bytes in data_blob (from a producer of bytes) become data.
        let p = with_data(
            &payload(vec![("data_blob", Value::Bytes(b"hi".to_vec()))]),
            &blobs,
        )
        .await
        .unwrap();
        let o = sink(&[]).outgoing(&p).unwrap();
        assert_eq!(o.message, Message::Text("hi".into()));
        // Plain data passes as it is.
        let plain = payload(vec![("data", Value::String("x".into()))]);
        assert_eq!(with_data(&plain, &blobs).await.unwrap(), plain);
        // Both: refused for good.
        let both = payload(vec![
            ("data", Value::String("x".into())),
            ("data_blob", blob()),
        ]);
        assert!(!with_data(&both, &blobs).await.unwrap_err().retryable);
        // A blob is read through the hub (none here), in either field.
        for key in ["data", "data_blob"] {
            let e = with_data(&payload(vec![(key, blob())]), &blobs)
                .await
                .unwrap_err();
            assert!(e.message.starts_with("blob:"), "{e}");
        }
        let wrong = payload(vec![("data_blob", Value::Bool(true))]);
        assert!(!with_data(&wrong, &blobs).await.unwrap_err().retryable);
    }
}

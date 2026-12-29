//! The sink: each event is logged (and acked once it's committed), then
//! handed to the event log's followers. Blob references in a payload are
//! read first (`keep_blobs`), so the log keeps what they held: the hub
//! deletes a blob once its event is acknowledged.

use crate::settings::Settings;
use crate::store::{Received, Store, now_ms, search_text};
use flwrs_plugin::plugin::blob::Blobs;
use flwrs_plugin::plugin::core::{InboundEvent, InitializeRequest, SchemaDefinition};
use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SinkError};
use flwrs_plugin::plugin::event_log::EventLog;
use flwrs_plugin::plugin::trace;
use flwrs_plugin::schema::payload::{
    BlobRef, FieldValue, MapValue, PluginPayload, field_value::Value as V,
};
use flwrs_plugin::schema::protocol::EventLogFeatures;
use flwrs_plugin::schema::protocol::log_level::Enum as LogLevel;
use flwrs_plugin::sink::plugin::Sink;
use flwrs_plugin_kit::binary::BinaryError;
use prost::Message;
use std::collections::HashMap;
use std::sync::Arc;

/// A log line's payload is cut here.
const MAX_LOG_LINE: usize = 1024;

pub struct DebugSink {
    store: Arc<Store>,
    log: EventLog,
    settings: Settings,
    /// Reads the blobs payloads refer to.
    blobs: Blobs,
}

/// What a blob reference is kept as: its JSON form (`{"blob": {"id", "size",
/// "sha256"?, "content_type"?}}`, as an object) with its contents beside
/// `blob`: `text` (UTF-8) or `base64` (BYTES, which JSON shows as base64), or
/// the `error` that kept them from being read.
enum Contents {
    Text(String),
    Bytes(Vec<u8>),
    Error(String),
}

/// Every blob reference in a value, nested ones too.
fn collect(value: &FieldValue, out: &mut Vec<BlobRef>) {
    match &value.value {
        Some(V::BlobRef(r)) => out.push(r.clone()),
        Some(V::Array(a)) => a.value.iter().for_each(|v| collect(v, out)),
        Some(V::Map(m) | V::Object(m)) => m.value.values().for_each(|v| collect(v, out)),
        _ => {}
    }
}

/// Each blob reference replaced by an object of it and its contents.
fn replace(value: &mut FieldValue, read: &HashMap<String, Contents>) {
    match &mut value.value {
        Some(V::BlobRef(r)) => {
            let Some(contents) = read.get(&r.id) else {
                return;
            };
            let (key, kept) = match contents {
                Contents::Text(t) => ("text", V::String(t.clone())),
                Contents::Bytes(b) => ("base64", V::Bytes(b.clone())),
                Contents::Error(e) => ("error", V::String(e.clone())),
            };
            let text = |s: String| FieldValue {
                value: Some(V::String(s)),
            };
            let mut reference = MapValue::default();
            reference.value.insert("id".into(), text(r.id.clone()));
            reference.value.insert(
                "size".into(),
                FieldValue {
                    value: Some(V::U64(r.size)),
                },
            );
            if !r.sha256.is_empty() {
                let hex = r.sha256.iter().map(|b| format!("{b:02x}")).collect();
                reference.value.insert("sha256".into(), text(hex));
            }
            if !r.content_type.is_empty() {
                reference
                    .value
                    .insert("content_type".into(), text(r.content_type.clone()));
            }
            let mut object = MapValue::default();
            object.value.insert(
                "blob".into(),
                FieldValue {
                    value: Some(V::Object(reference)),
                },
            );
            object
                .value
                .insert(key.into(), FieldValue { value: Some(kept) });
            value.value = Some(V::Object(object));
        }
        Some(V::Array(a)) => a.value.iter_mut().for_each(|v| replace(v, read)),
        Some(V::Map(m) | V::Object(m)) => m.value.values_mut().for_each(|v| replace(v, read)),
        _ => {}
    }
}

/// The payload's blob references replaced by their contents (see
/// [`Contents`]); `false` when they wouldn't fit `max_bytes` with the rest
/// (then nothing is read: the payload is kept without contents). A read
/// that may work later fails the event (retryable); one that never will is
/// kept as its error.
pub async fn keep_blob_contents(
    payload: &mut PluginPayload,
    blobs: &Blobs,
    max_bytes: u32,
) -> Result<bool, SinkError> {
    let mut refs = vec![];
    for field in &payload.fields {
        if let Some(value) = &field.value {
            collect(value, &mut refs);
        }
    }
    if refs.is_empty() {
        return Ok(true);
    }
    let total = refs.iter().fold(payload.encoded_len() as u64, |sum, r| {
        sum.saturating_add(r.size)
    });
    if total > u64::from(max_bytes) {
        return Ok(false);
    }
    let mut read = HashMap::new();
    for r in refs {
        if read.contains_key(&r.id) {
            continue;
        }
        let contents = match blobs.read(&r).await {
            Ok(data) => match String::from_utf8(data) {
                Ok(text) => Contents::Text(text),
                Err(e) => Contents::Bytes(e.into_bytes()),
            },
            Err(e) => {
                let e = BinaryError::from(e);
                if e.retryable {
                    return Err(SinkError::retryable(format!(
                        "blob {}: {}",
                        r.id, e.message
                    )));
                }
                Contents::Error(e.message)
            }
        };
        read.insert(r.id, contents);
    }
    for field in &mut payload.fields {
        if let Some(value) = &mut field.value {
            replace(value, &read);
        }
    }
    Ok(true)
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
            blobs: Blobs::new(),
        })
    }
}

impl Sink for DebugSink {
    fn initialize(
        &mut self,
        id: String,
        _log_level: LogLevel,
    ) -> Result<InitializeRequest, InitializeError> {
        let request = InitializeRequest::new()
            .with_id(id)
            .with_version(env!("CARGO_PKG_VERSION").into())
            .with_in_schema(SchemaDefinition::from(self.settings.in_schema.clone()))
            .with_event_log(self.log.clone());
        self.blobs = request.blobs();
        Ok(request)
    }

    async fn consume_event(&self, event: InboundEvent) -> Result<(), SinkError> {
        let size = event.payload.encoded_len() as u32;
        let mut payload = event.payload;
        let fits = !self.settings.keep_blobs
            || keep_blob_contents(&mut payload, &self.blobs, self.settings.max_payload_bytes)
                .await?;
        let received = Received {
            receive_ms: now_ms(),
            size,
            metadata: event.metadata.unwrap_or_default(),
            attempt: event.attempt,
            payload,
            omit: !fits,
        };
        let store = self.store.clone();
        let entry = trace::client("append")
            .with("db.system.name", "sqlite")
            .run(async {
                tokio::task::spawn_blocking(move || store.append(received))
                    .await
                    .map_err(|e| SinkError::retryable(format!("logging the event failed: {e}")))?
                    .map_err(|e| SinkError::retryable(format!("logging the event failed: {e}")))
            })
            .await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use flwrs_plugin::schema::payload::{ArrayValue, Field};

    fn blob(id: &str, size: u64) -> FieldValue {
        FieldValue {
            value: Some(V::BlobRef(BlobRef {
                id: id.into(),
                size,
                ..Default::default()
            })),
        }
    }

    fn payload(fields: Vec<(&str, FieldValue)>) -> PluginPayload {
        PluginPayload {
            fields: fields
                .into_iter()
                .map(|(k, v)| Field {
                    key: k.into(),
                    value: Some(v),
                })
                .collect(),
        }
    }

    #[test]
    fn blob_references_are_replaced_by_their_contents() {
        let mut p = payload(vec![
            ("a", blob("t", 2)),
            (
                "list",
                FieldValue {
                    value: Some(V::Array(ArrayValue {
                        value: vec![blob("b", 2), blob("t", 2)],
                    })),
                },
            ),
        ]);
        let read = HashMap::from([
            ("t".to_string(), Contents::Text("hi".into())),
            ("b".to_string(), Contents::Bytes(vec![0, 255])),
        ]);
        for field in &mut p.fields {
            replace(field.value.as_mut().unwrap(), &read);
        }
        let json =
            flwrs_types::json::to_json(&flwrs_types::value::Value::from_payload(&p)).unwrap();
        assert_eq!(json["a"]["text"], "hi");
        assert_eq!(json["a"]["blob"]["id"], "t");
        assert_eq!(json["list"][0]["base64"], "AP8=");
        assert_eq!(json["list"][1]["text"], "hi");
    }

    #[test]
    fn unreadable_or_too_large_blobs() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let blobs = Blobs::new();
        rt.block_on(async {
            // Without a hub (the plugin stopping): never readable, kept as its error.
            let mut p = payload(vec![("a", blob("x", 3))]);
            assert!(keep_blob_contents(&mut p, &blobs, 1024).await.unwrap());
            let Some(V::Object(o)) = &p.fields[0].value.as_ref().unwrap().value else {
                panic!("{p:?}")
            };
            assert!(
                o.value.contains_key("blob") && o.value.contains_key("error"),
                "{o:?}"
            );
            // Larger than max_payload_bytes with the rest: nothing read.
            let mut p = payload(vec![("a", blob("x", 2000))]);
            let before = p.clone();
            assert!(!keep_blob_contents(&mut p, &blobs, 1024).await.unwrap());
            assert_eq!(p, before);
        });
    }
}

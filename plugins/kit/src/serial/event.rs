//! The payload schemas a packet schema gives, and the events that fill them.
//! Events from the device (the source's, the transform's outputs):
//!
//! - Always `receive_time`: when the message's last byte was read.
//! - Raw (no fields): `data` (bytes), or `text` for lines.
//! - Fields: one key per emitted field. Message types: `message` (the
//!   type's name) and one object per type with its fields (null for the
//!   others).
//! - `raw` (the message's bytes) with `include_raw`, or when a message that
//!   doesn't decode is sent anyway (`on_decode_error = raw`), with
//!   `decode_error`.
//! - The transform's outputs also say which command they reply to
//!   (`reply_to`, null for messages nobody asked for).
//!
//! Command events (the sink's and the transform's input): `command` (the
//! command type) and one object per type with its fields; without command
//! types, `data` (bytes) or `text`.

use super::decode::{Decoded, Values};
use super::packet::{Commands, Field, Layout, Message, Packet, WireType};
use clap::ValueEnum;
use flwrs_plugin::schema::payload::field_type::Enum as FieldType;
use flwrs_plugin::schema::payload::field_value::Value;
use flwrs_plugin::schema::payload::{
    Field as PayloadField, FieldDefinition, FieldValue, MapValue, PluginPayload, SchemaDefinition,
};
use serde::Deserialize;
use std::time::SystemTime;

/// What happens to a message that the packet schema doesn't fit.
#[derive(ValueEnum, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum OnDecodeError {
    /// Sent with its bytes in `raw` and the reason in `decode_error`.
    #[default]
    #[value(name = "raw")]
    Raw,
    /// Counted and logged (at most once a minute).
    #[value(name = "drop")]
    Drop,
    /// Logged as an error each time (the node's logs show it).
    #[value(name = "error")]
    Error,
}

/// The settings that shape the events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Shape {
    pub include_raw: bool,
    pub on_decode_error: OnDecodeError,
    /// Events say which command they reply to (the transform's).
    pub reply_to: bool,
}

pub const RECEIVE_TIME: &str = "receive_time";
pub const REPLY_TO: &str = "reply_to";

fn def(key: &str, t: FieldType, description: &str) -> FieldDefinition {
    FieldDefinition {
        key: key.into(),
        description: description.into(),
        r#type: t as i32,
        ..Default::default()
    }
}

pub(crate) fn field_type(wire_type: WireType, f: &Field) -> FieldType {
    if f.names.is_some() {
        return FieldType::String;
    }
    if f.scale.is_some() || f.add.is_some() {
        return FieldType::F64;
    }
    match wire_type {
        WireType::Int(t) => match (t.signed && f.mask.is_none() && f.shift == 0, t.bytes) {
            (false, 1..=4) => FieldType::U32,
            (false, _) => FieldType::U64,
            (true, 1..=4) => FieldType::I32,
            (true, _) => FieldType::I64,
        },
        WireType::Float { bytes: 4, .. } => FieldType::F32,
        WireType::Float { .. } | WireType::TextFloat => FieldType::F64,
        WireType::Bytes => FieldType::Bytes,
        WireType::Str | WireType::TextStr => FieldType::String,
        WireType::TextInt => FieldType::I64,
        WireType::TextUint => FieldType::U64,
        WireType::TextBool => FieldType::Bool,
        WireType::Skip => unreachable!("skipped bytes aren't emitted"),
    }
}

fn message_fields(m: &Message) -> Vec<FieldDefinition> {
    definitions(m.fields.iter().filter(|f| f.emit))
}

fn definitions<'a>(fields: impl Iterator<Item = &'a Field>) -> Vec<FieldDefinition> {
    fields
        .map(|f| {
            def(
                &f.name,
                field_type(f.wire_type, f),
                f.description.as_deref().unwrap_or(""),
            )
        })
        .collect()
}

pub fn out_schema(packet: &Packet, shape: Shape) -> SchemaDefinition {
    let mut fields = vec![def(
        RECEIVE_TIME,
        FieldType::Datetime,
        "When the message's last byte was read",
    )];
    if shape.reply_to {
        fields.push(def(
            REPLY_TO,
            FieldType::String,
            "The command this replies to (null: a message nobody asked for)",
        ));
    }
    match &packet.layout {
        Layout::Raw if packet.is_text() => fields.push(def(
            "text",
            FieldType::String,
            "The line (invalid UTF-8 replaced)",
        )),
        Layout::Raw => fields.push(def("data", FieldType::Bytes, "The message's bytes")),
        Layout::Single(m) => fields.extend(message_fields(m)),
        Layout::Messages(messages) => {
            fields.push(def(
                "message",
                FieldType::String,
                "The message type: which of the objects below is set",
            ));
            for m in messages {
                let inner = message_fields(m);
                if !inner.is_empty() {
                    let mut d = def(
                        &m.name,
                        FieldType::Object,
                        m.description.as_deref().unwrap_or(""),
                    );
                    d.object_fields = inner;
                    fields.push(d);
                }
            }
        }
    }
    if !matches!(packet.layout, Layout::Raw) {
        if shape.include_raw || shape.on_decode_error == OnDecodeError::Raw {
            fields.push(def("raw", FieldType::Bytes, "The whole message's bytes"));
        }
        if shape.on_decode_error == OnDecodeError::Raw {
            fields.push(def(
                "decode_error",
                FieldType::String,
                "Why the message didn't decode (its fields are then null)",
            ));
        }
    }
    SchemaDefinition { fields }
}

/// The schema of command events.
pub fn in_schema(packet: &Packet) -> SchemaDefinition {
    let fields = match &packet.commands {
        Commands::Raw => vec![
            def(
                "data",
                FieldType::Bytes,
                "The command's bytes (its body: the framing is put around it); or text",
            ),
            def(
                "text",
                FieldType::String,
                "The command as text (its body: the framing is put around it); or data",
            ),
        ],
        Commands::Types(commands) => {
            let mut fields = vec![def(
                "command",
                FieldType::String,
                "The command type: which of the objects below is read",
            )];
            for c in commands {
                let inner = definitions(c.event_fields());
                if !inner.is_empty() {
                    let mut d = def(
                        &c.name,
                        FieldType::Object,
                        c.description.as_deref().unwrap_or(""),
                    );
                    d.object_fields = inner;
                    fields.push(d);
                }
            }
            fields
        }
    };
    SchemaDefinition { fields }
}

fn value(v: Option<Value>) -> Option<FieldValue> {
    Some(FieldValue { value: v })
}

fn field(key: &str, v: Option<Value>) -> PayloadField {
    PayloadField {
        key: key.into(),
        value: value(v),
    }
}

fn timestamp(t: SystemTime) -> Value {
    let d = t.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    Value::DateTime(pbjson_types::Timestamp {
        seconds: d.as_secs() as i64,
        nanos: d.subsec_nanos() as i32,
    })
}

/// A message's event: decoded (`Ok`), not decoded (`Err` with the reason,
/// when sent anyway), or raw (`None`).
pub fn payload(
    packet: &Packet,
    shape: Shape,
    message: &[u8],
    decoded: Option<Result<&Decoded, &str>>,
    time: SystemTime,
    reply_to: Option<&str>,
) -> PluginPayload {
    let mut fields = vec![field(RECEIVE_TIME, Some(timestamp(time)))];
    if shape.reply_to {
        fields.push(field(REPLY_TO, reply_to.map(|r| Value::String(r.into()))));
    }
    let Some(decoded) = decoded else {
        fields.push(if packet.is_text() {
            field(
                "text",
                Some(Value::String(String::from_utf8_lossy(message).into())),
            )
        } else {
            field("data", Some(Value::Bytes(message.to_vec())))
        });
        return PluginPayload { fields };
    };
    let ok = decoded.ok();
    match &packet.layout {
        Layout::Raw => unreachable!("raw packets have nothing decoded"),
        Layout::Single(m) => fields.extend(values_of(m, ok.map(|d| &d.values))),
        Layout::Messages(messages) => {
            let name = ok.and_then(|d| d.message.clone());
            fields.push(field("message", name.clone().map(Value::String)));
            for m in messages {
                if !m.fields.iter().any(|f| f.emit) {
                    continue;
                }
                let mine = ok.filter(|_| name.as_deref() == Some(m.name.as_str()));
                let object = mine.map(|d| {
                    Value::Object(MapValue {
                        value: d
                            .values
                            .iter()
                            .map(|(k, v)| (k.clone(), FieldValue { value: v.clone() }))
                            .collect(),
                    })
                });
                fields.push(field(&m.name, object));
            }
        }
    }
    if shape.include_raw || shape.on_decode_error == OnDecodeError::Raw {
        // With `on_decode_error = raw` alone, only a message that didn't
        // decode carries its bytes: a decoded one has its fields.
        let bytes = (shape.include_raw || decoded.is_err()).then(|| Value::Bytes(message.to_vec()));
        fields.push(field("raw", bytes));
    }
    if shape.on_decode_error == OnDecodeError::Raw {
        let reason = decoded.err().map(|e| Value::String(e.into()));
        fields.push(field("decode_error", reason));
    }
    PluginPayload { fields }
}

/// A message's fields in schema order (null when not decoded).
fn values_of(m: &Message, values: Option<&Values>) -> Vec<PayloadField> {
    m.fields
        .iter()
        .filter(|f| f.emit)
        .map(|f| {
            let v = values.and_then(|vs| vs.iter().find(|(k, _)| *k == f.name)?.1.clone());
            field(&f.name, v)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::decode::decode;
    use super::*;
    use flwrs_plugin::schema::rules;
    use serde_json::json;

    fn keys(s: &SchemaDefinition) -> Vec<&str> {
        s.fields.iter().map(|f| f.key.as_str()).collect()
    }

    #[test]
    fn schemas_are_well_formed_and_match_their_events() {
        let shapes = [
            Shape::default(),
            Shape {
                include_raw: true,
                on_decode_error: OnDecodeError::Drop,
                reply_to: false,
            },
            Shape {
                include_raw: false,
                on_decode_error: OnDecodeError::Error,
                reply_to: true,
            },
        ];
        let packets = [
            (Packet::raw(), b"abc".to_vec()),
            (
                Packet::parse(&json!({"framing": {"type": "lines"}})).unwrap(),
                b"hello".to_vec(),
            ),
            (
                Packet::parse(&super::super::packet::tests::gy906()).unwrap(),
                vec![0x5A, 0x5A, 0x45, 0x04, 0x09, 0x74, 0x0A, 0x6B, 0xEF],
            ),
            (
                Packet::parse(&json!({
                    "framing": {"type": "binary", "size": 2},
                    "messages": [
                        {"name": "a", "fields": [{"name": "k", "type": "u1", "const": 1, "emit": false}, {"name": "v", "type": "s1"}]},
                        {"name": "b", "fields": [{"name": "k", "type": "u1"}]}
                    ]
                }))
                .unwrap(),
                vec![1, 0xFF],
            ),
        ];
        for (packet, message) in &packets {
            for shape in shapes {
                let schema = out_schema(packet, shape);
                assert!(rules::check_well_formed(&schema).is_empty(), "{schema:?}");
                let decoded = decode(packet, message);
                let decoded = decoded.as_ref().map(|r| r.as_ref().map_err(String::as_str));
                let p = payload(
                    packet,
                    shape,
                    message,
                    decoded,
                    SystemTime::now(),
                    Some("x"),
                );
                let payload_keys: Vec<&str> = p.fields.iter().map(|f| f.key.as_str()).collect();
                assert_eq!(payload_keys, keys(&schema));
            }
        }
    }

    #[test]
    fn the_thermometer_schema() {
        let p = Packet::parse(&super::super::packet::tests::gy906()).unwrap();
        let s = out_schema(&p, Shape::default());
        assert_eq!(
            keys(&s),
            [
                "receive_time",
                "object_c",
                "ambient_c",
                "raw",
                "decode_error"
            ]
        );
        let s = out_schema(
            &p,
            Shape {
                include_raw: false,
                on_decode_error: OnDecodeError::Drop,
                reply_to: false,
            },
        );
        assert_eq!(keys(&s), ["receive_time", "object_c", "ambient_c"]);
        assert_eq!(s.fields[1].r#type, FieldType::F64 as i32);
    }

    #[test]
    fn command_schemas() {
        let p = Packet::parse(&json!({"framing": {"type": "lines"}})).unwrap();
        assert_eq!(keys(&in_schema(&p)), ["data", "text"]);
        let p = Packet::parse(&json!({
            "framing": {"type": "lines"},
            "commands": [
                {"name": "reset", "format": "RST"},
                {"name": "set", "format": "SET {ch} {v}", "fields": [
                    {"name": "ch", "type": "uint", "enum": {"1": "left", "2": "right"}},
                    {"name": "v", "type": "float", "scale": 0.1}]}
            ]
        }))
        .unwrap();
        let s = in_schema(&p);
        assert!(rules::check_well_formed(&s).is_empty());
        assert_eq!(keys(&s), ["command", "set"]);
        let inner: Vec<_> = s.fields[1]
            .object_fields
            .iter()
            .map(|f| (f.key.as_str(), f.r#type))
            .collect();
        assert_eq!(
            inner,
            [
                ("ch", FieldType::String as i32),
                ("v", FieldType::F64 as i32)
            ]
        );
    }

    /// A decoded message carries its bytes only with `include_raw`.
    #[test]
    fn raw_only_when_asked_for_or_not_decoded() {
        let p = Packet::parse(&super::super::packet::tests::gy906()).unwrap();
        let m = [0x5A, 0x5A, 0x45, 0x04, 0x09, 0x74, 0x0A, 0x6B, 0xEF];
        let d = super::super::decode::decode(&p, &m).unwrap().unwrap();
        let raw = |shape: Shape| {
            let p = payload(&p, shape, &m, Some(Ok(&d)), SystemTime::now(), None);
            p.fields
                .iter()
                .find(|f| f.key == "raw")
                .unwrap()
                .value
                .clone()
                .unwrap()
                .value
        };
        assert_eq!(raw(Shape::default()), None);
        let with = Shape {
            include_raw: true,
            ..Shape::default()
        };
        assert_eq!(raw(with), Some(Value::Bytes(m.to_vec())));
    }

    #[test]
    fn a_message_that_does_not_decode() {
        let p = Packet::parse(&super::super::packet::tests::gy906()).unwrap();
        let m = [0x5A, 0x5A, 0x15, 0x04, 0, 0, 0, 0, 0];
        let p = payload(
            &p,
            Shape::default(),
            &m,
            Some(Err("kind is 21")),
            SystemTime::now(),
            None,
        );
        let get = |k: &str| {
            p.fields
                .iter()
                .find(|f| f.key == k)
                .unwrap()
                .value
                .clone()
                .unwrap()
                .value
        };
        assert_eq!(get("object_c"), None);
        assert_eq!(get("raw"), Some(Value::Bytes(m.to_vec())));
        assert_eq!(
            get("decode_error"),
            Some(Value::String("kind is 21".into()))
        );
    }
}

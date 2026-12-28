//! The events' payload: what a record is made of ([`metadata_fields`],
//! [`in_schema`]) and the record made of an event ([`record_of`]).

use crate::settings::Settings;
use flwrs_plugin::schema::payload::{
    FieldDefinition, SchemaDefinition, field_type::Enum as FieldType,
};
use flwrs_plugin_kit::binary::BinaryAs;
use flwrs_plugin_kit::kafka::{headers_of, krafka};
use flwrs_types::value::Value;
use std::path::Path;

/// The packaged in schema (no fixed topic, values as bytes, no codec): the
/// default.
pub const DEFAULT_IN_SCHEMA: &str = include_str!("../schema/in.json");

fn typed(key: &str, t: FieldType, description: &str) -> FieldDefinition {
    FieldDefinition {
        key: key.into(),
        r#type: t as i32,
        description: description.into(),
        ..Default::default()
    }
}

/// The event's fields besides the value, in order (`topic` when there's no
/// fixed one).
pub fn metadata_fields(with_topic: bool, key_as_text: bool) -> Vec<FieldDefinition> {
    let header = FieldDefinition {
        object_fields: vec![
            typed("key", FieldType::String, ""),
            typed(
                "value",
                FieldType::Bytes,
                "Null for a header without a value.",
            ),
        ],
        ..typed("", FieldType::Object, "")
    };
    let mut fields = vec![];
    if with_topic {
        fields.push(typed(
            "topic",
            FieldType::String,
            "The topic the record goes to (one allowed_topics lists, if set).",
        ));
    }
    fields.extend([
        typed(
            "key",
            if key_as_text {
                FieldType::String
            } else {
                FieldType::Bytes
            },
            "The record's key; null: none.",
        ),
        typed(
            "partition",
            FieldType::I32,
            "The partition; null: by the key (or spread without one).",
        ),
        FieldDefinition {
            nested_type_definition: Some(Box::new(header)),
            ..typed(
                "headers",
                FieldType::Array,
                "Headers, {key, value}, in order.",
            )
        },
        typed(
            "timestamp",
            FieldType::Datetime,
            "The record's timestamp; null: when it's sent.",
        ),
    ]);
    fields
}

/// The value's field without a codec: bytes, text or (`binary_as`
/// `blob`) a blob reference.
pub fn value_field(as_text: bool, binary_as: BinaryAs) -> FieldDefinition {
    typed(
        "value",
        match (as_text, binary_as) {
            (true, _) => FieldType::String,
            (false, b) => b.field_type(),
        },
        "The record's value; null: a tombstone.",
    )
}

/// The node's in schema for its settings (uploads in `dir`).
pub fn in_schema(
    settings: &Settings,
    dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<SchemaDefinition, Vec<String>> {
    match &settings.codec {
        Some(codec) => crate::codec::schemas(codec, dir, warnings).map(|(input, _)| input),
        None => {
            let mut fields = metadata_fields(settings.topic.is_none(), settings.key_as_text);
            fields.push(value_field(settings.value_as_text, settings.binary_as));
            Ok(SchemaDefinition { fields })
        }
    }
}

fn bytes_of(what: &str, v: Option<&Value>) -> Result<Option<bytes::Bytes>, String> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bytes(b)) => Ok(Some(bytes::Bytes::from(b.clone()))),
        Some(Value::String(s)) => Ok(Some(bytes::Bytes::from(s.clone().into_bytes()))),
        Some(Value::Blob(_)) => Err(format!("{what}: a blob reference that wasn't read")),
        Some(other) => Err(format!(
            "{what}: bytes or text, not a {}",
            other.type_name()
        )),
    }
}

/// The record an event (as a value tree: with a codec, after encoding)
/// makes; an error says why it can't be one (never worth sending again).
pub fn record_of(payload: &Value, settings: &Settings) -> Result<krafka::Record, String> {
    let Value::Object(fields) = payload else {
        return Err("the payload isn't an object".into());
    };
    let get = |name: &str| fields.iter().find(|(k, _)| k == name).map(|(_, v)| v);
    let topic = match &settings.topic {
        Some(t) => t.clone(),
        None => match get("topic") {
            Some(Value::String(t)) if !t.is_empty() => t.clone(),
            _ => return Err("topic: the event names no topic".into()),
        },
    };
    if !settings.allowed_topics.allows(&topic) {
        return Err(format!("topic {topic:?} isn't in allowed_topics"));
    }
    let mut record = krafka::Record::new(topic, bytes::Bytes::new());
    record.value = bytes_of("value", get("value"))?;
    record.key = bytes_of("key", get("key"))?;
    match get("partition") {
        None | Some(Value::Null) => {}
        Some(Value::I32(p)) if *p >= 0 => record = record.partition(*p),
        Some(other) => return Err(format!("partition: 0 or more, not {other:?}")),
    }
    if let Some(h) = get("headers") {
        record = record.headers(headers_of(h)?);
    }
    match get("timestamp") {
        None | Some(Value::Null) => {}
        Some(Value::DateTime(t)) => {
            record = record.timestamp(t.seconds * 1000 + i64::from(t.nanos / 1_000_000));
        }
        Some(other) => return Err(format!("timestamp: a time, not a {}", other.type_name())),
    }
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flwrs_plugin::schema::rules;

    #[test]
    fn the_packaged_schema_is_the_default() {
        let file = rules::parse_json(DEFAULT_IN_SCHEMA).unwrap();
        assert!(rules::check_well_formed(&file).is_empty());
        let mut fields = metadata_fields(true, false);
        fields.push(value_field(false, BinaryAs::Bytes));
        let built = SchemaDefinition { fields };
        assert!(
            rules::diff(&file, &built).is_empty(),
            "{:?}",
            rules::diff(&file, &built)
        );
    }

    fn settings(j: serde_json::Value) -> Settings {
        crate::settings::Form::parse(&j)
            .unwrap()
            .check_in(Path::new("."), None)
            .unwrap()
    }

    #[test]
    fn events_make_records() {
        let s = settings(serde_json::json!({"bootstrap": "k:1", "allowed_topics": ["a*"]}));
        let event = Value::Object(vec![
            ("topic".into(), Value::String("ab".into())),
            ("key".into(), Value::String("k".into())),
            ("partition".into(), Value::I32(2)),
            (
                "headers".into(),
                Value::Array(vec![Value::Object(vec![
                    ("key".into(), Value::String("h".into())),
                    ("value".into(), Value::Bytes(b"1".to_vec())),
                ])]),
            ),
            (
                "timestamp".into(),
                Value::DateTime(pbjson_types::Timestamp {
                    seconds: 2,
                    nanos: 5_000_000,
                }),
            ),
            ("value".into(), Value::Null),
        ]);
        let r = record_of(&event, &s).unwrap();
        assert_eq!(
            (r.topic.as_str(), r.partition, r.timestamp),
            ("ab", Some(2), Some(2005))
        );
        assert_eq!(r.key.as_deref(), Some(&b"k"[..]));
        assert_eq!(r.value, None);
        assert_eq!(r.headers.get_str("h"), Some("1"));
        let other = Value::Object(vec![("topic".into(), Value::String("b".into()))]);
        assert!(
            record_of(&other, &s)
                .unwrap_err()
                .contains("allowed_topics")
        );
        let fixed = settings(serde_json::json!({"bootstrap": "k:1", "topic": "t"}));
        let bad = Value::Object(vec![("partition".into(), Value::I32(-1))]);
        assert!(record_of(&bad, &fixed).unwrap_err().contains("partition"));
    }
}

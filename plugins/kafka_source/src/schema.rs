//! The events' payload: a record's metadata fields and its value, as
//! fields ([`metadata_fields`], [`out_schema`]) and as values ([`payload`]).

use crate::settings::Settings;
use flwrs_plugin::schema::payload::{
    FieldDefinition, SchemaDefinition, field_type::Enum as FieldType,
};
use flwrs_plugin_kit::kafka::{headers_value, krafka};
use flwrs_types::value::Value;
use pbjson_types::Timestamp;
use std::path::Path;
use std::time::SystemTime;

/// The packaged out schema (values as bytes, no codec): the default.
pub const DEFAULT_OUT_SCHEMA: &str = include_str!("../schema/out.json");

fn typed(key: &str, t: FieldType, description: &str) -> FieldDefinition {
    FieldDefinition {
        key: key.into(),
        r#type: t as i32,
        description: description.into(),
        ..Default::default()
    }
}

/// The record's fields besides its value, in order.
pub fn metadata_fields(key_as_text: bool) -> Vec<FieldDefinition> {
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
    vec![
        typed("topic", FieldType::String, "The record's topic."),
        typed("partition", FieldType::I32, "Its partition."),
        typed("offset", FieldType::I64, "Its offset in the partition."),
        typed(
            "timestamp",
            FieldType::Datetime,
            "Its timestamp (see timestamp_type); null when it has none.",
        ),
        typed(
            "timestamp_type",
            FieldType::String,
            "create_time (set by the producer) or log_append_time (by the broker).",
        ),
        typed(
            "key",
            if key_as_text {
                FieldType::String
            } else {
                FieldType::Bytes
            },
            "The record's key; null without one.",
        ),
        FieldDefinition {
            nested_type_definition: Some(Box::new(header)),
            ..typed(
                "headers",
                FieldType::Array,
                "Its headers in order, {key, value}; repeated keys kept.",
            )
        },
        typed(
            "receive_time",
            FieldType::Datetime,
            "When the plugin received it.",
        ),
    ]
}

/// The value's field without a codec.
pub fn value_field(as_text: bool) -> FieldDefinition {
    typed(
        "value",
        if as_text {
            FieldType::String
        } else {
            FieldType::Bytes
        },
        "The record's value; null for a tombstone.",
    )
}

/// The node's out schema for its settings (uploads in `dir`).
pub fn out_schema(
    settings: &Settings,
    dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<SchemaDefinition, Vec<String>> {
    match &settings.codec {
        Some(codec) => crate::codec::out_schema(codec, dir, warnings),
        None => {
            let mut fields = metadata_fields(settings.key_as_text);
            fields.push(value_field(settings.value_as_text));
            Ok(SchemaDefinition { fields })
        }
    }
}

fn time_of(t: SystemTime) -> Timestamp {
    let d = t.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    Timestamp {
        seconds: i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        nanos: i32::try_from(d.subsec_nanos()).unwrap_or(0),
    }
}

fn millis(ms: i64) -> Timestamp {
    Timestamp {
        seconds: ms.div_euclid(1000),
        nanos: i32::try_from(ms.rem_euclid(1000) * 1_000_000).unwrap_or(0),
    }
}

fn bytes_or_text(b: Option<&[u8]>, as_text: bool) -> Value {
    match b {
        None => Value::Null,
        Some(b) if as_text => Value::String(String::from_utf8_lossy(b).into_owned()),
        Some(b) => Value::Bytes(b.to_vec()),
    }
}

/// A record as the event's fields (`value` last; without a codec, bytes or
/// text, else bytes for the codec to decode).
pub fn payload(
    r: &krafka::ConsumerRecord,
    receive_time: SystemTime,
    key_as_text: bool,
    value_as_text: bool,
) -> Value {
    let timestamp_type = match r.timestamp_type {
        krafka::TimestampType::LogAppendTime => "log_append_time",
        _ => "create_time",
    };
    Value::Object(vec![
        ("topic".into(), Value::String(r.topic.to_string())),
        ("partition".into(), Value::I32(r.partition)),
        ("offset".into(), Value::I64(r.offset)),
        (
            "timestamp".into(),
            if r.timestamp >= 0 {
                Value::DateTime(millis(r.timestamp))
            } else {
                Value::Null
            },
        ),
        (
            "timestamp_type".into(),
            Value::String(timestamp_type.into()),
        ),
        ("key".into(), bytes_or_text(r.key.as_deref(), key_as_text)),
        ("headers".into(), headers_value(&r.headers)),
        (
            "receive_time".into(),
            Value::DateTime(time_of(receive_time)),
        ),
        (
            "value".into(),
            bytes_or_text(r.value.as_deref(), value_as_text),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use flwrs_plugin::schema::rules;

    #[test]
    fn the_packaged_schema_is_the_default() {
        let file = rules::parse_json(DEFAULT_OUT_SCHEMA).unwrap();
        assert!(rules::check_well_formed(&file).is_empty());
        let mut fields = metadata_fields(false);
        fields.push(value_field(false));
        let built = SchemaDefinition { fields };
        assert!(
            rules::diff(&file, &built).is_empty(),
            "{:?}",
            rules::diff(&file, &built)
        );
    }

    #[test]
    fn a_record_fits_the_schema() {
        let mut r =
            krafka::ConsumerRecord::new("t", 2, 7, Some(bytes::Bytes::from_static(b"k")), None);
        r.timestamp = 1_700_000_000_123;
        let v = payload(&r, SystemTime::now(), true, false);
        let mut fields = metadata_fields(true);
        fields.push(value_field(false));
        let schema = SchemaDefinition { fields };
        let shaped = flwrs_types::value::coerce_payload(v, &schema).unwrap();
        let p = shaped.into_payload().unwrap();
        let back = Value::from_payload(&p);
        let Value::Object(f) = back else { panic!() };
        assert_eq!(f[5], ("key".into(), Value::String("k".into())));
        assert_eq!(
            f[3].1,
            Value::DateTime(Timestamp {
                seconds: 1_700_000_000,
                nanos: 123_000_000
            })
        );
        assert_eq!(f[8].1, Value::Null);
    }
}

//! What NATS messages become in payloads, and back: headers (a MAP of
//! ARRAYs of STRINGs: a header may repeat), times, and the field
//! definitions the plugins' schemas are made of.

use async_nats::HeaderMap;
use flwrs_plugin::schema::payload::{FieldDefinition, field_type::Enum as FieldType};
use flwrs_types::value::Value;
use std::collections::BTreeMap;

/// A field of a type.
pub fn field(key: &str, t: FieldType) -> FieldDefinition {
    FieldDefinition {
        key: key.into(),
        r#type: t as i32,
        ..Default::default()
    }
}

/// A MAP field whose values are of `t`.
pub fn map_of(key: &str, element: FieldDefinition) -> FieldDefinition {
    FieldDefinition {
        nested_type_definition: Some(Box::new(FieldDefinition {
            key: String::new(),
            ..element
        })),
        ..field(key, FieldType::Map)
    }
}

/// An ARRAY field of `element`s.
pub fn list_of(key: &str, element: FieldDefinition) -> FieldDefinition {
    FieldDefinition {
        nested_type_definition: Some(Box::new(FieldDefinition {
            key: String::new(),
            ..element
        })),
        ..field(key, FieldType::Array)
    }
}

/// The headers field: name → its values.
pub fn headers_field(key: &str) -> FieldDefinition {
    map_of(key, list_of("", field("", FieldType::String)))
}

/// A message's headers as the headers field's value (none: an empty map).
pub fn headers_value(headers: Option<&HeaderMap>) -> Value {
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    if let Some(headers) = headers {
        for (name, values) in headers.iter() {
            out.insert(
                name.to_string(),
                Value::Array(
                    values
                        .iter()
                        .map(|v| Value::String(v.as_str().to_string()))
                        .collect(),
                ),
            );
        }
    }
    Value::Map(out)
}

/// Headers from a payload's value: a map (or object) of strings or lists of
/// strings. Null: none.
pub fn headers_from(value: &Value, into: &mut HeaderMap) -> Result<(), String> {
    let entries: Vec<(&String, &Value)> = match value {
        Value::Null => return Ok(()),
        Value::Map(m) => m.iter().collect(),
        Value::Object(fields) => fields.iter().map(|(k, v)| (k, v)).collect(),
        other => return Err(format!("headers: a map, not a {}", other.type_name())),
    };
    for (name, values) in entries {
        let name: async_nats::HeaderName = name
            .parse()
            .map_err(|_| format!("headers: {name:?} isn't a header name"))?;
        let values: Vec<&Value> = match values {
            Value::Array(items) => items.iter().collect(),
            Value::Null => vec![],
            single => vec![single],
        };
        for value in values {
            let text = match value {
                Value::String(s) => s.clone(),
                Value::Null => continue,
                Value::Bytes(_) | Value::Array(_) | Value::Map(_) | Value::Object(_) => {
                    return Err(format!("headers: {name}: text values only"));
                }
                other => flwrs_types::json::to_json(other)
                    .map(|j| match j {
                        serde_json::Value::String(s) => s,
                        j => j.to_string(),
                    })
                    .map_err(|e| format!("headers: {name}: {e}"))?,
            };
            let value: async_nats::HeaderValue = text
                .parse()
                .map_err(|_| format!("headers: {name}: line breaks aren't allowed in values"))?;
            into.append(name.clone(), value);
        }
    }
    Ok(())
}

/// Headers from a fixed setting (name → value or values), for every
/// message.
pub fn headers_setting(setting: &BTreeMap<String, serde_json::Value>) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    let value = Value::Map(
        setting
            .iter()
            .map(|(k, v)| {
                let v = match v {
                    serde_json::Value::Array(items) => {
                        Value::Array(items.iter().map(|i| Value::String(json_text(i))).collect())
                    }
                    other => Value::String(json_text(other)),
                };
                (k.clone(), v)
            })
            .collect(),
    );
    headers_from(&value, &mut headers)?;
    Ok(headers)
}

fn json_text(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// A JetStream time as a DATETIME value.
pub fn time_value(time: async_nats::datetime::DateTime) -> Value {
    Value::DateTime(pbjson_types::Timestamp {
        seconds: time.unix_timestamp(),
        nanos: time.nanosecond() as i32,
    })
}

/// Now, as a DATETIME value.
pub fn now_value() -> Value {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    Value::DateTime(pbjson_types::Timestamp {
        seconds: now.as_secs() as i64,
        nanos: now.subsec_nanos() as i32,
    })
}

/// A payload's text or bytes field (`None`: missing or null).
pub fn bytes_of<'a>(fields: &'a [(String, Value)], key: &str) -> Result<Option<&'a [u8]>, String> {
    match fields.iter().find(|(k, _)| k == key).map(|(_, v)| v) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bytes(b)) => Ok(Some(b)),
        Some(Value::String(s)) => Ok(Some(s.as_bytes())),
        Some(other) => Err(format!("{key}: bytes or text, not a {}", other.type_name())),
    }
}

/// A payload's text field (`None`: missing, null or empty).
pub fn text_of<'a>(fields: &'a [(String, Value)], key: &str) -> Result<Option<&'a str>, String> {
    match fields.iter().find(|(k, _)| k == key).map(|(_, v)| v) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(other) => Err(format!("{key}: text, not a {}", other.type_name())),
    }
}

/// A payload's unsigned integer field (`None`: missing or null).
pub fn u64_of(fields: &[(String, Value)], key: &str) -> Result<Option<u64>, String> {
    let n = match fields.iter().find(|(k, _)| k == key).map(|(_, v)| v) {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::U64(n)) => Some(*n),
        Some(Value::U32(n)) => Some(u64::from(*n)),
        Some(Value::I64(n)) => u64::try_from(*n).ok(),
        Some(Value::I32(n)) => u64::try_from(*n).ok(),
        Some(_) => None,
    };
    n.map(Some)
        .ok_or_else(|| format!("{key}: a whole number of at least 0"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_round_trip() {
        let mut headers = HeaderMap::new();
        headers.append("A", "1");
        headers.append("A", "2");
        headers.append("B", "x");
        let value = headers_value(Some(&headers));
        let mut back = HeaderMap::new();
        headers_from(&value, &mut back).unwrap();
        assert_eq!(back.get_all("A").count(), 2);
        assert_eq!(back.get("B").unwrap().as_str(), "x");
        assert_eq!(headers_value(None), Value::Map(BTreeMap::new()));
    }

    #[test]
    fn header_settings_take_text_and_numbers() {
        let setting: BTreeMap<String, serde_json::Value> =
            serde_json::from_value(serde_json::json!({"x-n": 3, "x-l": ["a", "b"]})).unwrap();
        let headers = headers_setting(&setting).unwrap();
        assert_eq!(headers.get("x-n").unwrap().as_str(), "3");
        assert_eq!(headers.get_all("x-l").count(), 2);
        let bad = Value::Map([("a b:".to_string(), Value::String("x".into()))].into());
        assert!(headers_from(&bad, &mut HeaderMap::new()).is_err());
        let bad = Value::Map([("a".to_string(), Value::String("x\ny".into()))].into());
        assert!(headers_from(&bad, &mut HeaderMap::new()).is_err());
    }

    #[test]
    fn fields_are_read_leniently() {
        let fields = vec![
            ("b".to_string(), Value::String("t".into())),
            ("n".to_string(), Value::I64(3)),
            ("m".to_string(), Value::I64(-3)),
        ];
        assert_eq!(bytes_of(&fields, "b").unwrap(), Some(&b"t"[..]));
        assert_eq!(bytes_of(&fields, "x").unwrap(), None);
        assert_eq!(u64_of(&fields, "n").unwrap(), Some(3));
        assert!(u64_of(&fields, "m").is_err());
        assert!(text_of(&fields, "n").is_err());
    }
}

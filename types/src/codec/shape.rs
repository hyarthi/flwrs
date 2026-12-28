//! Shaping a decoded value to a declared field, for formats that are looser
//! than the payload model: CSV and XML know only text, YAML and MessagePack
//! have fewer types. Like [`crate::value::coerce`] (nested values follow
//! their definitions, undeclared object fields are dropped, numbers convert
//! where it's lossless), plus what a [`Shaping`] allows: text read as
//! numbers, booleans and datetimes; text as bytes; a single value where an
//! array is declared.

use crate::value::{self, Packed, Value};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use flwrs_plugin::schema::payload::{
    FieldDefinition, SchemaDefinition, field_type::Enum as FieldType,
};
use pbjson_types::Timestamp;
use std::collections::BTreeMap;

/// What a format's values may become besides what [`value::coerce`] allows.
#[derive(Debug, Clone, PartialEq)]
pub struct Shaping {
    /// Text is read as a declared number, boolean or datetime, and a number
    /// or boolean is written as declared text (CSV, XML, YAML).
    pub text: bool,
    /// How text becomes a declared BYTES value.
    pub bytes: TextBytes,
    /// A single value where an ARRAY (or packed array) is declared becomes a
    /// one-item array: XML can't tell one repeated element from a single one.
    pub wrap: bool,
    /// Text where an OBJECT is declared becomes an object with this key
    /// (XML's text of an element that may also have attributes).
    pub text_key: Option<String>,
}

/// How text becomes bytes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TextBytes {
    /// Standard base64 (as the JSON codec, and what encoding writes).
    Base64,
    /// The text's UTF-8 bytes.
    Utf8,
}

impl Shaping {
    /// Only what [`value::coerce`] allows, plus RFC 3339 text as datetimes
    /// and base64 text as bytes (the JSON codec's rules).
    pub const STRICT: Shaping = Shaping {
        text: false,
        bytes: TextBytes::Base64,
        wrap: false,
        text_key: None,
    };
}

/// Shapes `value` to `def` (see the module's documentation).
pub fn shape(value: Value, def: &FieldDefinition, how: &Shaping) -> Result<Value, String> {
    if value == Value::Null {
        return Ok(value);
    }
    let field_type = def.r#type();
    let mismatch = |v: &Value| {
        format!(
            "expected {}, got {}",
            field_type.as_str_name(),
            v.type_name()
        )
    };
    match field_type {
        FieldType::String => match value {
            Value::String(_) => Ok(value),
            Value::Bool(b) if how.text => Ok(Value::String(b.to_string())),
            other if how.text && is_number(&other) => Ok(Value::String(number_text(&other))),
            other => Err(mismatch(&other)),
        },
        FieldType::Bool => match value {
            Value::Bool(_) => Ok(value),
            Value::String(s) if how.text => parse_bool(&s).map(Value::Bool),
            other => Err(mismatch(&other)),
        },
        FieldType::Datetime => match value {
            Value::DateTime(_) => Ok(value),
            Value::String(s) => parse_datetime(&s).map(Value::DateTime),
            other => Err(mismatch(&other)),
        },
        // A reference in its JSON form (a document naming a blob).
        FieldType::BlobRef => match value {
            Value::Blob(_) => Ok(value),
            Value::Object(_) => {
                let json = crate::json::to_json(&value)?;
                crate::value::blob_from_json(&json).map(Value::Blob)
            }
            other => Err(mismatch(&other)),
        },
        FieldType::Bytes => match value {
            Value::Bytes(_) => Ok(value),
            Value::String(s) => match how.bytes {
                TextBytes::Utf8 => Ok(Value::Bytes(s.into_bytes())),
                TextBytes::Base64 => BASE64
                    .decode(s.trim())
                    .map(Value::Bytes)
                    .map_err(|e| format!("not base64: {e}")),
            },
            other => Err(mismatch(&other)),
        },
        FieldType::I32
        | FieldType::I64
        | FieldType::U32
        | FieldType::U64
        | FieldType::F32
        | FieldType::F64 => match value {
            Value::String(s) if how.text => value::coerce(parse_number(&s)?, def),
            other => value::coerce(other, def),
        },
        FieldType::Array => {
            let items = match value {
                Value::Array(items) => items,
                Value::Packed(p) => p.to_values(),
                single if how.wrap => vec![single],
                other => return Err(mismatch(&other)),
            };
            let Some(nested) = def.nested_type_definition.as_deref() else {
                return Ok(Value::Array(items));
            };
            items
                .into_iter()
                .enumerate()
                .map(|(i, v)| shape(v, nested, how).map_err(|e| format!("[{i}]: {e}")))
                .collect::<Result<_, _>>()
                .map(Value::Array)
        }
        FieldType::Map => {
            let entries: Vec<(String, Value)> = match value {
                Value::Map(m) => m.into_iter().collect(),
                Value::Object(f) => f,
                other => return Err(mismatch(&other)),
            };
            let nested = def.nested_type_definition.as_deref();
            let mut map = BTreeMap::new();
            for (k, v) in entries {
                let v = match nested {
                    Some(nested) => shape(v, nested, how).map_err(|e| format!("{k:?}: {e}"))?,
                    None => v,
                };
                map.insert(k, v);
            }
            Ok(Value::Map(map))
        }
        FieldType::Object => {
            let fields = match value {
                Value::Object(f) => f,
                Value::Map(m) => m.into_iter().collect(),
                Value::String(s) if how.text_key.is_some() => {
                    vec![(how.text_key.clone().unwrap_or_default(), Value::String(s))]
                }
                other => return Err(mismatch(&other)),
            };
            shape_fields(fields, &def.object_fields, how).map(Value::Object)
        }
        FieldType::PackedF32
        | FieldType::PackedF64
        | FieldType::PackedI32
        | FieldType::PackedI64
        | FieldType::PackedU32
        | FieldType::PackedU64 => {
            let items = match value {
                Value::Packed(p) if p.field_type() == field_type => return Ok(Value::Packed(p)),
                Value::Packed(p) => p.to_values(),
                Value::Array(items) => items,
                single if how.wrap => vec![single],
                other => return Err(mismatch(&other)),
            };
            let element = FieldDefinition {
                r#type: value::element_type(field_type).unwrap_or(FieldType::F64) as i32,
                ..Default::default()
            };
            let items = items
                .into_iter()
                .enumerate()
                .map(|(i, v)| shape(v, &element, how).map_err(|e| format!("[{i}]: {e}")))
                .collect::<Result<Vec<_>, _>>()?;
            Packed::from_values(field_type, items).map(Value::Packed)
        }
        FieldType::Undefined => Err("the target field has no type".into()),
    }
}

/// Shapes an object's fields to `defs`: undeclared ones are dropped.
pub fn shape_fields(
    fields: Vec<(String, Value)>,
    defs: &[FieldDefinition],
    how: &Shaping,
) -> Result<Vec<(String, Value)>, String> {
    let mut out = vec![];
    for (key, value) in fields {
        if let Some(def) = defs.iter().find(|d| d.key == key) {
            let value = shape(value, def, how).map_err(|e| format!("{key}: {e}"))?;
            out.push((key, value));
        }
    }
    Ok(out)
}

/// Shapes a value to a payload schema: it must be an object (or a map).
pub fn shape_payload(
    value: Value,
    schema: &SchemaDefinition,
    how: &Shaping,
) -> Result<Value, String> {
    match value {
        Value::Object(fields) => shape_fields(fields, &schema.fields, how).map(Value::Object),
        Value::Map(m) => {
            shape_fields(m.into_iter().collect(), &schema.fields, how).map(Value::Object)
        }
        other => Err(format!(
            "a payload must be an object, not {}",
            other.type_name()
        )),
    }
}

fn is_number(v: &Value) -> bool {
    matches!(
        v,
        Value::I32(_)
            | Value::I64(_)
            | Value::U32(_)
            | Value::U64(_)
            | Value::F32(_)
            | Value::F64(_)
    )
}

fn number_text(v: &Value) -> String {
    match v {
        Value::I32(n) => n.to_string(),
        Value::I64(n) => n.to_string(),
        Value::U32(n) => n.to_string(),
        Value::U64(n) => n.to_string(),
        Value::F32(n) => n.to_string(),
        Value::F64(n) => n.to_string(),
        _ => String::new(),
    }
}

/// A number written as text: an integer (I64, or U64 beyond it) or a float
/// (`.` as the decimal point, exponents, `NaN`, `inf`). Surrounding spaces
/// are ignored.
pub fn parse_number(text: &str) -> Result<Value, String> {
    let t = text.trim();
    if let Ok(i) = t.parse::<i64>() {
        return Ok(Value::I64(i));
    }
    if let Ok(u) = t.parse::<u64>() {
        return Ok(Value::U64(u));
    }
    match t.parse::<f64>() {
        Ok(f) if !t.is_empty() => Ok(Value::F64(f)),
        _ => Err(format!("{text:?} isn't a number")),
    }
}

/// A boolean written as text: `true` / `false`, `yes` / `no`, `on` / `off`,
/// `1` / `0`, any case.
pub fn parse_bool(text: &str) -> Result<bool, String> {
    match text.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" => Ok(false),
        _ => Err(format!("{text:?} isn't a boolean")),
    }
}

/// A datetime written as text: RFC 3339, or without a zone (taken as UTC)
/// with a `T` or a space between date and time, or a date alone (midnight
/// UTC).
pub fn parse_datetime(text: &str) -> Result<Timestamp, String> {
    let t = text.trim();
    let utc = if let Ok(time) = chrono::DateTime::parse_from_rfc3339(t) {
        time.to_utc()
    } else if let Some(time) = ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"]
        .iter()
        .find_map(|f| chrono::NaiveDateTime::parse_from_str(t, f).ok())
    {
        time.and_utc()
    } else if let Ok(date) = chrono::NaiveDate::parse_from_str(t, "%Y-%m-%d") {
        date.and_hms_opt(0, 0, 0).unwrap_or_default().and_utc()
    } else {
        return Err(format!(
            "{text:?} isn't a datetime (RFC 3339, or YYYY-MM-DD[ HH:MM:SS])"
        ));
    };
    Ok(Timestamp {
        seconds: utc.timestamp(),
        nanos: utc.timestamp_subsec_nanos() as i32,
    })
}

/// What a text value most likely is, for schema inference: a boolean, an
/// integer, a float, a datetime, else text. Empty text says nothing.
pub fn guess_text(text: &str) -> Value {
    let t = text.trim();
    if t.is_empty() {
        return Value::Null;
    }
    // Only the spelled-out forms: "1" and "0" are numbers.
    if matches!(t.to_ascii_lowercase().as_str(), "true" | "false") {
        return Value::Bool(t.eq_ignore_ascii_case("true"));
    }
    // Leading zeros (codes, zip codes) and spelled-out infinities stay text.
    let digits = t.trim_start_matches(['-', '+']);
    let leading_zero = digits.len() > 1 && digits.starts_with('0') && !digits.starts_with("0.");
    let wordy = t
        .chars()
        .any(|c| c.is_ascii_alphabetic() && c != 'e' && c != 'E');
    if !leading_zero
        && !wordy
        && let Ok(n) = parse_number(t)
    {
        return n;
    }
    if t.len() >= 10
        && t.as_bytes()[4] == b'-'
        && let Ok(time) = parse_datetime(t)
    {
        return Value::DateTime(time);
    }
    Value::String(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(t: FieldType) -> FieldDefinition {
        FieldDefinition {
            r#type: t as i32,
            ..Default::default()
        }
    }

    fn object(fields: Vec<FieldDefinition>) -> FieldDefinition {
        FieldDefinition {
            r#type: FieldType::Object as i32,
            object_fields: fields,
            ..Default::default()
        }
    }

    fn keyed(key: &str, t: FieldType) -> FieldDefinition {
        FieldDefinition {
            key: key.into(),
            ..def(t)
        }
    }

    fn array_of(t: FieldType) -> FieldDefinition {
        FieldDefinition {
            r#type: FieldType::Array as i32,
            nested_type_definition: Some(Box::new(def(t))),
            ..Default::default()
        }
    }

    fn text() -> Shaping {
        Shaping {
            text: true,
            bytes: TextBytes::Utf8,
            wrap: true,
            text_key: Some("#text".into()),
        }
    }

    #[test]
    fn text_becomes_what_is_declared() {
        let s = |t: &str| Value::String(t.into());
        assert_eq!(
            shape(s(" 42 "), &def(FieldType::I32), &text()).unwrap(),
            Value::I32(42)
        );
        assert_eq!(
            shape(s("2.5"), &def(FieldType::F64), &text()).unwrap(),
            Value::F64(2.5)
        );
        assert_eq!(
            shape(s("3.0"), &def(FieldType::U32), &text()).unwrap(),
            Value::U32(3)
        );
        assert!(shape(s("3.5"), &def(FieldType::U32), &text()).is_err());
        assert_eq!(
            shape(s("Yes"), &def(FieldType::Bool), &text()).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            shape(s("2026-12-10"), &def(FieldType::Datetime), &text()).unwrap(),
            Value::DateTime(parse_datetime("2026-12-10T00:00:00Z").unwrap())
        );
        assert_eq!(
            shape(s("hi"), &def(FieldType::Bytes), &text()).unwrap(),
            Value::Bytes(b"hi".to_vec())
        );
        assert_eq!(
            shape(Value::I64(7), &def(FieldType::String), &text()).unwrap(),
            s("7")
        );
        // Strict: text stays text.
        assert!(shape(s("42"), &def(FieldType::I32), &Shaping::STRICT).is_err());
        assert_eq!(
            shape(s("aGk="), &def(FieldType::Bytes), &Shaping::STRICT).unwrap(),
            Value::Bytes(b"hi".to_vec())
        );
    }

    #[test]
    fn single_values_wrap_and_text_fills_objects() {
        assert_eq!(
            shape(
                Value::String("1".into()),
                &array_of(FieldType::I64),
                &text()
            )
            .unwrap(),
            Value::Array(vec![Value::I64(1)])
        );
        assert!(shape(Value::I64(1), &array_of(FieldType::I64), &Shaping::STRICT).is_err());
        let item = object(vec![
            keyed("@id", FieldType::U32),
            keyed("#text", FieldType::String),
        ]);
        assert_eq!(
            shape(Value::String("plain".into()), &item, &text()).unwrap(),
            Value::Object(vec![("#text".into(), Value::String("plain".into()))])
        );
        let packed = def(FieldType::PackedF32);
        assert_eq!(
            shape(
                Value::Array(vec![Value::String("0.5".into()), Value::I64(2)]),
                &packed,
                &text()
            )
            .unwrap(),
            Value::Packed(Packed::F32(vec![0.5, 2.0]))
        );
    }

    #[test]
    fn undeclared_fields_go_and_errors_name_the_path() {
        let schema = object(vec![
            keyed("a", FieldType::I32),
            FieldDefinition {
                key: "b".into(),
                ..array_of(FieldType::I32)
            },
        ]);
        let v = Value::Object(vec![
            ("a".into(), Value::String("1".into())),
            ("x".into(), Value::Bool(true)),
            (
                "b".into(),
                Value::Array(vec![Value::String("2".into()), Value::String("no".into())]),
            ),
        ]);
        let e = shape(v, &schema, &text()).unwrap_err();
        assert_eq!(e, "b: [1]: \"no\" isn't a number");
    }

    #[test]
    fn guesses_are_conservative() {
        assert_eq!(guess_text("12"), Value::I64(12));
        assert_eq!(guess_text("-1.5e3"), Value::F64(-1500.0));
        assert_eq!(guess_text("TRUE"), Value::Bool(true));
        assert_eq!(guess_text("007"), Value::String("007".into()));
        assert_eq!(guess_text("inf"), Value::String("inf".into()));
        assert_eq!(guess_text("1"), Value::I64(1));
        assert_eq!(guess_text(""), Value::Null);
        assert!(matches!(
            guess_text("2026-12-10 08:30:00"),
            Value::DateTime(_)
        ));
        assert_eq!(guess_text("2026"), Value::I64(2026));
    }
}

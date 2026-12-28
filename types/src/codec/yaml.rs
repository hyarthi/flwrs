//! YAML 1.2: documents as values (mappings as objects with text keys; a
//! number or boolean key becomes its text); tags are ignored (`!!binary`
//! text is base64, which becomes bytes where the schema declares BYTES). A
//! stream can hold several documents. Encoding writes bytes as base64 and
//! datetimes as RFC 3339 text, as JSON does.

use crate::value::Value;

#[cfg(feature = "yaml")]
mod imp {
    use super::super::{MAX_DEPTH, datetime_text};
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use serde::Deserialize;
    use yaml_serde::Value as Y;

    /// Every document of a YAML stream.
    pub fn decode_all(input: &[u8]) -> Result<Vec<Value>, String> {
        let mut out = vec![];
        for document in yaml_serde::Deserializer::from_slice(input) {
            let y = Y::deserialize(document).map_err(|e| e.to_string())?;
            out.push(from_yaml(y, 0)?);
        }
        Ok(out)
    }

    fn from_yaml(y: Y, depth: usize) -> Result<Value, String> {
        if depth > MAX_DEPTH {
            return Err(format!("nested deeper than {MAX_DEPTH} levels"));
        }
        Ok(match y {
            Y::Null => Value::Null,
            Y::Bool(b) => Value::Bool(b),
            Y::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
                (Some(i), _, _) => Value::I64(i),
                (None, Some(u), _) => Value::U64(u),
                (_, _, Some(f)) => Value::F64(f),
                _ => return Err(format!("unsupported number {n}")),
            },
            Y::String(s) => Value::String(s),
            Y::Sequence(items) => Value::Array(
                items
                    .into_iter()
                    .map(|v| from_yaml(v, depth + 1))
                    .collect::<Result<_, _>>()?,
            ),
            Y::Mapping(map) => {
                let mut fields: Vec<(String, Value)> = vec![];
                for (k, v) in map {
                    let key = match k {
                        Y::String(s) => s,
                        Y::Number(n) => n.to_string(),
                        Y::Bool(b) => b.to_string(),
                        Y::Null => "null".into(),
                        _ => return Err("a mapping key must be text, a number or a boolean".into()),
                    };
                    if fields.iter().any(|(k, _)| *k == key) {
                        return Err(format!("the key {key:?} appears twice"));
                    }
                    fields.push((key, from_yaml(v, depth + 1)?));
                }
                Value::Object(fields)
            }
            Y::Tagged(tagged) => from_yaml(tagged.value, depth)?,
        })
    }

    pub fn encode(value: &Value) -> Result<Vec<u8>, String> {
        let y = to_yaml(value, 0)?;
        yaml_serde::to_string(&y)
            .map(String::into_bytes)
            .map_err(|e| e.to_string())
    }

    fn to_yaml(value: &Value, depth: usize) -> Result<Y, String> {
        if depth > MAX_DEPTH {
            return Err(format!("nested deeper than {MAX_DEPTH} levels"));
        }
        Ok(match value {
            Value::Null => Y::Null,
            Value::Bool(b) => Y::Bool(*b),
            Value::String(s) => Y::String(s.clone()),
            Value::I32(n) => Y::Number((*n).into()),
            Value::I64(n) => Y::Number((*n).into()),
            Value::U32(n) => Y::Number((*n).into()),
            Value::U64(n) => Y::Number((*n).into()),
            Value::F32(n) => Y::Number(f64::from(*n).into()),
            Value::F64(n) => Y::Number((*n).into()),
            Value::DateTime(t) => Y::String(datetime_text(t)?),
            Value::Bytes(b) => Y::String(BASE64.encode(b)),
            Value::Blob(r) => to_yaml(
                &crate::json::decode(crate::value::blob_json(r).to_string().as_bytes(), None)?,
                depth + 1,
            )?,
            Value::Array(items) => Y::Sequence(
                items
                    .iter()
                    .map(|v| to_yaml(v, depth + 1))
                    .collect::<Result<_, _>>()?,
            ),
            Value::Packed(p) => Y::Sequence(
                p.to_values()
                    .iter()
                    .map(|v| to_yaml(v, depth + 1))
                    .collect::<Result<_, _>>()?,
            ),
            Value::Map(m) => Y::Mapping(
                m.iter()
                    .map(|(k, v)| Ok((Y::String(k.clone()), to_yaml(v, depth + 1)?)))
                    .collect::<Result<_, String>>()?,
            ),
            Value::Object(f) => Y::Mapping(
                f.iter()
                    .map(|(k, v)| Ok((Y::String(k.clone()), to_yaml(v, depth + 1)?)))
                    .collect::<Result<_, String>>()?,
            ),
        })
    }
}

#[cfg(feature = "yaml")]
pub use imp::{decode_all, encode};

#[cfg(not(feature = "yaml"))]
pub fn decode_all(_: &[u8]) -> Result<Vec<Value>, String> {
    Err(super::not_built("YAML"))
}

#[cfg(not(feature = "yaml"))]
pub fn encode(_: &Value) -> Result<Vec<u8>, String> {
    Err(super::not_built("YAML"))
}

#[cfg(all(test, feature = "yaml"))]
mod tests {
    use super::*;

    #[test]
    fn documents_keys_and_binary() {
        let docs = decode_all(b"a: 1\nb: [x, 2.5, true, ~]\n1: one\nbin: !!binary aGk=\n---\nbig: 18446744073709551615\n").unwrap();
        assert_eq!(docs.len(), 2);
        assert_eq!(
            docs[0],
            Value::Object(vec![
                ("a".into(), Value::I64(1)),
                (
                    "b".into(),
                    Value::Array(vec![
                        Value::String("x".into()),
                        Value::F64(2.5),
                        Value::Bool(true),
                        Value::Null
                    ])
                ),
                ("1".into(), Value::String("one".into())),
                ("bin".into(), Value::String("aGk=".into())),
            ])
        );
        assert_eq!(
            docs[1],
            Value::Object(vec![("big".into(), Value::U64(u64::MAX))])
        );
        assert!(decode_all(b"a: 1\na: 2\n").is_err());
        assert!(decode_all(b"a: [1\n").is_err());
    }

    #[test]
    fn round_trips() {
        let v = Value::Object(vec![
            ("n".into(), Value::I64(-3)),
            ("s".into(), Value::String("yes".into())),
            ("list".into(), Value::Array(vec![Value::F64(0.5)])),
        ]);
        let text = encode(&v).unwrap();
        assert_eq!(
            String::from_utf8(text.clone()).unwrap(),
            "n: -3\ns: yes\nlist:\n- 0.5\n"
        );
        assert_eq!(decode_all(&text).unwrap(), vec![v]);
    }
}

//! MessagePack: values with their own types (integers, floats, text, bytes,
//! arrays, maps), the timestamp extension (type -1) as datetimes; map keys
//! must be text or integers (an integer key becomes its text). Other
//! extension types are refused. Several values may follow each other in one
//! input (a stream).

use crate::value::Value;

#[cfg(feature = "msgpack")]
mod imp {
    use super::super::MAX_DEPTH;
    use super::*;
    use pbjson_types::Timestamp;
    use rmpv::Value as M;

    /// Every value in the input, one after the other.
    pub fn decode_all(input: &[u8]) -> Result<Vec<Value>, String> {
        let mut rest = input;
        let mut out = vec![];
        while !rest.is_empty() {
            let m = rmpv::decode::read_value_with_max_depth(&mut rest, MAX_DEPTH + 1)
                .map_err(|e| format!("at byte {}: {e}", input.len() - rest.len()))?;
            out.push(from_msgpack(m)?);
        }
        Ok(out)
    }

    /// The next value of a stream, or `None` at its end.
    pub fn read_value(input: &mut dyn std::io::BufRead) -> Result<Option<Value>, String> {
        if input.fill_buf().map_err(|e| e.to_string())?.is_empty() {
            return Ok(None);
        }
        let m = rmpv::decode::read_value_with_max_depth(&mut &mut *input, MAX_DEPTH + 1)
            .map_err(|e| e.to_string())?;
        from_msgpack(m).map(Some)
    }

    fn from_msgpack(m: M) -> Result<Value, String> {
        Ok(match m {
            M::Nil => Value::Null,
            M::Boolean(b) => Value::Bool(b),
            M::Integer(n) => match (n.as_i64(), n.as_u64()) {
                (Some(i), _) => Value::I64(i),
                (None, Some(u)) => Value::U64(u),
                _ => return Err(format!("unsupported integer {n}")),
            },
            M::F32(f) => Value::F32(f),
            M::F64(f) => Value::F64(f),
            M::String(s) => match s.into_str() {
                Some(s) => Value::String(s),
                None => return Err("text that isn't UTF-8".into()),
            },
            M::Binary(b) => Value::Bytes(b),
            M::Array(items) => Value::Array(
                items
                    .into_iter()
                    .map(from_msgpack)
                    .collect::<Result<_, _>>()?,
            ),
            M::Map(entries) => {
                let mut fields: Vec<(String, Value)> = vec![];
                for (k, v) in entries {
                    let key = match k {
                        M::String(s) => s.into_str().ok_or("a key that isn't UTF-8")?,
                        M::Integer(n) => n.to_string(),
                        _ => return Err("a map key must be text or an integer".into()),
                    };
                    if fields.iter().any(|(k, _)| *k == key) {
                        return Err(format!("the key {key:?} appears twice"));
                    }
                    fields.push((key, from_msgpack(v)?));
                }
                Value::Object(fields)
            }
            M::Ext(-1, data) => Value::DateTime(timestamp(&data)?),
            M::Ext(t, _) => return Err(format!("extension type {t} isn't supported")),
        })
    }

    /// The timestamp extension's 4-, 8- and 12-byte forms.
    fn timestamp(data: &[u8]) -> Result<Timestamp, String> {
        match data.len() {
            4 => Ok(Timestamp {
                seconds: i64::from(u32::from_be_bytes(data.try_into().unwrap_or_default())),
                nanos: 0,
            }),
            8 => {
                let n = u64::from_be_bytes(data.try_into().unwrap_or_default());
                Ok(Timestamp {
                    seconds: (n & 0x3_ffff_ffff) as i64,
                    nanos: (n >> 34) as i32,
                })
            }
            12 => Ok(Timestamp {
                nanos: u32::from_be_bytes(data[..4].try_into().unwrap_or_default()) as i32,
                seconds: i64::from_be_bytes(data[4..].try_into().unwrap_or_default()),
            }),
            n => Err(format!("a timestamp of {n} bytes")),
        }
    }

    pub fn encode(value: &Value) -> Result<Vec<u8>, String> {
        let mut out = vec![];
        rmpv::encode::write_value(&mut out, &to_msgpack(value, 0)?).map_err(|e| e.to_string())?;
        Ok(out)
    }

    fn to_msgpack(value: &Value, depth: usize) -> Result<M, String> {
        if depth > MAX_DEPTH {
            return Err(format!("nested deeper than {MAX_DEPTH} levels"));
        }
        let items = |values: &[Value]| -> Result<M, String> {
            Ok(M::Array(
                values
                    .iter()
                    .map(|v| to_msgpack(v, depth + 1))
                    .collect::<Result<_, _>>()?,
            ))
        };
        Ok(match value {
            Value::Null => M::Nil,
            Value::Bool(b) => M::Boolean(*b),
            Value::String(s) => M::String(s.clone().into()),
            Value::I32(n) => M::from(*n),
            Value::I64(n) => M::from(*n),
            Value::U32(n) => M::from(*n),
            Value::U64(n) => M::from(*n),
            Value::F32(n) => M::F32(*n),
            Value::F64(n) => M::F64(*n),
            Value::Bytes(b) => M::Binary(b.clone()),
            Value::Blob(r) => to_msgpack(
                &crate::json::decode(crate::value::blob_json(r).to_string().as_bytes(), None)?,
                depth + 1,
            )?,
            Value::DateTime(t) => {
                let nanos = t.nanos.max(0) as u32;
                let data = if (0..1 << 34).contains(&t.seconds) {
                    ((u64::from(nanos) << 34) | t.seconds as u64)
                        .to_be_bytes()
                        .to_vec()
                } else {
                    let mut d = nanos.to_be_bytes().to_vec();
                    d.extend_from_slice(&t.seconds.to_be_bytes());
                    d
                };
                M::Ext(-1, data)
            }
            Value::Array(values) => items(values)?,
            Value::Packed(p) => items(&p.to_values())?,
            Value::Map(m) => M::Map(
                m.iter()
                    .map(|(k, v)| Ok((M::String(k.clone().into()), to_msgpack(v, depth + 1)?)))
                    .collect::<Result<_, String>>()?,
            ),
            Value::Object(f) => M::Map(
                f.iter()
                    .map(|(k, v)| Ok((M::String(k.clone().into()), to_msgpack(v, depth + 1)?)))
                    .collect::<Result<_, String>>()?,
            ),
        })
    }
}

#[cfg(feature = "msgpack")]
pub use imp::{decode_all, encode, read_value};

#[cfg(not(feature = "msgpack"))]
pub fn read_value(_: &mut dyn std::io::BufRead) -> Result<Option<Value>, String> {
    Err(super::not_built("MessagePack"))
}

#[cfg(not(feature = "msgpack"))]
pub fn decode_all(_: &[u8]) -> Result<Vec<Value>, String> {
    Err(super::not_built("MessagePack"))
}

#[cfg(not(feature = "msgpack"))]
pub fn encode(_: &Value) -> Result<Vec<u8>, String> {
    Err(super::not_built("MessagePack"))
}

#[cfg(all(test, feature = "msgpack"))]
mod tests {
    use super::*;
    use pbjson_types::Timestamp;

    #[test]
    fn round_trips_every_type() {
        let v = Value::Object(vec![
            ("i".into(), Value::I64(-5)),
            ("u".into(), Value::U64(u64::MAX)),
            ("f".into(), Value::F64(0.25)),
            ("s".into(), Value::String("hé".into())),
            ("b".into(), Value::Bytes(vec![0, 255])),
            (
                "t".into(),
                Value::DateTime(Timestamp {
                    seconds: 1_765_000_000,
                    nanos: 5,
                }),
            ),
            (
                "old".into(),
                Value::DateTime(Timestamp {
                    seconds: -1,
                    nanos: 0,
                }),
            ),
            (
                "a".into(),
                Value::Array(vec![Value::Null, Value::Bool(true)]),
            ),
        ]);
        let bytes = encode(&v).unwrap();
        // Two values in a row: a stream.
        let mut two = bytes.clone();
        two.extend_from_slice(&bytes);
        assert_eq!(decode_all(&two).unwrap(), vec![v.clone(), v]);
        assert!(decode_all(&bytes[..bytes.len() - 1]).is_err());
    }

    #[test]
    fn integer_keys_and_refused_extensions() {
        // {1: "a"}
        assert_eq!(
            decode_all(&[0x81, 0x01, 0xa1, b'a']).unwrap(),
            vec![Value::Object(vec![("1".into(), Value::String("a".into()))])]
        );
        // ext 8 of type 5
        assert!(
            decode_all(&[0xd4, 0x05, 0x00])
                .unwrap_err()
                .contains("extension type 5")
        );
    }
}

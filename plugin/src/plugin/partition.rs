//! Partition keys as the hub computes them (protocol, section 7.2): which
//! slot an event belongs to. A source that the scene runs on every host,
//! each reading the same input (a table, a folder), emits only what
//! belongs to the slots held there ([`Slots::slot_for`] /
//! [`Slots::is_mine`]), so each key is read by one host.
//!
//! The key's canonical bytes: a string's UTF-8 bytes, a byte string's
//! bytes, an integer as its decimal text, null (or a missing field) as
//! nothing, anything else as its JSON text; a key of several fields joins
//! its parts, each preceded by its length (u32, little-endian). Its hash is
//! the key itself for a key of one integer field, else XXH3-64 of the
//! canonical bytes; the slot is the hash modulo the scene's slot count.
//! (Arrays, objects and floats are written as JSON here as best it can: a
//! key of those may be placed on another slot than the hub's, which costs a
//! forward between hosts, nothing more.)
//!
//! [`Slots::slot_for`]: crate::plugin::slots::Slots::slot_for
//! [`Slots::is_mine`]: crate::plugin::slots::Slots::is_mine

use crate::schema::payload::{FieldValue, PluginPayload, field_value::Value};

/// One step of a key path.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    Key(String),
    Index(usize),
}

/// A dot path into a payload: `a`, `a.b`, `a[0]`, `a["key with spaces"]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyPath(Vec<Segment>);

impl KeyPath {
    /// Parses a path as the node's settings write it.
    pub fn parse(text: &str) -> Result<Self, String> {
        let err = |m: &str| format!("key path {text:?}: {m}");
        let mut segments = vec![];
        let mut rest = text;
        let bare = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        while !rest.is_empty() {
            if let Some(after) = rest.strip_prefix('[') {
                if segments.is_empty() {
                    return Err(err("must start with a field name"));
                }
                if let Some(quoted) = after.strip_prefix('"') {
                    let mut key = String::new();
                    let mut chars = quoted.char_indices();
                    let end = loop {
                        match chars.next() {
                            None => return Err(err("unterminated quoted key")),
                            Some((i, '"')) => break i,
                            Some((_, '\\')) => match chars.next() {
                                Some((_, c @ ('"' | '\\'))) => key.push(c),
                                _ => return Err(err("only \\\" and \\\\ can be escaped")),
                            },
                            Some((_, c)) => key.push(c),
                        }
                    };
                    rest = quoted[end + 1..]
                        .strip_prefix(']')
                        .ok_or_else(|| err("expected ']' after a quoted key"))?;
                    if key.is_empty() {
                        return Err(err("empty key"));
                    }
                    segments.push(Segment::Key(key));
                } else {
                    let digits =
                        after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len();
                    let index = after[..digits]
                        .parse()
                        .map_err(|_| err("expected an index like [0] or a key like [\"k\"]"))?;
                    rest = after[digits..]
                        .strip_prefix(']')
                        .ok_or_else(|| err("expected ']'"))?;
                    segments.push(Segment::Index(index));
                }
                continue;
            }
            if !segments.is_empty() {
                rest = rest
                    .strip_prefix('.')
                    .ok_or_else(|| err("expected '.' or '[' between segments"))?;
            }
            let len = rest.len() - rest.trim_start_matches(bare).len();
            if len == 0 {
                return Err(err("expected a key"));
            }
            segments.push(Segment::Key(rest[..len].to_string()));
            rest = &rest[len..];
        }
        if segments.is_empty() {
            return Err(err("empty"));
        }
        Ok(Self(segments))
    }

    /// The top-level field the path starts at.
    pub fn root(&self) -> &str {
        match self.0.first() {
            Some(Segment::Key(k)) => k,
            _ => "",
        }
    }

    /// The value at the path, if there is one.
    pub fn get<'a>(&self, payload: &'a PluginPayload) -> Option<&'a FieldValue> {
        let mut segments = self.0.iter();
        let Some(Segment::Key(first)) = segments.next() else {
            return None;
        };
        let mut current = payload
            .fields
            .iter()
            .find(|f| &f.key == first)?
            .value
            .as_ref()?;
        for segment in segments {
            current = match (segment, current.value.as_ref()?) {
                (Segment::Key(k), Value::Object(m) | Value::Map(m)) => m.value.get(k)?,
                (Segment::Index(n), Value::Array(a)) => a.value.get(*n)?,
                _ => return None,
            };
        }
        Some(current)
    }
}

/// The hash of the key `paths` give in `payload` (see the module docs).
pub fn key_hash(payload: &PluginPayload, paths: &[KeyPath]) -> u64 {
    let parts: Vec<Option<&FieldValue>> = paths.iter().map(|p| p.get(payload)).collect();
    if let [Some(v)] = parts.as_slice()
        && let Some(n) = integer(v)
    {
        return n as u64;
    }
    let bytes = if let [one] = parts.as_slice() {
        one.map(canonical).unwrap_or_default()
    } else {
        let mut out = vec![];
        for part in parts {
            let b = part.map(canonical).unwrap_or_default();
            out.extend_from_slice(&(b.len() as u32).to_le_bytes());
            out.extend_from_slice(&b);
        }
        out
    };
    twox_hash::XxHash3_64::oneshot(&bytes)
}

/// The hash of a key given as text (a template's): XXH3-64 of its UTF-8
/// bytes.
pub fn text_hash(text: &str) -> u64 {
    twox_hash::XxHash3_64::oneshot(text.as_bytes())
}

/// A partition key written as a template (feature `key-template`): Jinja
/// syntax rendered by MiniJinja, with the payload's fields as variables and
/// `payload` the whole payload, all as JSON (datetimes as RFC 3339 text,
/// bytes as base64); MiniJinja's own filters and tests only; a missing
/// variable renders as nothing; nothing is escaped; at most
/// [`KeyTemplate::FUEL`] steps per render. The key is the rendered text,
/// its hash [`text_hash`]: so the hub and a plugin agree. (Protocol,
/// section 7.2.)
#[cfg(feature = "key-template")]
pub struct KeyTemplate {
    env: minijinja::Environment<'static>,
}

#[cfg(feature = "key-template")]
impl std::fmt::Debug for KeyTemplate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyTemplate")
    }
}

#[cfg(feature = "key-template")]
impl KeyTemplate {
    /// Steps a render may take.
    pub const FUEL: u64 = 100_000;
    /// The longest template, and the longest key it may render.
    pub const MAX_BYTES: usize = 4096;

    /// Compiles `source`; a syntax error is described.
    pub fn parse(source: &str) -> Result<Self, String> {
        if source.len() > Self::MAX_BYTES {
            return Err(format!(
                "key template: {} bytes, more than {}",
                source.len(),
                Self::MAX_BYTES
            ));
        }
        let mut env = minijinja::Environment::new();
        env.set_fuel(Some(Self::FUEL));
        env.set_undefined_behavior(minijinja::UndefinedBehavior::Chainable);
        env.set_auto_escape_callback(|_| minijinja::AutoEscape::None);
        env.add_template_owned("key", source.to_string())
            .map_err(|e| format!("key template: {}", describe(&e)))?;
        Ok(Self { env })
    }

    /// The key `payload` gives.
    pub fn render(&self, payload: &PluginPayload) -> Result<String, String> {
        let mut context = serde_json::Map::new();
        for f in &payload.fields {
            let value = f.value.as_ref().map_or(serde_json::Value::Null, json);
            context.insert(f.key.clone(), value);
        }
        let whole = serde_json::Value::Object(context.clone());
        context.insert("payload".into(), whole);
        let template = self.env.get_template("key").map_err(|e| describe(&e))?;
        let out = template
            .render(minijinja::Value::from(minijinja::value::Serde(context)))
            .map_err(|e| format!("key template: {}", describe(&e)))?;
        if out.len() > Self::MAX_BYTES {
            return Err(format!(
                "key template: rendered {} bytes, more than {}",
                out.len(),
                Self::MAX_BYTES
            ));
        }
        Ok(out)
    }

    /// The hash of the key `payload` gives; a render that fails is the
    /// empty key's.
    pub fn hash(&self, payload: &PluginPayload) -> u64 {
        text_hash(&self.render(payload).unwrap_or_default())
    }
}

#[cfg(feature = "key-template")]
fn describe(e: &minijinja::Error) -> String {
    match e.line() {
        Some(line) => format!("{} (line {line})", e.kind()),
        None => e.to_string(),
    }
    .to_string()
        + &e.detail().map(|d| format!(": {d}")).unwrap_or_default()
}

/// The slot of `hash` among `slots`.
pub fn slot_of(hash: u64, slots: u32) -> u32 {
    (hash % u64::from(slots.max(1))) as u32
}

fn integer(v: &FieldValue) -> Option<i128> {
    Some(match v.value.as_ref()? {
        Value::I32(n) => i128::from(*n),
        Value::I64(n) => i128::from(*n),
        Value::U32(n) => i128::from(*n),
        Value::U64(n) => i128::from(*n),
        _ => return None,
    })
}

fn canonical(v: &FieldValue) -> Vec<u8> {
    match v.value.as_ref() {
        None => vec![],
        Some(Value::String(s)) => s.as_bytes().to_vec(),
        Some(Value::Bytes(b)) => b.clone(),
        // The blob's contents stand for it (copies of it key alike).
        Some(Value::BlobRef(r)) => super::blob::key(r).into_bytes(),
        Some(_) => match integer(v) {
            Some(n) => n.to_string().into_bytes(),
            None => json(v).to_string().into_bytes(),
        },
    }
}

/// A value as JSON, as the hub writes it for keys.
fn json(v: &FieldValue) -> serde_json::Value {
    use serde_json::Value as J;
    let float = |f: f64| serde_json::Number::from_f64(f).map_or(J::Null, J::Number);
    let list = |items: Vec<J>| J::Array(items);
    match v.value.as_ref() {
        None => J::Null,
        Some(Value::String(s)) => J::String(s.clone()),
        Some(Value::Bool(b)) => J::Bool(*b),
        Some(Value::I32(n)) => J::from(*n),
        Some(Value::I64(n)) => J::from(*n),
        Some(Value::U32(n)) => J::from(*n),
        Some(Value::U64(n)) => J::from(*n),
        Some(Value::F32(n)) => float(f64::from(*n)),
        Some(Value::F64(n)) => float(*n),
        Some(Value::DateTime(t)) => J::String(rfc3339(t.seconds, t.nanos)),
        Some(Value::Bytes(b)) => J::String(base64(b)),
        Some(Value::Array(a)) => list(a.value.iter().map(json).collect()),
        Some(Value::Map(m) | Value::Object(m)) => {
            let mut keys: Vec<&String> = m.value.keys().collect();
            keys.sort();
            J::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), json(&m.value[k])))
                    .collect(),
            )
        }
        Some(Value::PackedF32(p)) => list(p.values.iter().map(|f| float(f64::from(*f))).collect()),
        Some(Value::PackedF64(p)) => list(p.values.iter().map(|f| float(*f)).collect()),
        Some(Value::PackedI32(p)) => list(p.values.iter().map(|n| J::from(*n)).collect()),
        Some(Value::PackedI64(p)) => list(p.values.iter().map(|n| J::from(*n)).collect()),
        Some(Value::PackedU32(p)) => list(p.values.iter().map(|n| J::from(*n)).collect()),
        Some(Value::PackedU64(p)) => list(p.values.iter().map(|n| J::from(*n)).collect()),
        Some(Value::BlobRef(r)) => super::blob::to_json(r),
    }
}

/// A time as RFC 3339 in UTC, fractions in 3, 6 or 9 digits as needed (as
/// the hub writes times in JSON).
fn rfc3339(seconds: i64, nanos: i32) -> String {
    let days = seconds.div_euclid(86_400);
    let secs = seconds.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let nanos = nanos.max(0);
    let fraction = if nanos == 0 {
        String::new()
    } else if nanos % 1_000_000 == 0 {
        format!(".{:03}", nanos / 1_000_000)
    } else if nanos % 1_000 == 0 {
        format!(".{:06}", nanos / 1_000)
    } else {
        format!(".{nanos:09}")
    };
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}{fraction}Z",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

/// Standard base64, padded (as the hub writes bytes in JSON).
fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::payload::{Field, MapValue};

    fn field(key: &str, value: Value) -> Field {
        Field {
            key: key.into(),
            value: Some(FieldValue { value: Some(value) }),
        }
    }

    #[test]
    fn paths_parse_and_find_values() {
        let inner = MapValue {
            value: [(
                "b c".to_string(),
                FieldValue {
                    value: Some(Value::U32(7)),
                },
            )]
            .into(),
        };
        let payload = PluginPayload {
            fields: vec![field("a", Value::Object(inner))],
        };
        let path = KeyPath::parse("a[\"b c\"]").unwrap();
        assert_eq!(
            path.get(&payload).and_then(|v| v.value.clone()),
            Some(Value::U32(7))
        );
        for bad in ["", ".a", "a.", "a..b", "[0]", "a[x]", "a[\"\"]", "a b"] {
            assert!(KeyPath::parse(bad).is_err(), "{bad}");
        }
        assert!(KeyPath::parse("a.b[2].c-d_e").is_ok());
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"abc"), "YWJj");
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(rfc3339(0, 0), "1970-01-01T00:00:00Z");
        assert_eq!(
            rfc3339(1_709_210_096, 5_000_000),
            "2024-02-29T12:34:56.005Z"
        );
        assert_eq!(rfc3339(-1, 1), "1969-12-31T23:59:59.000000001Z");
    }

    #[test]
    fn integers_are_their_own_hash_and_text_is_hashed() {
        let one = |v| PluginPayload {
            fields: vec![field("k", v)],
        };
        let k = [KeyPath::parse("k").unwrap()];
        assert_eq!(key_hash(&one(Value::I64(42)), &k), 42);
        assert_eq!(key_hash(&one(Value::I32(-1)), &k), u64::MAX);
        assert_eq!(
            key_hash(&one(Value::String("a".into())), &k),
            twox_hash::XxHash3_64::oneshot(b"a")
        );
        assert_eq!(slot_of(42, 8), 2);
        // Missing = empty.
        assert_eq!(
            key_hash(&PluginPayload::default(), &k),
            twox_hash::XxHash3_64::oneshot(b"")
        );
    }

    #[cfg(feature = "key-template")]
    #[test]
    fn templates_render_their_key_from_the_payload() {
        let payload = PluginPayload {
            fields: vec![
                field("region", Value::String("eu".into())),
                field("n", Value::I64(7)),
            ],
        };
        let t = KeyTemplate::parse("{{ region }}/{{ n % 4 }}").unwrap();
        assert_eq!(t.render(&payload).unwrap(), "eu/3");
        assert_eq!(t.hash(&payload), text_hash("eu/3"));
        // A missing field renders as nothing.
        let t = KeyTemplate::parse("{{ missing.deeper }}-{{ payload.region | upper }}").unwrap();
        assert_eq!(t.render(&payload).unwrap(), "-EU");
        assert!(KeyTemplate::parse("{{ unclosed").is_err());
        // Runaway templates stop.
        let t = KeyTemplate::parse("{% for i in range(1000000) %}x{% endfor %}").unwrap();
        assert!(t.render(&payload).is_err());
    }
}

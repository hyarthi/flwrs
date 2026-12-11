//! Decodes a message by the packet's fields: binary fields from its body, a
//! line's fields from its pattern's named groups. With message types, the
//! first type whose constants (and pattern) match is the message's.

use super::packet::{Const, Field, Framing, Layout, Message, Packet, Size, WireType};
use flwrs_plugin::schema::payload::field_value::Value;

/// A decoded value; `None` is null (a line's optional group that didn't match).
pub type Values = Vec<(String, Option<Value>)>;

#[derive(Debug, Clone, PartialEq)]
pub struct Decoded {
    /// The message type's name (message types only).
    pub message: Option<String>,
    pub values: Values,
}

/// Why a message didn't decode.
#[derive(Debug)]
enum Fail {
    /// A constant didn't match: (with message types) another type's message.
    Mismatch(String),
    /// The message is too short for a field (or another type's).
    Short(String),
    /// The value couldn't be read (a line's number that isn't one).
    Bad(String),
}

impl Fail {
    fn text(self) -> String {
        match self {
            Self::Mismatch(s) | Self::Short(s) | Self::Bad(s) => s,
        }
    }
}

/// A binary message's body: without its sync (start) bytes, checksum and
/// end bytes.
pub fn body<'a>(framing: &Framing, message: &'a [u8]) -> &'a [u8] {
    let (start, checksum, end) = match framing {
        Framing::Binary(b) => (b.sync.len(), b.checksum, b.end.len()),
        Framing::Delimited(d) => (d.start.len(), d.checksum, d.end.len()),
        _ => return message,
    };
    let stop = message
        .len()
        .saturating_sub(checksum.map_or(0, |c| c.algorithm.size()) + end);
    &message[start.min(stop)..stop]
}

/// Decodes a message (`None` for a raw packet, which has nothing to decode).
pub fn decode(packet: &Packet, message: &[u8]) -> Option<Result<Decoded, String>> {
    let text = packet.is_text();
    let body = body(&packet.framing, message);
    let one = |m: &Message| {
        if text {
            decode_line(m, body)
        } else {
            decode_binary(m, body)
        }
    };
    Some(match &packet.layout {
        Layout::Raw => return None,
        Layout::Single(m) => one(m)
            .map(|values| Decoded {
                message: None,
                values,
            })
            .map_err(Fail::text),
        Layout::Messages(messages) => {
            let mut first_short = None;
            let mut found = None;
            for m in messages {
                match one(m) {
                    Ok(values) => {
                        found = Some(Decoded {
                            message: Some(m.name.clone()),
                            values,
                        });
                        break;
                    }
                    Err(Fail::Mismatch(_)) => {}
                    Err(Fail::Short(s)) => {
                        first_short.get_or_insert(format!("{}: {s}", m.name));
                    }
                    Err(Fail::Bad(s)) => {
                        found = None;
                        first_short = Some(format!("{}: {s}", m.name));
                        break;
                    }
                }
            }
            found.ok_or_else(|| match first_short {
                Some(s) => format!("no message type matches ({s})"),
                None => "no message type matches".into(),
            })
        }
    })
}

pub(crate) fn read_uint(bytes: &[u8], little: bool) -> u64 {
    if little {
        bytes.iter().rev().fold(0, |a, b| (a << 8) | u64::from(*b))
    } else {
        bytes.iter().fold(0, |a, b| (a << 8) | u64::from(*b))
    }
}

/// Seven bits per byte (MIDI, Pololu), the rest ignored.
fn read_septets(bytes: &[u8], little: bool) -> u64 {
    let fold = |a: u64, b: &u8| (a << 7) | u64::from(*b & 0x7F);
    if little {
        bytes.iter().rev().fold(0, fold)
    } else {
        bytes.iter().fold(0, fold)
    }
}

fn decode_binary(m: &Message, body: &[u8]) -> Result<Values, Fail> {
    let mut values = Vec::new();
    let mut ints: Vec<Option<i128>> = Vec::with_capacity(m.fields.len());
    let mut pos = 0usize;
    for f in &m.fields {
        let start = f.at.unwrap_or(pos);
        let size = match (f.wire_type, &f.size) {
            (WireType::Int(t), _) => t.bytes,
            (WireType::Float { bytes, .. }, _) => bytes,
            (_, Size::Fixed(n)) => *n,
            (_, Size::Rest) => body.len().saturating_sub(start),
            (_, Size::From(i)) => match ints.get(*i).copied().flatten() {
                Some(n) if n >= 0 => n as usize,
                _ => return Err(Fail::Bad(format!("{}: its size field is negative", f.name))),
            },
            (_, Size::Natural) => 0,
        };
        let end = start + size;
        let Some(bytes) = body.get(start..end) else {
            return Err(Fail::Short(format!(
                "{} needs bytes {start}..{end} of the body, which has {}",
                f.name,
                body.len()
            )));
        };
        pos = end;
        let (int, value) = binary_value(f, bytes)?;
        ints.push(int);
        if f.emit
            && let Some(v) = value
        {
            values.push((f.name.clone(), Some(v)));
        }
    }
    Ok(values)
}

fn mismatch(f: &Field, got: impl std::fmt::Display, want: impl std::fmt::Display) -> Fail {
    Fail::Mismatch(format!("{} is {got}, not {want}", f.name))
}

/// A binary field's value (and its integer, for later sizes).
fn binary_value(f: &Field, bytes: &[u8]) -> Result<(Option<i128>, Option<Value>), Fail> {
    Ok(match f.wire_type {
        WireType::Int(t) => {
            let raw = if f.septets {
                read_septets(bytes, t.little)
            } else {
                read_uint(bytes, t.little)
            };
            let n: i128 = if f.mask.is_some() || f.shift > 0 {
                i128::from((raw & f.mask.unwrap_or(u64::MAX)) >> f.shift)
            } else if t.signed {
                let bits = t.bytes * if f.septets { 7 } else { 8 };
                i128::from(((raw << (64 - bits)) as i64) >> (64 - bits))
            } else {
                i128::from(raw)
            };
            if let Some(Const::Int(c)) = &f.constant
                && *c != n
            {
                return Err(mismatch(f, n, c));
            }
            (Some(n), Some(number(f, n, t.signed, t.bytes)))
        }
        WireType::Float { bytes: 4, little } => {
            let v = f32::from_bits(read_uint(bytes, little) as u32);
            check_float(f, f64::from(v))?;
            (
                None,
                Some(scaled_float(f, f64::from(v)).unwrap_or(Value::F32(v))),
            )
        }
        WireType::Float { little, .. } => {
            let v = f64::from_bits(read_uint(bytes, little));
            check_float(f, v)?;
            (None, Some(scaled_float(f, v).unwrap_or(Value::F64(v))))
        }
        WireType::Bytes => {
            if let Some(Const::Bytes(c)) = &f.constant
                && c.as_slice() != bytes
            {
                return Err(mismatch(f, hex(bytes), hex(c)));
            }
            (None, Some(Value::Bytes(bytes.to_vec())))
        }
        WireType::Str => {
            let text = String::from_utf8_lossy(bytes);
            let text = if f.trim {
                text.trim_matches(|c: char| c == '\0' || c.is_whitespace())
            } else {
                &text
            };
            if let Some(Const::Str(c)) = &f.constant
                && c != text
            {
                return Err(mismatch(f, format!("{text:?}"), format!("{c:?}")));
            }
            (None, Some(Value::String(text.to_string())))
        }
        WireType::Skip => (None, None),
        _ => {
            return Err(Fail::Bad(format!(
                "{}: a text field in a binary message",
                f.name
            )));
        }
    })
}

fn check_float(f: &Field, v: f64) -> Result<(), Fail> {
    match &f.constant {
        Some(Const::Float(c)) if *c != v => Err(mismatch(f, v, c)),
        _ => Ok(()),
    }
}

/// `v × scale + add`. A scale that's 1 / n for a whole n (0.01, 0.1, 0.5)
/// divides by n instead: 2258 / 100 is 22.58, where 2258 × 0.01 is
/// 22.580000000000002 (0.01 has no exact binary form).
fn scaled(f: &Field, v: f64) -> f64 {
    let scale = f.scale.unwrap_or(1.0);
    let n = (1.0 / scale).round();
    let v = if n.abs() >= 2.0 && (1.0 / scale - n).abs() <= 1e-9 * n.abs() {
        v / n
    } else {
        v * scale
    };
    v + f.add.unwrap_or(0.0)
}

fn scaled_float(f: &Field, v: f64) -> Option<Value> {
    (f.scale.is_some() || f.add.is_some()).then(|| Value::F64(scaled(f, v)))
}

/// An integer's output: its name, scaled, or as its type.
fn number(f: &Field, n: i128, signed: bool, bytes: usize) -> Value {
    if let Some(names) = &f.names {
        return Value::String(names.get(&n).cloned().unwrap_or_else(|| n.to_string()));
    }
    if f.scale.is_some() || f.add.is_some() {
        return Value::F64(scaled(f, n as f64));
    }
    match (signed && f.mask.is_none() && f.shift == 0, bytes) {
        (false, 1..=4) => Value::U32(n as u32),
        (false, _) => Value::U64(n as u64),
        (true, 1..=4) => Value::I32(n as i32),
        (true, _) => Value::I64(n as i64),
    }
}

use super::packet::hex;

fn decode_line(m: &Message, line: &[u8]) -> Result<Values, Fail> {
    let text = String::from_utf8_lossy(line);
    let pattern = m.pattern.as_ref().expect("lines have a pattern");
    let Some(caps) = pattern.captures(&text) else {
        return Err(Fail::Mismatch("the line doesn't match the pattern".into()));
    };
    let mut values = Vec::new();
    for f in &m.fields {
        let Some(found) = caps.name(&f.group) else {
            if f.constant.is_some() {
                return Err(Fail::Mismatch(format!("{} is missing", f.name)));
            }
            if f.emit {
                values.push((f.name.clone(), None));
            }
            continue;
        };
        let raw = found.as_str();
        let s = raw.trim();
        let bad = |what: &str| Fail::Bad(format!("{}: {raw:?} isn't {what}", f.name));
        let value = match f.wire_type {
            WireType::TextStr => {
                let s = if f.trim { s } else { raw };
                if let Some(Const::Str(c)) = &f.constant
                    && c != s
                {
                    return Err(mismatch(f, format!("{s:?}"), format!("{c:?}")));
                }
                Value::String(s.to_string())
            }
            WireType::TextInt | WireType::TextUint => {
                let n: i128 = if f.wire_type == WireType::TextInt {
                    s.parse::<i64>()
                        .map(i128::from)
                        .map_err(|_| bad("an integer"))?
                } else {
                    s.parse::<u64>()
                        .map(i128::from)
                        .map_err(|_| bad("an unsigned integer"))?
                };
                if let Some(Const::Int(c)) = &f.constant
                    && *c != n
                {
                    return Err(mismatch(f, n, c));
                }
                if let Some(names) = &f.names {
                    Value::String(names.get(&n).cloned().unwrap_or_else(|| n.to_string()))
                } else if f.scale.is_some() || f.add.is_some() {
                    Value::F64(scaled(f, n as f64))
                } else if f.wire_type == WireType::TextInt {
                    Value::I64(n as i64)
                } else {
                    Value::U64(n as u64)
                }
            }
            WireType::TextFloat => {
                let v: f64 = s.parse().map_err(|_| bad("a number"))?;
                check_float(f, v)?;
                Value::F64(scaled(f, v))
            }
            WireType::TextBool => {
                let v = match s.to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" | "on" => true,
                    "false" | "0" | "no" | "off" => false,
                    _ => return Err(bad("true or false")),
                };
                if let Some(Const::Bool(c)) = &f.constant
                    && *c != v
                {
                    return Err(mismatch(f, v, c));
                }
                Value::Bool(v)
            }
            _ => return Err(Fail::Bad(format!("{}: a binary field in a line", f.name))),
        };
        if f.emit {
            values.push((f.name.clone(), Some(value)));
        }
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const GY: [u8; 9] = [0x5A, 0x5A, 0x45, 0x04, 0x09, 0x74, 0x0A, 0x6B, 0xEF];

    fn packet(v: serde_json::Value) -> Packet {
        Packet::parse(&v).unwrap()
    }

    fn ok(p: &Packet, m: &[u8]) -> Decoded {
        decode(p, m).unwrap().unwrap()
    }

    #[test]
    fn scales_like_a_person_would() {
        let p = Packet::parse(&super::super::packet::tests::gy906()).unwrap();
        // 2258 hundredths: exactly 22.58, not 22.580000000000002.
        let m = [0x5A, 0x5A, 0x45, 0x04, 0x08, 0xD2, 0x08, 0xEA, 0x00];
        let sum = m[..8].iter().fold(0u8, |a, b| a.wrapping_add(*b));
        let m = [&m[..8], &[sum]].concat();
        let d = decode(&p, &m).unwrap().unwrap();
        assert_eq!(d.values[0], ("object_c".into(), Some(Value::F64(22.58))));
        assert_eq!(d.values[1], ("ambient_c".into(), Some(Value::F64(22.82))));
    }

    #[test]
    fn the_thermometer() {
        let p = Packet::parse(&super::super::packet::tests::gy906()).unwrap();
        let d = ok(&p, &GY);
        assert_eq!(d.message, None);
        assert_eq!(
            d.values,
            [
                ("object_c".to_string(), Some(Value::F64(24.2))),
                ("ambient_c".to_string(), Some(Value::F64(26.67))),
            ]
        );
        // Another kind of reading than 0x45: not this message.
        let mut other = GY;
        other[2] = 0x15;
        other[8] = other[8].wrapping_sub(0x30);
        let e = decode(&p, &other).unwrap().unwrap_err();
        assert!(e.contains("kind is 21, not 69"), "{e}");
    }

    #[test]
    fn integers_floats_strings_and_bits() {
        let p = packet(json!({
            "framing": {"type": "binary", "size": 16},
            "fields": [
                {"name": "a", "type": "s2be"},
                {"name": "b", "type": "u4le"},
                {"name": "hi", "type": "u1", "mask": 240, "shift": 4},
                {"name": "lo", "type": "u1", "at": 6, "mask": 15},
                {"name": "f", "type": "f4le"},
                {"name": "s", "type": "str", "size": 3},
                {"name": "x", "type": "skip", "size": 1},
                {"name": "state", "type": "u1", "enum": {"0": "off", "1": "on"}}
            ]
        }));
        let mut m = vec![0xFF, 0xFE, 0x01, 0x00, 0x00, 0x00, 0xA5];
        m.extend(1.5f32.to_le_bytes());
        m.extend(b"ab\0");
        m.extend([0x00, 0x01]);
        let d = ok(&p, &m);
        assert_eq!(
            d.values,
            [
                ("a".into(), Some(Value::I32(-2))),
                ("b".into(), Some(Value::U32(1))),
                ("hi".into(), Some(Value::U32(0xA))),
                ("lo".into(), Some(Value::U32(5))),
                ("f".into(), Some(Value::F32(1.5))),
                ("s".into(), Some(Value::String("ab".into()))),
                ("state".into(), Some(Value::String("on".into()))),
            ]
        );
        // Too short for a field: an error naming it.
        let e = decode(&p, &m[..6]).unwrap().unwrap_err();
        assert!(e.contains("hi needs bytes 6..7"), "{e}");
    }

    #[test]
    fn message_types() {
        let p = packet(json!({
            "framing": {"type": "binary", "sync": "AA", "length": {"at": 0, "type": "u1"}},
            "messages": [
                {"name": "temp", "fields": [
                    {"name": "len", "type": "u1", "emit": false},
                    {"name": "kind", "type": "u1", "const": 1, "emit": false},
                    {"name": "c", "type": "s2le", "scale": 0.1}]},
                {"name": "label", "fields": [
                    {"name": "len", "type": "u1", "emit": false},
                    {"name": "kind", "type": "u1", "const": 2, "emit": false},
                    {"name": "text", "type": "str", "size": "rest"}]},
                {"name": "other", "fields": [
                    {"name": "len", "type": "u1", "emit": false},
                    {"name": "kind", "type": "u1"}]}
            ]
        }));
        let d = ok(&p, &[0xAA, 0x03, 0x01, 0xF6, 0xFF]);
        assert_eq!(d.message.as_deref(), Some("temp"));
        assert!(matches!(d.values[0].1, Some(Value::F64(v)) if (v + 1.0).abs() < 1e-9));
        let d = ok(&p, &[0xAA, 0x03, 0x02, b'h', b'i']);
        assert_eq!(d.message.as_deref(), Some("label"));
        assert_eq!(
            d.values,
            [("text".into(), Some(Value::String("hi".into())))]
        );
        let d = ok(&p, &[0xAA, 0x01, 0x09]);
        assert_eq!(d.message.as_deref(), Some("other"));
        assert_eq!(d.values, [("kind".into(), Some(Value::U32(9)))]);
    }

    #[test]
    fn no_type_matches() {
        let p = packet(json!({
            "framing": {"type": "binary", "size": 2},
            "messages": [{"name": "a", "fields": [{"name": "k", "type": "u1", "const": 1}]}]
        }));
        assert_eq!(
            decode(&p, &[2, 0]).unwrap().unwrap_err(),
            "no message type matches"
        );
    }

    #[test]
    fn lines() {
        let p = packet(json!({
            "framing": {"type": "lines"},
            "messages": [
                {"name": "reading", "pattern": "^T=(?<t>-?[0-9.]+)(,H=(?<h>[0-9]+))?(,(?<ok>\\w+))?$",
                 "fields": [
                    {"name": "t", "type": "float"},
                    {"name": "h", "type": "uint", "scale": 0.01},
                    {"name": "ok", "type": "bool"}]},
                {"name": "status", "pattern": "^S (?<code>[0-9]+) (?<text>.*)$",
                 "fields": [
                    {"name": "code", "type": "int", "enum": {"0": "ready"}},
                    {"name": "text", "type": "str"}]}
            ]
        }));
        let d = ok(&p, b"T=-1.5,H=4500,yes");
        assert_eq!(d.message.as_deref(), Some("reading"));
        assert_eq!(
            d.values,
            [
                ("t".into(), Some(Value::F64(-1.5))),
                ("h".into(), Some(Value::F64(45.0))),
                ("ok".into(), Some(Value::Bool(true))),
            ]
        );
        let d = ok(&p, b"T=2");
        assert_eq!(d.values[1], ("h".into(), None));
        let d = ok(&p, b"S 0  ready to go ");
        assert_eq!(
            d.values,
            [
                ("code".into(), Some(Value::String("ready".into()))),
                ("text".into(), Some(Value::String("ready to go".into()))),
            ]
        );
        assert!(decode(&p, b"hello").unwrap().is_err());
        let e = decode(&p, b"T=2,maybe").unwrap().unwrap_err();
        assert!(e.contains("isn't true or false"), "{e}");
    }

    #[test]
    fn septets_and_delimited_bodies() {
        let p = packet(json!({
            "framing": {"type": "delimited", "start": "84", "end": "FF"},
            "fields": [{"name": "ch", "type": "u1"}, {"name": "target", "type": "u2le", "septets": true}]
        }));
        // 6000 = 0x1770: low 7 bits 0x70, high 0x2E.
        let d = ok(&p, &[0x84, 0x03, 0x70, 0x2E, 0xFF]);
        assert_eq!(
            d.values,
            [
                ("ch".into(), Some(Value::U32(3))),
                ("target".into(), Some(Value::U32(6000)))
            ]
        );
    }

    #[test]
    fn raw_packets_decode_nothing() {
        assert!(decode(&Packet::raw(), b"abc").is_none());
    }
}

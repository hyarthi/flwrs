//! Commands: a command event's values turned into the bytes the device takes.
//! The reverse of decoding: binary fields written into a body (constants,
//! enum names back to numbers, scaling undone, bits masked and shifted in),
//! or a text command's `format` filled in; then the command framing around
//! it (sync or start bytes, the length filled in, the checksum, the end bytes
//! or the line's delimiter).

use super::decode::Values;
use super::packet::{
    Command, Commands, Const, Field, Format, Framing, MessageSize, Packet, Piece, Reply, Size,
    Spec, WireType,
};
use flwrs_plugin::schema::payload::field_value::Value;
use flwrs_plugin::schema::payload::{FieldValue, PluginPayload};

/// A command event, read: which command and its values.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandEvent {
    /// The command type (`None`: a raw command).
    pub name: Option<String>,
    /// Raw commands: the body.
    pub raw: Option<Vec<u8>>,
    /// Every field's value (constants and defaults included), for encoding
    /// and for matching replies.
    pub values: Values,
}

fn get<'a>(payload: &'a PluginPayload, key: &str) -> Option<&'a Value> {
    payload
        .fields
        .iter()
        .find(|f| f.key == key)?
        .value
        .as_ref()?
        .value
        .as_ref()
}

/// Reads a command event against the packet schema's commands.
pub fn read_event(packet: &Packet, payload: &PluginPayload) -> Result<CommandEvent, String> {
    match &packet.commands {
        Commands::Raw => {
            let raw = match (get(payload, "data"), get(payload, "text")) {
                (Some(Value::Bytes(b)), None) => b.clone(),
                (None, Some(Value::String(s))) => s.clone().into_bytes(),
                (None, None) => return Err("a command needs data (bytes) or text".into()),
                (Some(_), Some(_)) => return Err("give data or text, not both".into()),
                _ => return Err("data is bytes and text a string".into()),
            };
            Ok(CommandEvent {
                name: None,
                raw: Some(raw),
                values: Vec::new(),
            })
        }
        Commands::Types(_) => {
            let name = match get(payload, "command") {
                Some(Value::String(s)) => s.clone(),
                _ => return Err("command: the command type's name".into()),
            };
            let command = packet
                .command(&name)
                .ok_or_else(|| format!("command: no command type {name:?}"))?;
            let object = match get(payload, &name) {
                None => None,
                Some(Value::Object(m)) => Some(&m.value),
                Some(_) => return Err(format!("{name}: an object of the command's fields")),
            };
            // Fields that hold a later field's size are filled in when left out.
            let sizes: Vec<usize> = command
                .fields
                .iter()
                .filter_map(|f| match f.size {
                    Size::From(i) => Some(i),
                    _ => None,
                })
                .collect();
            let mut values = Vec::new();
            for (i, f) in command.fields.iter().enumerate() {
                let given = object
                    .and_then(|o| o.get(&f.name))
                    .and_then(|v: &FieldValue| v.value.clone());
                let value = if let Some(c) = &f.constant {
                    Some(const_value(c))
                } else if f.auto_length || f.wire_type == WireType::Skip {
                    None
                } else {
                    match given.or_else(|| f.default.as_ref().map(const_value)) {
                        Some(v) => Some(v),
                        None if sizes.contains(&i) => None,
                        None => return Err(format!("{name}.{}: missing (no default)", f.name)),
                    }
                };
                values.push((f.name.clone(), value));
            }
            Ok(CommandEvent {
                name: Some(name),
                raw: None,
                values,
            })
        }
    }
}

pub fn const_value(c: &Const) -> Value {
    match c {
        Const::Int(n) if *n >= 0 => Value::U64(*n as u64),
        Const::Int(n) => Value::I64(*n as i64),
        Const::Float(x) => Value::F64(*x),
        Const::Bytes(b) => Value::Bytes(b.clone()),
        Const::Str(s) => Value::String(s.clone()),
        Const::Bool(b) => Value::Bool(*b),
    }
}

/// The command's body (between the framing's parts).
pub fn body(command: &Command, values: &Values) -> Result<Vec<u8>, String> {
    let value = |name: &str| {
        values
            .iter()
            .find(|(k, _)| k == name)
            .and_then(|(_, v)| v.as_ref())
    };
    match &command.format {
        Some(format) => text_body(format, command, &value),
        None => binary_body(command, &value),
    }
}

fn as_f64(v: &Value) -> Option<f64> {
    Some(match v {
        Value::I32(n) => f64::from(*n),
        Value::U32(n) => f64::from(*n),
        Value::I64(n) => *n as f64,
        Value::U64(n) => *n as f64,
        Value::F32(x) => f64::from(*x),
        Value::F64(x) => *x,
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::String(s) => s.trim().parse().ok()?,
        _ => return None,
    })
}

fn as_int(v: &Value) -> Option<i128> {
    Some(match v {
        Value::I32(n) => i128::from(*n),
        Value::U32(n) => i128::from(*n),
        Value::I64(n) => i128::from(*n),
        Value::U64(n) => i128::from(*n),
        Value::Bool(b) => i128::from(*b),
        Value::F32(_) | Value::F64(_) => {
            let x = as_f64(v)?;
            if x.fract() != 0.0 || !x.is_finite() {
                return None;
            }
            x as i128
        }
        Value::String(s) => s.trim().parse().ok()?,
        _ => return None,
    })
}

/// An integer field's number from its value: an enum name, a measurement
/// (scaling undone, rounded), or an integer.
fn int_of(f: &Field, v: &Value) -> Result<i128, String> {
    if let (Some(names), Value::String(s)) = (&f.names, v)
        && let Some((n, _)) = names.iter().find(|(_, name)| *name == s)
    {
        return Ok(*n);
    }
    if f.scale.is_some() || f.add.is_some() {
        let x = as_f64(v).ok_or_else(|| format!("{}: a number", f.name))?;
        let n = ((x - f.add.unwrap_or(0.0)) / f.scale.unwrap_or(1.0)).round();
        if !n.is_finite() {
            return Err(format!("{}: {x} doesn't scale to an integer", f.name));
        }
        return Ok(n as i128);
    }
    as_int(v).ok_or_else(|| match &f.names {
        Some(names) => format!(
            "{}: one of {:?}, or an integer",
            f.name,
            names.values().collect::<Vec<_>>()
        ),
        None => format!("{}: an integer", f.name),
    })
}

fn float_of(f: &Field, v: &Value) -> Result<f64, String> {
    let x = as_f64(v).ok_or_else(|| format!("{}: a number", f.name))?;
    Ok((x - f.add.unwrap_or(0.0)) / f.scale.unwrap_or(1.0))
}

fn bytes_of(f: &Field, v: &Value) -> Result<Vec<u8>, String> {
    match v {
        Value::Bytes(b) => Ok(b.clone()),
        Value::String(s) => Ok(s.clone().into_bytes()),
        _ => Err(format!("{}: bytes or a string", f.name)),
    }
}

/// Puts `bytes` at `at`, growing the body with zeros; ORs into what's there
/// (fields that share bytes through masks).
fn put(body: &mut Vec<u8>, at: usize, bytes: &[u8]) {
    if body.len() < at + bytes.len() {
        body.resize(at + bytes.len(), 0);
    }
    for (i, b) in bytes.iter().enumerate() {
        body[at + i] |= b;
    }
}

fn int_bytes(
    f: &Field,
    n: i128,
    bytes: usize,
    signed: bool,
    little: bool,
) -> Result<Vec<u8>, String> {
    let per = if f.septets { 7 } else { 8 };
    let bits = (bytes * per) as u32;
    let raw: u64 = if f.mask.is_some() || f.shift > 0 {
        if n < 0 {
            return Err(format!("{}: {n} is negative (a masked field)", f.name));
        }
        let shifted = (n as u128) << f.shift;
        let mask = u128::from(f.mask.unwrap_or(u64::MAX)) & ((1u128 << bits) - 1);
        if shifted & !mask != 0 {
            return Err(format!("{}: {n} doesn't fit its bits", f.name));
        }
        shifted as u64
    } else {
        let (min, max) = if signed {
            (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
        } else {
            (0, (1i128 << bits) - 1)
        };
        if n < min || n > max {
            return Err(format!("{}: {n} is out of range ({min} to {max})", f.name));
        }
        (n as u128 & ((1u128 << bits) - 1)) as u64
    };
    let mask = if f.septets { 0x7F } else { 0xFF };
    let mut out: Vec<u8> = (0..bytes)
        .map(|i| ((raw >> (per * i)) & mask) as u8)
        .collect();
    if !little {
        out.reverse();
    }
    Ok(out)
}

fn binary_body<'a>(
    command: &Command,
    value: &dyn Fn(&str) -> Option<&'a Value>,
) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    let mut pos = 0usize;
    // Integer fields' places, for sizes taken from them.
    let mut places: Vec<Option<(usize, Field)>> = Vec::with_capacity(command.fields.len());
    for f in &command.fields {
        let start = f.at.unwrap_or(pos);
        let v = value(&f.name);
        let bytes: Vec<u8> = match f.wire_type {
            WireType::Int(t) => {
                let n = match v {
                    Some(v) => int_of(f, v)?,
                    None => 0, // auto length, or a size filled in below
                };
                int_bytes(f, n, t.bytes, t.signed, t.little)?
            }
            WireType::Float { bytes: 4, little } => {
                let x = float_of(f, v.ok_or_else(|| format!("{}: missing", f.name))?)? as f32;
                if little {
                    x.to_le_bytes().to_vec()
                } else {
                    x.to_be_bytes().to_vec()
                }
            }
            WireType::Float { little, .. } => {
                let x = float_of(f, v.ok_or_else(|| format!("{}: missing", f.name))?)?;
                if little {
                    x.to_le_bytes().to_vec()
                } else {
                    x.to_be_bytes().to_vec()
                }
            }
            WireType::Skip => match f.size {
                Size::Fixed(n) => vec![0; n],
                _ => return Err(format!("{}: skipped bytes need a size", f.name)),
            },
            WireType::Bytes | WireType::Str => {
                let mut data = bytes_of(f, v.ok_or_else(|| format!("{}: missing", f.name))?)?;
                match &f.size {
                    Size::Fixed(n) if data.len() > *n => {
                        return Err(format!(
                            "{}: {} bytes, more than its {n}",
                            f.name,
                            data.len()
                        ));
                    }
                    Size::Fixed(n) if f.wire_type == WireType::Str => data.resize(*n, 0),
                    Size::Fixed(n) if data.len() != *n => {
                        return Err(format!("{}: {} bytes, not {n}", f.name, data.len()));
                    }
                    Size::From(i) => {
                        // The size field holds this length, unless the event set it.
                        let (place, sf) = places[*i].clone().ok_or_else(|| {
                            format!("{}: its size field isn't an integer", f.name)
                        })?;
                        match value(&sf.name) {
                            Some(given) => {
                                if int_of(&sf, given)? != data.len() as i128 {
                                    return Err(format!(
                                        "{}: {} bytes, but {} says {}",
                                        f.name,
                                        data.len(),
                                        sf.name,
                                        int_of(&sf, given)?
                                    ));
                                }
                            }
                            None => {
                                let WireType::Int(t) = sf.wire_type else {
                                    unreachable!()
                                };
                                let n = int_bytes(
                                    &sf,
                                    data.len() as i128,
                                    t.bytes,
                                    t.signed,
                                    t.little,
                                )?;
                                body[place..place + n.len()].copy_from_slice(&n);
                            }
                        }
                    }
                    _ => {}
                }
                data
            }
            _ => return Err(format!("{}: a text field in a binary command", f.name)),
        };
        put(&mut body, start, &bytes);
        places.push(matches!(f.wire_type, WireType::Int(_)).then(|| (start, f.clone())));
        pos = start + bytes.len();
    }
    Ok(body)
}

fn text_body<'a>(
    format: &Format,
    command: &Command,
    value: &dyn Fn(&str) -> Option<&'a Value>,
) -> Result<Vec<u8>, String> {
    let mut out = String::new();
    for piece in &format.0 {
        match piece {
            Piece::Text(t) => out.push_str(t),
            Piece::Value { field, spec } => {
                let f = command
                    .fields
                    .iter()
                    .find(|f| &f.name == field)
                    .expect("checked: the format's fields exist");
                let v = value(field).ok_or_else(|| format!("{field}: missing"))?;
                out.push_str(&text_value(f, v, spec)?);
            }
        }
    }
    Ok(out.into_bytes())
}

fn pad(text: String, spec: &Spec, number: bool) -> String {
    let len = text.chars().count();
    if len >= spec.width {
        return text;
    }
    let fill = spec.width - len;
    if spec.zero && number && spec.left != Some(true) {
        let (sign, digits) = match text.strip_prefix('-') {
            Some(d) => ("-", d),
            None => ("", text.as_str()),
        };
        return format!("{sign}{}{digits}", "0".repeat(fill));
    }
    if spec.left.unwrap_or(!number) {
        format!("{text}{}", " ".repeat(fill))
    } else {
        format!("{}{text}", " ".repeat(fill))
    }
}

fn text_value(f: &Field, v: &Value, spec: &Spec) -> Result<String, String> {
    let int_text = |n: i128| -> Result<String, String> {
        Ok(match spec.conversion {
            Some('x') => format!("{n:x}"),
            Some('X') => format!("{n:X}"),
            Some('o') => format!("{n:o}"),
            Some('b') => format!("{n:b}"),
            Some('c') => char::from_u32(u32::try_from(n).map_err(|_| "not a character")?)
                .ok_or_else(|| format!("{}: {n} isn't a character", f.name))?
                .to_string(),
            Some('f' | 'e') => float_text(n as f64, spec),
            _ => n.to_string(),
        })
    };
    let (text, number) = match f.wire_type {
        WireType::TextInt | WireType::TextUint => {
            let n = int_of(f, v)?;
            if f.wire_type == WireType::TextUint && n < 0 {
                return Err(format!("{}: {n} is negative", f.name));
            }
            (int_text(n)?, spec.conversion != Some('c'))
        }
        WireType::TextFloat => (float_text(float_of(f, v)?, spec), true),
        WireType::TextBool => {
            let b = match v {
                Value::Bool(b) => *b,
                other => as_int(other)
                    .map(|n| n != 0)
                    .ok_or_else(|| format!("{}: true or false", f.name))?,
            };
            (int_text(i128::from(b))?, true)
        }
        _ => {
            let s = match v {
                Value::String(s) => s.clone(),
                Value::Bytes(b) => String::from_utf8_lossy(b).into_owned(),
                other => match as_f64(other) {
                    Some(x) if x.fract() == 0.0 => (x as i128).to_string(),
                    Some(x) => x.to_string(),
                    None => return Err(format!("{}: text", f.name)),
                },
            };
            let s = match spec.precision {
                Some(p) => s.chars().take(p).collect(),
                None => s,
            };
            (s, false)
        }
    };
    Ok(pad(text, spec, number))
}

fn float_text(x: f64, spec: &Spec) -> String {
    match (spec.conversion, spec.precision) {
        (Some('e'), Some(p)) => format!("{x:.p$e}"),
        (Some('e'), None) => format!("{x:e}"),
        (_, Some(p)) => format!("{x:.p$}"),
        (_, None) => x.to_string(),
    }
}

/// Puts the framing around a command's body.
pub fn frame(framing: &Framing, body: &[u8]) -> Result<Vec<u8>, String> {
    match framing {
        Framing::Idle { max_size, .. } => {
            if body.len() > *max_size {
                return Err(format!(
                    "{} bytes, more than max_size {max_size}",
                    body.len()
                ));
            }
            Ok(body.to_vec())
        }
        Framing::Lines {
            delimiter,
            max_size,
            ..
        } => {
            if body.len() > *max_size {
                return Err(format!(
                    "{} bytes, more than max_size {max_size}",
                    body.len()
                ));
            }
            if contains(body, delimiter) {
                return Err("the text has the line's delimiter in it".into());
            }
            let mut out = body.to_vec();
            out.extend_from_slice(delimiter);
            Ok(out)
        }
        Framing::Binary(b) => {
            let mut m = b.sync.clone();
            m.extend_from_slice(body);
            let check = b.checksum.map_or(0, |c| c.algorithm.size());
            let total = m.len() + check + b.end.len();
            match &b.size {
                MessageSize::Fixed(n) if *n != total => {
                    return Err(format!(
                        "the command is {total} bytes; the framing's size is {n}"
                    ));
                }
                MessageSize::Fixed(_) => {}
                MessageSize::Length {
                    offset,
                    int,
                    counts,
                    extra,
                } => {
                    let end = offset + int.bytes;
                    if m.len() < end {
                        return Err("the command is too short for the framing's length".into());
                    }
                    let base = match counts {
                        super::packet::Counts::Rest => end as i64,
                        super::packet::Counts::Message => 0,
                    };
                    let value = total as i64 - base - extra;
                    if value < 0 || (int.bytes < 8 && value >= 1i64 << (8 * int.bytes)) {
                        return Err(format!("the length {value} doesn't fit its field"));
                    }
                    let mut bytes: Vec<u8> =
                        (0..int.bytes).map(|i| (value >> (8 * i)) as u8).collect();
                    if !int.little {
                        bytes.reverse();
                    }
                    m[*offset..end].copy_from_slice(&bytes);
                }
            }
            if total > b.max_size {
                return Err(format!("{total} bytes, more than max_size {}", b.max_size));
            }
            if let Some(c) = b.checksum {
                let from = if c.include_sync { 0 } else { b.sync.len() };
                let sum = c.algorithm.compute(&m[from..]);
                m.extend(checksum_bytes(sum, check, c.endian));
            }
            m.extend_from_slice(&b.end);
            Ok(m)
        }
        Framing::Delimited(d) => {
            let mut m = d.start.clone();
            m.extend_from_slice(body);
            if let Some(c) = d.checksum {
                let from = if c.include_sync { 0 } else { d.start.len() };
                let sum = c.algorithm.compute(&m[from..]);
                m.extend(checksum_bytes(sum, c.algorithm.size(), c.endian));
            }
            if contains(&m[d.start.len()..], &d.end) {
                return Err("the command has the framing's end bytes in it".into());
            }
            m.extend_from_slice(&d.end);
            if m.len() > d.max_size {
                return Err(format!(
                    "{} bytes, more than max_size {}",
                    m.len(),
                    d.max_size
                ));
            }
            Ok(m)
        }
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn checksum_bytes(sum: u32, size: usize, endian: super::checksum::Endian) -> Vec<u8> {
    let mut out: Vec<u8> = (0..size).map(|i| (sum >> (8 * i)) as u8).collect();
    if endian == super::checksum::Endian::Be {
        out.reverse();
    }
    out
}

/// A command ready to write: its bytes and what follows.
#[derive(Debug, Clone)]
pub struct Encoded {
    pub bytes: Vec<u8>,
    pub event: CommandEvent,
    pub reply: Reply,
    pub retry_on_restart: Option<bool>,
}

/// Encodes a command event by the packet schema alone (no script).
pub fn encode(packet: &Packet, payload: &PluginPayload) -> Result<Encoded, String> {
    let event = read_event(packet, payload)?;
    let body = match (&event.raw, &event.name) {
        (Some(raw), _) => raw.clone(),
        (None, Some(name)) => {
            let command = packet.command(name).expect("read_event checked it");
            body(command, &event.values).map_err(|e| format!("{name}.{e}"))?
        }
        (None, None) => unreachable!("an event is raw or named"),
    };
    finish(packet, event, &body)
}

/// Frames a body and attaches the command's reply rule.
pub fn finish(packet: &Packet, event: CommandEvent, body: &[u8]) -> Result<Encoded, String> {
    let bytes = frame(&packet.command_framing, body)?;
    let (reply, retry_on_restart) = match event.name.as_deref().and_then(|n| packet.command(n)) {
        Some(c) => (c.reply.clone(), c.retry_on_restart),
        None => (packet.reply.clone(), None),
    };
    Ok(Encoded {
        bytes,
        event,
        reply,
        retry_on_restart,
    })
}

#[cfg(test)]
mod tests {
    use super::super::decode::decode;
    use super::*;
    use flwrs_plugin::schema::payload::{Field as PayloadField, MapValue};
    use serde_json::json;

    fn command(name: &str, fields: &[(&str, Value)]) -> PluginPayload {
        PluginPayload {
            fields: vec![
                PayloadField {
                    key: "command".into(),
                    value: Some(FieldValue {
                        value: Some(Value::String(name.into())),
                    }),
                },
                PayloadField {
                    key: name.into(),
                    value: Some(FieldValue {
                        value: Some(Value::Object(MapValue {
                            value: fields
                                .iter()
                                .map(|(k, v)| {
                                    (
                                        k.to_string(),
                                        FieldValue {
                                            value: Some(v.clone()),
                                        },
                                    )
                                })
                                .collect(),
                        })),
                    }),
                },
            ],
        }
    }

    #[test]
    fn the_thermometer_commands() {
        let p = Packet::parse(&json!({
            "framing": {"type": "binary", "sync": "5A 5A", "length": {"at": 1, "type": "u1", "extra": 1},
                        "checksum": {"algorithm": "sum8"}},
            "command_framing": {"type": "binary", "sync": "A5", "size": 3, "checksum": {"algorithm": "sum8"}},
            "commands": [{"name": "auto_output", "fields": [{"name": "op", "type": "u1", "const": 69}]}]
        }))
        .unwrap();
        let e = encode(&p, &command("auto_output", &[])).unwrap();
        assert_eq!(e.bytes, [0xA5, 0x45, 0xEA]);
    }

    #[test]
    fn binary_fields_round_trip() {
        let schema = json!({
            "framing": {"type": "binary", "sync": "AA", "length": {"at": 0, "type": "u1"},
                        "checksum": {"algorithm": "crc16_modbus"}},
            "messages": [{"name": "set", "fields": [
                {"name": "len", "type": "u1", "emit": false},
                {"name": "op", "type": "u1", "const": 6, "emit": false},
                {"name": "mode", "type": "u1", "mask": 240, "shift": 4, "enum": {"1": "heat", "2": "cool"}},
                {"name": "fan", "type": "u1", "at": 2, "mask": 15},
                {"name": "temp_c", "type": "s2le", "scale": 0.5},
                {"name": "n", "type": "u1", "emit": false},
                {"name": "label", "type": "str", "size": "n"}
            ]}],
            "commands": [{"name": "set", "fields": [
                {"name": "len", "type": "u1", "auto": "length"},
                {"name": "op", "type": "u1", "const": 6},
                {"name": "mode", "type": "u1", "mask": 240, "shift": 4, "enum": {"1": "heat", "2": "cool"}},
                {"name": "fan", "type": "u1", "at": 2, "mask": 15},
                {"name": "temp_c", "type": "s2le", "scale": 0.5},
                {"name": "n", "type": "u1"},
                {"name": "label", "type": "str", "size": "n"}
            ]}]
        });
        let p = Packet::parse(&schema).unwrap();
        let e = encode(
            &p,
            &command(
                "set",
                &[
                    ("mode", Value::String("cool".into())),
                    ("fan", Value::U32(3)),
                    ("temp_c", Value::F64(-4.5)),
                    ("label", Value::String("hall".into())),
                ],
            ),
        )
        .unwrap();
        // AA len (11 after it) op mode|fan temp(le) n "hall" crc
        assert_eq!(
            &e.bytes[..9],
            &[0xAA, 11, 6, 0x23, 0xF7, 0xFF, 4, b'h', b'a']
        );
        let d = decode(&p, &e.bytes).unwrap().unwrap();
        assert_eq!(d.message.as_deref(), Some("set"));
        assert_eq!(d.values[0].1, Some(Value::String("cool".into())));
        assert_eq!(d.values[1].1, Some(Value::U32(3)));
        assert_eq!(d.values[2].1, Some(Value::F64(-4.5)));
        assert_eq!(d.values[3].1, Some(Value::String("hall".into())));
        // Out of range and unknown names are refused.
        let err = encode(
            &p,
            &command(
                "set",
                &[
                    ("mode", Value::String("dry".into())),
                    ("fan", Value::U32(3)),
                    ("temp_c", Value::F64(1.0)),
                    ("label", Value::String("x".into())),
                ],
            ),
        )
        .unwrap_err();
        assert!(err.contains("set.mode: one of"), "{err}");
        let err = encode(
            &p,
            &command(
                "set",
                &[
                    ("mode", Value::U32(1)),
                    ("fan", Value::U32(16)),
                    ("temp_c", Value::F64(1.0)),
                    ("label", Value::String("x".into())),
                ],
            ),
        )
        .unwrap_err();
        assert!(err.contains("fan: 16 doesn't fit its bits"), "{err}");
        let err = encode(&p, &command("set", &[("mode", Value::U32(1))])).unwrap_err();
        assert!(err.contains("set.fan: missing"), "{err}");
    }

    #[test]
    fn septets_and_delimited() {
        let p = Packet::parse(&json!({
            "framing": {"type": "idle"},
            "commands": [{"name": "target", "fields": [
                {"name": "op", "type": "u1", "const": 132},
                {"name": "channel", "type": "u1"},
                {"name": "target", "type": "u2le", "septets": true}
            ]}]
        }))
        .unwrap();
        let e = encode(
            &p,
            &command(
                "target",
                &[("channel", Value::U32(0)), ("target", Value::U32(6000))],
            ),
        )
        .unwrap();
        assert_eq!(e.bytes, [0x84, 0x00, 0x70, 0x2E]);
        let p = Packet::parse(&json!({
            "framing": {"type": "delimited", "end": "FF FF FF"},
            "commands": [{"name": "page", "format": "page {n}", "fields": [{"name": "n", "type": "uint"}]}]
        }))
        .unwrap();
        let e = encode(&p, &command("page", &[("n", Value::U32(2))])).unwrap();
        assert_eq!(e.bytes, b"page 2\xFF\xFF\xFF");
    }

    #[test]
    fn text_commands() {
        let p = Packet::parse(&json!({
            "framing": {"type": "lines", "delimiter": "\r"},
            "commands": [
                {"name": "power", "format": "ka {set:02X} {on:02}",
                 "fields": [{"name": "set", "type": "uint", "default": 1}, {"name": "on", "type": "bool"}]},
                {"name": "level", "format": "LVL{v:>6.1f}|{name:<5}|{c:c}",
                 "fields": [{"name": "v", "type": "float", "scale": 0.1}, {"name": "name", "type": "str"},
                            {"name": "c", "type": "int"}]}
            ]
        }))
        .unwrap();
        let e = encode(
            &p,
            &command(
                "power",
                &[("set", Value::U32(26)), ("on", Value::Bool(true))],
            ),
        )
        .unwrap();
        assert_eq!(e.bytes, b"ka 1A 01\r");
        let e = encode(&p, &command("power", &[("on", Value::Bool(false))])).unwrap();
        assert_eq!(e.bytes, b"ka 01 00\r");
        let e = encode(
            &p,
            &command(
                "level",
                &[
                    ("v", Value::F64(12.5)),
                    ("name", Value::String("ab".into())),
                    ("c", Value::U32(65)),
                ],
            ),
        )
        .unwrap();
        assert_eq!(e.bytes, b"LVL 125.0|ab   |A\r");
        let err = encode(
            &p,
            &command(
                "level",
                &[
                    ("v", Value::F64(1.0)),
                    ("name", Value::String("a\rb".into())),
                    ("c", Value::U32(65)),
                ],
            ),
        )
        .unwrap_err();
        assert!(err.contains("delimiter"), "{err}");
    }

    #[test]
    fn raw_commands() {
        let p = Packet::parse(&json!({"framing": {"type": "lines", "delimiter": "\r\n"}})).unwrap();
        let text = PluginPayload {
            fields: vec![PayloadField {
                key: "text".into(),
                value: Some(FieldValue {
                    value: Some(Value::String("AT".into())),
                }),
            }],
        };
        assert_eq!(encode(&p, &text).unwrap().bytes, b"AT\r\n");
        assert!(encode(&p, &PluginPayload::default()).is_err());
        let p = Packet::parse(
            &json!({"framing": {"type": "binary", "sync": "02", "size": 4,
            "checksum": {"algorithm": "xor8", "include_sync": false}}}),
        )
        .unwrap();
        let data = PluginPayload {
            fields: vec![PayloadField {
                key: "data".into(),
                value: Some(FieldValue {
                    value: Some(Value::Bytes(vec![0x10, 0x01])),
                }),
            }],
        };
        assert_eq!(encode(&p, &data).unwrap().bytes, [0x02, 0x10, 0x01, 0x11]);
    }
}

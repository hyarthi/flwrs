//! Postgres values in the binary format, both ways, for types known at run
//! time only (`tokio_postgres::types::Type`, with its kind: enum, array,
//! domain, composite).
//!
//! Columns: bool, integers, floats, `numeric` (as exact text), text-like
//! types and enums, `uuid`, `json` / `jsonb` (their text), `bytea`,
//! `timestamp` / `timestamptz` (DATETIME), `date`, `time`, `timetz`,
//! `interval` (ISO 8601 text), `inet` / `cidr`, `macaddr` / `macaddr8`,
//! arrays (ARRAY), composites (OBJECT), domains (as their base type). Any
//! other type is refused when the statement is described, with a hint to
//! cast it (`col::text`).
//!
//! Parameters: the same, except `interval`, network types, composites and
//! multi-dimensional arrays (cast in the SQL: `:x::text::interval`).

use flwrs_plugin::schema::payload::{FieldDefinition, field_type::Enum as FieldType};
use flwrs_types::value::Value;
use pbjson_types::Timestamp;
use std::error::Error;
use tokio_postgres::types::{FromSql, IsNull, Kind, ToSql, Type, to_sql_checked};

type BoxError = Box<dyn Error + Sync + Send>;

/// Seconds from the Unix epoch to Postgres' (2000-01-01).
const PG_EPOCH: i64 = 946_684_800;
/// Days between the two.
const PG_EPOCH_DAYS: i32 = 10_957;

fn simple(t: FieldType) -> FieldDefinition {
    FieldDefinition {
        r#type: t as i32,
        ..Default::default()
    }
}

/// Text-like types whose binary form is their text.
fn texty(ty: &Type) -> bool {
    matches!(
        *ty,
        Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME | Type::UNKNOWN | Type::XML
    ) || matches!(ty.kind(), Kind::Enum(_))
        || ty.name() == "citext"
}

/// The field a column of `ty` gives, or why it can't be read.
pub fn field_of(ty: &Type) -> Result<FieldDefinition, String> {
    use FieldType as F;
    if texty(ty) {
        return Ok(simple(F::String));
    }
    let t = match *ty {
        Type::BOOL => F::Bool,
        Type::INT2 | Type::INT4 => F::I32,
        Type::INT8 => F::I64,
        Type::OID => F::U32,
        Type::FLOAT4 => F::F32,
        Type::FLOAT8 => F::F64,
        Type::BYTEA => F::Bytes,
        Type::TIMESTAMP | Type::TIMESTAMPTZ => F::Datetime,
        Type::NUMERIC
        | Type::CHAR
        | Type::UUID
        | Type::JSON
        | Type::JSONB
        | Type::DATE
        | Type::TIME
        | Type::TIMETZ
        | Type::INTERVAL
        | Type::INET
        | Type::CIDR
        | Type::MACADDR
        | Type::MACADDR8 => F::String,
        _ => {
            return match ty.kind() {
                Kind::Domain(base) => field_of(base),
                Kind::Array(element) => Ok(FieldDefinition {
                    nested_type_definition: Some(Box::new(field_of(element)?)),
                    ..simple(F::Array)
                }),
                Kind::Composite(fields) => Ok(FieldDefinition {
                    object_fields: fields
                        .iter()
                        .map(|f| {
                            field_of(f.type_()).map(|d| FieldDefinition {
                                key: f.name().to_string(),
                                ..d
                            })
                        })
                        .collect::<Result<_, _>>()?,
                    ..simple(F::Object)
                }),
                _ => Err(format!(
                    "type {} isn't supported: cast it (e.g. ::text)",
                    ty.name()
                )),
            };
        }
    };
    Ok(simple(t))
}

/// Whether parameter `:name` of `ty` can be sent, or how to cast it.
pub fn check_param(name: &str, ty: &Type) -> Result<(), String> {
    if texty(ty) {
        return Ok(());
    }
    match *ty {
        Type::BOOL
        | Type::INT2
        | Type::INT4
        | Type::INT8
        | Type::OID
        | Type::FLOAT4
        | Type::FLOAT8
        | Type::NUMERIC
        | Type::CHAR
        | Type::UUID
        | Type::JSON
        | Type::JSONB
        | Type::BYTEA
        | Type::TIMESTAMP
        | Type::TIMESTAMPTZ
        | Type::DATE
        | Type::TIME => Ok(()),
        _ => match ty.kind() {
            Kind::Domain(base) => check_param(name, base),
            Kind::Array(element) if !matches!(element.kind(), Kind::Array(_)) => {
                check_param(name, element)
            }
            _ => Err(format!(
                "type {} can't be sent: cast the parameter (:{name}::text::{})",
                ty.name(),
                ty.name()
            )),
        },
    }
}

/// A column value as it comes: decoded into a [`Value`].
pub struct Column(pub Value);

impl<'a> FromSql<'a> for Column {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, BoxError> {
        decode(ty, raw).map(Column)
    }

    fn from_sql_null(_: &Type) -> Result<Self, BoxError> {
        Ok(Column(Value::Null))
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], BoxError> {
        if self.0.len() < n {
            return Err("a value ended early".into());
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn i16(&mut self) -> Result<i16, BoxError> {
        Ok(i16::from_be_bytes(self.take(2)?.try_into()?))
    }

    fn i32(&mut self) -> Result<i32, BoxError> {
        Ok(i32::from_be_bytes(self.take(4)?.try_into()?))
    }

    fn u32(&mut self) -> Result<u32, BoxError> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into()?))
    }

    fn i64(&mut self) -> Result<i64, BoxError> {
        Ok(i64::from_be_bytes(self.take(8)?.try_into()?))
    }

    fn u8(&mut self) -> Result<u8, BoxError> {
        Ok(self.take(1)?[0])
    }
}

fn text(raw: &[u8]) -> Result<String, BoxError> {
    Ok(std::str::from_utf8(raw)?.to_string())
}

/// A value of `ty` in the binary format.
pub fn decode(ty: &Type, raw: &[u8]) -> Result<Value, BoxError> {
    if texty(ty) {
        return Ok(Value::String(text(raw)?));
    }
    let mut r = Reader(raw);
    Ok(match *ty {
        Type::BOOL => Value::Bool(r.u8()? != 0),
        Type::INT2 => Value::I32(r.i16()?.into()),
        Type::INT4 => Value::I32(r.i32()?),
        Type::INT8 => Value::I64(r.i64()?),
        Type::OID => Value::U32(r.u32()?),
        Type::FLOAT4 => Value::F32(f32::from_be_bytes(r.take(4)?.try_into()?)),
        Type::FLOAT8 => Value::F64(f64::from_be_bytes(r.take(8)?.try_into()?)),
        Type::BYTEA => Value::Bytes(raw.to_vec()),
        Type::CHAR => Value::String(char::from(r.u8()?).to_string()),
        Type::JSON => Value::String(text(raw)?),
        Type::JSONB => {
            if r.u8()? != 1 {
                return Err("jsonb: an unknown version".into());
            }
            Value::String(text(r.0)?)
        }
        Type::UUID => Value::String(uuid_text(r.take(16)?)),
        Type::NUMERIC => Value::String(numeric_text(&mut r)?),
        Type::TIMESTAMP | Type::TIMESTAMPTZ => {
            let micros = r.i64()?;
            if micros == i64::MAX || micros == i64::MIN {
                return Err("an infinite timestamp: cast it (::text)".into());
            }
            let seconds = micros.div_euclid(1_000_000) + PG_EPOCH;
            let nanos = (micros.rem_euclid(1_000_000) * 1000) as i32;
            Value::DateTime(Timestamp { seconds, nanos })
        }
        Type::DATE => Value::String(date_text(r.i32()?)),
        Type::TIME => Value::String(time_text(r.i64()?)),
        Type::TIMETZ => {
            let micros = r.i64()?;
            // Seconds west of UTC.
            let west = r.i32()?;
            Value::String(format!("{}{}", time_text(micros), offset_text(-west)))
        }
        Type::INTERVAL => {
            let micros = r.i64()?;
            let days = r.i32()?;
            let months = r.i32()?;
            Value::String(interval_text(months, days, micros))
        }
        Type::INET | Type::CIDR => Value::String(inet_text(&mut r, *ty == Type::CIDR)?),
        Type::MACADDR | Type::MACADDR8 => Value::String(
            raw.iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join(":"),
        ),
        _ => match ty.kind() {
            Kind::Domain(base) => return decode(base, raw),
            Kind::Array(element) => array(element, &mut r)?,
            Kind::Composite(fields) => {
                let n = r.i32()?;
                if usize::try_from(n).ok() != Some(fields.len()) {
                    return Err("a composite with another number of fields".into());
                }
                let mut out = Vec::with_capacity(fields.len());
                for field in fields {
                    let _oid = r.u32()?;
                    let len = r.i32()?;
                    let value = if len < 0 {
                        Value::Null
                    } else {
                        decode(field.type_(), r.take(len as usize)?)?
                    };
                    out.push((field.name().to_string(), value));
                }
                Value::Object(out)
            }
            _ => return Err(format!("type {} isn't supported", ty.name()).into()),
        },
    })
}

fn array(element: &Type, r: &mut Reader<'_>) -> Result<Value, BoxError> {
    let dims = r.i32()?;
    let _has_nulls = r.i32()?;
    let _oid = r.u32()?;
    if dims == 0 {
        return Ok(Value::Array(vec![]));
    }
    if !(1..=6).contains(&dims) {
        return Err("an array with too many dimensions".into());
    }
    let mut lengths = vec![];
    for _ in 0..dims {
        let len = r.i32()?;
        let _lower = r.i32()?;
        lengths.push(usize::try_from(len)?);
    }
    fn level(element: &Type, r: &mut Reader<'_>, lengths: &[usize]) -> Result<Value, BoxError> {
        let mut out = Vec::with_capacity(lengths[0].min(4096));
        for _ in 0..lengths[0] {
            if lengths.len() > 1 {
                out.push(level(element, r, &lengths[1..])?);
            } else {
                let len = r.i32()?;
                out.push(if len < 0 {
                    Value::Null
                } else {
                    decode(element, r.take(len as usize)?)?
                });
            }
        }
        Ok(Value::Array(out))
    }
    level(element, r, &lengths)
}

fn uuid_text(b: &[u8]) -> String {
    let hex: String = b.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// `numeric`'s binary form (base-10 000 digits) as exact decimal text.
fn numeric_text(r: &mut Reader<'_>) -> Result<String, BoxError> {
    let ndigits = r.i16()?;
    let weight = i32::from(r.i16()?);
    let sign = r.i16()? as u16;
    let dscale = usize::try_from(r.i16()?)?;
    match sign {
        0xC000 => return Ok("NaN".into()),
        0xD000 => return Ok("Infinity".into()),
        0xF000 => return Ok("-Infinity".into()),
        _ => {}
    }
    let digits: Vec<i16> = (0..ndigits).map(|_| r.i16()).collect::<Result<_, _>>()?;
    let mut out = String::new();
    if sign == 0x4000 {
        out.push('-');
    }
    // Integer part: groups 0..=weight.
    if weight < 0 {
        out.push('0');
    } else {
        for i in 0..=weight {
            let d = digits.get(i as usize).copied().unwrap_or(0);
            if i == 0 {
                out.push_str(&d.to_string());
            } else {
                out.push_str(&format!("{d:04}"));
            }
        }
    }
    if dscale > 0 {
        out.push('.');
        let mut frac = String::new();
        let mut i = weight + 1;
        while frac.len() < dscale {
            let d = if i < 0 {
                0
            } else {
                digits.get(i as usize).copied().unwrap_or(0)
            };
            frac.push_str(&format!("{d:04}"));
            i += 1;
        }
        frac.truncate(dscale);
        out.push_str(&frac);
    }
    Ok(out)
}

fn civil(days_since_unix: i64) -> (i64, u32, u32) {
    // Howard Hinnant's days → civil date.
    let z = days_since_unix + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = i64::from((m + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn date_text(days: i32) -> String {
    match days {
        i32::MAX => "infinity".into(),
        i32::MIN => "-infinity".into(),
        _ => {
            let (y, m, d) = civil(i64::from(days) + i64::from(PG_EPOCH_DAYS));
            if y <= 0 {
                format!("{:04}-{m:02}-{d:02} BC", 1 - y)
            } else {
                format!("{y:04}-{m:02}-{d:02}")
            }
        }
    }
}

fn time_text(micros: i64) -> String {
    let (s, us) = (micros / 1_000_000, micros % 1_000_000);
    let mut out = format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60);
    if us != 0 {
        let f = format!("{us:06}");
        out.push('.');
        out.push_str(f.trim_end_matches('0'));
    }
    out
}

fn offset_text(east: i32) -> String {
    let sign = if east < 0 { '-' } else { '+' };
    let a = east.unsigned_abs();
    let mut out = format!("{sign}{:02}:{:02}", a / 3600, a / 60 % 60);
    if !a.is_multiple_of(60) {
        out.push_str(&format!(":{:02}", a % 60));
    }
    out
}

/// ISO 8601 (`P1Y2M3DT4H5M6.5S`); each part keeps its own sign, as
/// Postgres' `iso_8601` style does.
fn interval_text(months: i32, days: i32, micros: i64) -> String {
    let mut out = String::from("P");
    let (y, mo) = (months / 12, months % 12);
    for (n, unit) in [(y, 'Y'), (mo, 'M'), (days, 'D')] {
        if n != 0 {
            out.push_str(&format!("{n}{unit}"));
        }
    }
    if micros != 0 {
        out.push('T');
        let (h, rest) = (micros / 3_600_000_000, micros % 3_600_000_000);
        let (m, rest) = (rest / 60_000_000, rest % 60_000_000);
        if h != 0 {
            out.push_str(&format!("{h}H"));
        }
        if m != 0 {
            out.push_str(&format!("{m}M"));
        }
        if rest != 0 {
            let (s, us) = (rest / 1_000_000, rest % 1_000_000);
            if us == 0 {
                out.push_str(&format!("{s}S"));
            } else {
                let sign = if rest < 0 && s == 0 { "-" } else { "" };
                let f = format!("{:06}", us.abs());
                out.push_str(&format!("{sign}{s}.{}S", f.trim_end_matches('0')));
            }
        }
    }
    if out == "P" {
        out.push_str("0D");
    }
    out
}

fn inet_text(r: &mut Reader<'_>, cidr: bool) -> Result<String, BoxError> {
    let family = r.u8()?;
    let bits = r.u8()?;
    let _is_cidr = r.u8()?;
    let n = usize::from(r.u8()?);
    let addr = r.take(n)?;
    let (ip, max): (std::net::IpAddr, u8) = match (family, n) {
        (2, 4) => (<[u8; 4]>::try_from(addr)?.into(), 32),
        (3, 16) => (<[u8; 16]>::try_from(addr)?.into(), 128),
        _ => return Err("an unknown address family".into()),
    };
    Ok(if cidr || bits != max {
        format!("{ip}/{bits}")
    } else {
        ip.to_string()
    })
}

/// A parameter: a [`Value`] sent as the type the statement expects.
#[derive(Debug)]
pub struct Param(pub Value);

impl ToSql for Param {
    fn to_sql(&self, ty: &Type, out: &mut bytes::BytesMut) -> Result<IsNull, BoxError> {
        if self.0 == Value::Null {
            return Ok(IsNull::Yes);
        }
        encode(&self.0, ty, out)?;
        Ok(IsNull::No)
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    to_sql_checked!();
}

fn integer(value: &Value) -> Result<i64, BoxError> {
    Ok(match value {
        Value::I32(n) => (*n).into(),
        Value::I64(n) => *n,
        Value::U32(n) => (*n).into(),
        Value::U64(n) => i64::try_from(*n)?,
        Value::F32(f) if f.fract() == 0.0 => *f as i64,
        Value::F64(f) if f.fract() == 0.0 && f.abs() < 9.2e18 => *f as i64,
        Value::Bool(b) => i64::from(*b),
        Value::String(s) => s.trim().parse()?,
        other => return Err(format!("a {} isn't an integer", other.type_name()).into()),
    })
}

fn float(value: &Value) -> Result<f64, BoxError> {
    Ok(match value {
        Value::F32(f) => (*f).into(),
        Value::F64(f) => *f,
        Value::I32(n) => (*n).into(),
        Value::I64(n) => *n as f64,
        Value::U32(n) => (*n).into(),
        Value::U64(n) => *n as f64,
        Value::String(s) => s.trim().parse()?,
        other => return Err(format!("a {} isn't a number", other.type_name()).into()),
    })
}

/// A value as text: strings as they are, scalars written out, the rest as
/// JSON.
pub fn as_text(value: &Value) -> Result<String, BoxError> {
    Ok(match value {
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::I32(n) => n.to_string(),
        Value::I64(n) => n.to_string(),
        Value::U32(n) => n.to_string(),
        Value::U64(n) => n.to_string(),
        Value::F32(f) => f.to_string(),
        Value::F64(f) => f.to_string(),
        Value::Bytes(b) => String::from_utf8(b.clone())?,
        other => flwrs_types::json::encode(other).map_err(|e| -> BoxError { e.into() })?,
    })
}

/// A value as JSON text: a string is taken as JSON text already (it must
/// parse), anything else encoded.
fn as_json(value: &Value) -> Result<String, BoxError> {
    match value {
        Value::String(s) => {
            serde_json::from_str::<serde_json::Value>(s)
                .map_err(|e| format!("not JSON text: {e}"))?;
            Ok(s.clone())
        }
        other => Ok(flwrs_types::json::encode(other).map_err(|e| -> BoxError { e.into() })?),
    }
}

/// Microseconds since Postgres' epoch.
fn timestamp_micros(value: &Value) -> Result<i64, BoxError> {
    let (seconds, nanos) = match value {
        Value::DateTime(t) => (t.seconds, t.nanos),
        Value::String(s) => {
            let t: jiff::Timestamp = s
                .trim()
                .parse()
                .map_err(|e| format!("{s:?}: not an RFC 3339 time: {e}"))?;
            (t.as_second(), t.subsec_nanosecond())
        }
        other => return Err(format!("a {} isn't a time", other.type_name()).into()),
    };
    Ok((seconds - PG_EPOCH) * 1_000_000 + i64::from(nanos) / 1000)
}

fn date_days(value: &Value) -> Result<i32, BoxError> {
    let days = match value {
        Value::DateTime(t) => t.seconds.div_euclid(86_400),
        Value::String(s) => {
            let d: jiff::civil::Date = s
                .trim()
                .parse()
                .map_err(|e| format!("{s:?}: not a date (YYYY-MM-DD): {e}"))?;
            days_from_civil(d.year().into(), d.month() as u32, d.day() as u32)
        }
        other => return Err(format!("a {} isn't a date", other.type_name()).into()),
    };
    Ok(i32::try_from(days - i64::from(PG_EPOCH_DAYS))?)
}

fn time_micros(value: &Value) -> Result<i64, BoxError> {
    match value {
        Value::String(s) => {
            let t: jiff::civil::Time = s
                .trim()
                .parse()
                .map_err(|e| format!("{s:?}: not a time of day (HH:MM:SS): {e}"))?;
            Ok(i64::from(t.hour()) * 3_600_000_000
                + i64::from(t.minute()) * 60_000_000
                + i64::from(t.second()) * 1_000_000
                + i64::from(t.subsec_nanosecond()) / 1000)
        }
        other => Err(format!("a {} isn't a time of day", other.type_name()).into()),
    }
}

fn uuid_bytes(value: &Value) -> Result<[u8; 16], BoxError> {
    match value {
        Value::Bytes(b) => Ok(b.as_slice().try_into()?),
        Value::String(s) => {
            let hex: String = s
                .trim()
                .trim_start_matches('{')
                .trim_end_matches('}')
                .chars()
                .filter(|c| *c != '-')
                .collect();
            if hex.len() != 32 {
                return Err(format!("{s:?}: not a UUID").into());
            }
            let mut out = [0u8; 16];
            for (i, b) in out.iter_mut().enumerate() {
                *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)
                    .map_err(|_| format!("{s:?}: not a UUID"))?;
            }
            Ok(out)
        }
        other => Err(format!("a {} isn't a UUID", other.type_name()).into()),
    }
}

/// Exact decimal text → `numeric`'s binary form.
fn numeric_bytes(text: &str, out: &mut bytes::BytesMut) -> Result<(), BoxError> {
    use bytes::BufMut;
    let s = text.trim();
    let special = match s.to_ascii_lowercase().as_str() {
        "nan" => Some(0xC000u16),
        "infinity" | "+infinity" | "inf" => Some(0xD000),
        "-infinity" | "-inf" => Some(0xF000),
        _ => None,
    };
    if let Some(sign) = special {
        out.put_i16(0);
        out.put_i16(0);
        out.put_u16(sign);
        out.put_i16(0);
        return Ok(());
    }
    let bad = || -> BoxError { format!("{text:?}: not a number").into() };
    let (negative, s) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let (mantissa, exponent) = match s.find(['e', 'E']) {
        Some(i) => (&s[..i], s[i + 1..].parse::<i32>().map_err(|_| bad())?),
        None => (s, 0),
    };
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if (int.is_empty() && frac.is_empty())
        || !int.bytes().chain(frac.bytes()).all(|b| b.is_ascii_digit())
    {
        return Err(bad());
    }
    // All digits, and where the decimal point is after the exponent.
    let digits: Vec<u8> = int.bytes().chain(frac.bytes()).map(|b| b - b'0').collect();
    let point = i64::try_from(int.len())? + i64::from(exponent);
    let dscale = (i64::try_from(digits.len())? - point).max(0);
    if dscale > 16_383 || point.abs() > 131_072 {
        return Err(bad());
    }
    // Pad left so the point falls on a group boundary.
    let pad = (4 - point.rem_euclid(4)) % 4;
    let mut padded = vec![0u8; pad as usize];
    padded.extend(&digits);
    let point = point + pad;
    while !padded.len().is_multiple_of(4) || (padded.len() as i64) < point {
        padded.push(0);
    }
    let mut groups: Vec<i16> = padded
        .chunks(4)
        .map(|c| c.iter().fold(0i16, |a, d| a * 10 + i16::from(*d)))
        .collect();
    let mut weight = point / 4 - 1;
    while groups.first() == Some(&0) {
        groups.remove(0);
        weight -= 1;
    }
    while groups.last() == Some(&0) {
        groups.pop();
    }
    if groups.is_empty() {
        weight = 0;
    }
    out.put_i16(i16::try_from(groups.len())?);
    out.put_i16(i16::try_from(weight)?);
    out.put_u16(if negative && !groups.is_empty() {
        0x4000
    } else {
        0
    });
    out.put_i16(i16::try_from(dscale)?);
    for g in groups {
        out.put_i16(g);
    }
    Ok(())
}

/// `value` in `ty`'s binary form.
pub fn encode(value: &Value, ty: &Type, out: &mut bytes::BytesMut) -> Result<(), BoxError> {
    use bytes::BufMut;
    if texty(ty) {
        out.put_slice(as_text(value)?.as_bytes());
        return Ok(());
    }
    match *ty {
        Type::BOOL => out.put_u8(match value {
            Value::Bool(b) => u8::from(*b),
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "t" | "yes" | "on" | "1" => 1,
                "false" | "f" | "no" | "off" | "0" => 0,
                _ => return Err(format!("{s:?}: not a boolean").into()),
            },
            other => u8::from(integer(other)? != 0),
        }),
        Type::INT2 => out.put_i16(i16::try_from(integer(value)?)?),
        Type::INT4 => out.put_i32(i32::try_from(integer(value)?)?),
        Type::INT8 => out.put_i64(integer(value)?),
        Type::OID => out.put_u32(u32::try_from(integer(value)?)?),
        Type::FLOAT4 => out.put_f32(float(value)? as f32),
        Type::FLOAT8 => out.put_f64(float(value)?),
        Type::NUMERIC => numeric_bytes(&as_text(value)?, out)?,
        Type::CHAR => {
            let t = as_text(value)?;
            if t.len() != 1 {
                return Err(format!("{t:?}: \"char\" takes one byte").into());
            }
            out.put_u8(t.as_bytes()[0]);
        }
        Type::UUID => out.put_slice(&uuid_bytes(value)?),
        Type::JSON => out.put_slice(as_json(value)?.as_bytes()),
        Type::JSONB => {
            out.put_u8(1);
            out.put_slice(as_json(value)?.as_bytes());
        }
        Type::BYTEA => match value {
            Value::Bytes(b) => out.put_slice(b),
            Value::String(s) => out.put_slice(s.as_bytes()),
            other => return Err(format!("a {} isn't bytes", other.type_name()).into()),
        },
        Type::TIMESTAMP | Type::TIMESTAMPTZ => out.put_i64(timestamp_micros(value)?),
        Type::DATE => out.put_i32(date_days(value)?),
        Type::TIME => out.put_i64(time_micros(value)?),
        _ => match ty.kind() {
            Kind::Domain(base) => encode(value, base, out)?,
            Kind::Array(element) => {
                let items: Vec<Value> = match value {
                    Value::Array(items) => items.clone(),
                    Value::Packed(p) => p.to_values(),
                    other => {
                        return Err(format!("a {} isn't an array", other.type_name()).into());
                    }
                };
                let has_nulls = items.contains(&Value::Null);
                out.put_i32(i32::from(!items.is_empty()));
                out.put_i32(i32::from(has_nulls));
                out.put_u32(element.oid());
                if !items.is_empty() {
                    out.put_i32(i32::try_from(items.len())?);
                    out.put_i32(1);
                }
                for item in &items {
                    if *item == Value::Null {
                        out.put_i32(-1);
                        continue;
                    }
                    let at = out.len();
                    out.put_i32(0);
                    encode(item, element, out)?;
                    let len = i32::try_from(out.len() - at - 4)?;
                    out[at..at + 4].copy_from_slice(&len.to_be_bytes());
                }
            }
            _ => return Err(format!("type {} can't be sent", ty.name()).into()),
        },
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numeric(text: &str) -> String {
        let mut b = bytes::BytesMut::new();
        numeric_bytes(text, &mut b).unwrap();
        numeric_text(&mut Reader(&b)).unwrap()
    }

    #[test]
    fn numerics_round_trip() {
        for (input, expected) in [
            ("0", "0"),
            ("1", "1"),
            ("-1", "-1"),
            ("12345.6789", "12345.6789"),
            ("0.0001", "0.0001"),
            ("0.00012", "0.00012"),
            ("10000", "10000"),
            ("100000000.5", "100000000.5"),
            ("1.50", "1.50"),
            ("1e3", "1000"),
            ("1.5e-3", "0.0015"),
            ("-0.0", "0.0"),
            ("NaN", "NaN"),
            (
                "123456789012345678901234567890.123456789",
                "123456789012345678901234567890.123456789",
            ),
        ] {
            assert_eq!(numeric(input), expected, "{input}");
        }
        let mut b = bytes::BytesMut::new();
        assert!(numeric_bytes("1.2.3", &mut b).is_err());
        assert!(numeric_bytes("abc", &mut b).is_err());
    }

    #[test]
    fn dates_and_times() {
        assert_eq!(date_text(0), "2000-01-01");
        assert_eq!(date_text(-1), "1999-12-31");
        assert_eq!(date_text(9131), "2024-12-31");
        assert_eq!(
            date_days(&Value::String("2024-12-31".into())).unwrap(),
            9131
        );
        assert_eq!(time_text(3_723_500_000), "01:02:03.5");
        assert_eq!(
            time_micros(&Value::String("01:02:03.5".into())).unwrap(),
            3_723_500_000
        );
        assert_eq!(offset_text(-5 * 3600), "-05:00");
        assert_eq!(
            interval_text(14, 3, 4 * 3_600_000_000 + 500_000),
            "P1Y2M3DT4H0.5S"
        );
        assert_eq!(interval_text(0, 0, 0), "P0D");
        assert_eq!(interval_text(0, -1, -90_000_000), "P-1DT-1M-30S");
        assert_eq!(
            timestamp_micros(&Value::String("2000-01-01T00:00:01Z".into())).unwrap(),
            1_000_000
        );
    }

    #[test]
    fn uuids() {
        let text = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";
        let b = uuid_bytes(&Value::String(text.to_uppercase())).unwrap();
        assert_eq!(uuid_text(&b), text);
        assert!(uuid_bytes(&Value::String("x".into())).is_err());
    }
}

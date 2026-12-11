//! Apache Avro (feature `avro`): object container files, bare datums, the
//! single-object encoding, and the Confluent wire format through a schema
//! registry. Values follow the schema: records as objects, maps as maps,
//! enums as their symbols, unions as their value, `[null, T]` as a nullable
//! T; dates and timestamps as DATETIME (local timestamps taken as UTC),
//! decimals as F64 (as text beyond 15 digits), times of day and UUIDs as
//! text, durations as `{months, days, millis}`.

use super::{AvroOptions, Failure};
use crate::registry::Registry;
use flwrs_plugin::schema::payload::FieldDefinition;
use flwrs_types::value::Value;
use std::sync::Arc;

#[cfg(feature = "avro")]
mod imp {
    use super::*;
    use crate::formats::{AvroCompression, AvroFraming};
    use crate::registry::{Fetched, SchemaType};
    use apache_avro::schema::{InnerDecimalSchema, RecordSchema};
    use apache_avro::types::Value as AValue;
    use apache_avro::{Codec, DeflateSettings, Schema, ZstandardSettings};
    use flwrs_plugin::schema::payload::field_type::Enum as FieldType;
    use parking_lot::Mutex;
    use pbjson_types::Timestamp;
    use std::collections::{BTreeMap, HashMap};
    use std::io::Cursor;
    use std::sync::LazyLock;

    /// A parsed schema with the schemas it references.
    pub struct Parsed {
        schema: Schema,
        references: Vec<Schema>,
        /// Named types by full name (for `Ref`s), owned.
        names: HashMap<String, Schema>,
    }

    impl Parsed {
        fn new(schema: Schema, references: Vec<Schema>) -> Parsed {
            let mut names = HashMap::new();
            for s in references.iter().chain([&schema]) {
                collect(s, &mut names);
            }
            Parsed {
                schema,
                references,
                names,
            }
        }

        fn parse(text: &str, references: &[String]) -> Result<Parsed, String> {
            if references.is_empty() {
                let schema = Schema::parse_str(text).map_err(|e| format!("Avro schema: {e}"))?;
                return Ok(Parsed::new(schema, vec![]));
            }
            let (schema, references) = Schema::parse_str_with_list(text, references)
                .map_err(|e| format!("Avro schema: {e}"))?;
            Ok(Parsed::new(schema, references))
        }

        /// The main schema and its references, for resolving names.
        fn all(&self) -> Vec<&Schema> {
            [&self.schema].into_iter().chain(&self.references).collect()
        }

        fn fingerprint(&self) -> [u8; 8] {
            rabin(self.schema.canonical_form().as_bytes())
        }
    }

    fn collect(s: &Schema, out: &mut HashMap<String, Schema>) {
        match s {
            Schema::Record(r) => {
                if out.insert(r.name.fullname(None), s.clone()).is_none() {
                    for f in &r.fields {
                        collect(&f.schema, out);
                    }
                }
            }
            Schema::Enum(e) => {
                out.insert(e.name.fullname(None), s.clone());
            }
            Schema::Fixed(f) | Schema::Duration(f) => {
                out.insert(f.name.fullname(None), s.clone());
            }
            Schema::Decimal(d) => {
                if let InnerDecimalSchema::Fixed(f) = &d.inner {
                    out.insert(f.name.fullname(None), s.clone());
                }
            }
            Schema::Array(a) => collect(&a.items, out),
            Schema::Map(m) => collect(&m.types, out),
            Schema::Union(u) => u.variants().iter().for_each(|v| collect(v, out)),
            _ => {}
        }
    }

    /// The schema a `Ref` names, or the schema itself.
    fn deref<'a>(s: &'a Schema, names: &'a HashMap<String, Schema>) -> Result<&'a Schema, String> {
        match s {
            Schema::Ref { name } => names
                .get(&name.fullname(None))
                .ok_or_else(|| format!("the schema names an unknown type {}", name.fullname(None))),
            other => Ok(other),
        }
    }

    /// The Avro fingerprint (CRC-64-AVRO, "Rabin") of a schema's canonical
    /// form, little-endian, as the single-object encoding carries it.
    pub(super) fn rabin(data: &[u8]) -> [u8; 8] {
        const EMPTY: u64 = 0xc15d_213a_a4d7_a795;
        static TABLE: LazyLock<[u64; 256]> = LazyLock::new(|| {
            let mut table = [0u64; 256];
            for (i, slot) in table.iter_mut().enumerate() {
                let mut fp = i as u64;
                for _ in 0..8 {
                    fp = (fp >> 1) ^ (EMPTY & 0u64.wrapping_sub(fp & 1));
                }
                *slot = fp;
            }
            table
        });
        let mut fp = EMPTY;
        for b in data {
            fp = (fp >> 8) ^ TABLE[((fp ^ u64::from(*b)) & 0xff) as usize];
        }
        fp.to_le_bytes()
    }

    const SINGLE_OBJECT: [u8; 2] = [0xC3, 0x01];

    /// A node's Avro codec.
    pub struct Avro {
        options: AvroOptions,
        schema: Option<Parsed>,
        registry: Option<Arc<Registry>>,
        /// Writer schemas by registry id.
        by_id: Mutex<HashMap<u32, Arc<Parsed>>>,
        /// Encoding through the registry: the id and the schema written.
        writing: Mutex<Option<(u32, Arc<Parsed>)>>,
    }

    impl Avro {
        pub fn new(options: &AvroOptions, registry: Option<Arc<Registry>>) -> Result<Avro, String> {
            let schema = match &options.schema {
                None => None,
                // The schema's text, or a primitive type's name (`"long"`).
                Some(serde_json::Value::String(text)) => {
                    Some(Parsed::parse(text, &[]).or_else(|e| {
                        Parsed::parse(&serde_json::json!(text).to_string(), &[]).map_err(|_| e)
                    })?)
                }
                Some(json) => Some(Parsed::parse(&json.to_string(), &[])?),
            };
            match options.framing {
                AvroFraming::Datum | AvroFraming::SingleObject if schema.is_none() => {
                    return Err(format!(
                        "avro.schema: the {} framing needs the schema",
                        options.framing.name()
                    ));
                }
                AvroFraming::Confluent if registry.is_none() => {
                    return Err("avro.framing confluent needs a registry".into());
                }
                _ => {}
            }
            Ok(Avro {
                options: options.clone(),
                schema,
                registry,
                by_id: Mutex::new(HashMap::new()),
                writing: Mutex::new(None),
            })
        }

        pub fn decode_all(&self, input: &[u8]) -> Result<Vec<Value>, Failure> {
            match self.options.framing {
                AvroFraming::Container => self.container(input),
                AvroFraming::Datum => {
                    let parsed = self.schema.as_ref().expect("checked at new");
                    Ok(vec![datum(parsed, None, input)?])
                }
                AvroFraming::SingleObject => {
                    let parsed = self.schema.as_ref().expect("checked at new");
                    let (header, body) = input
                        .split_at_checked(10)
                        .filter(|(h, _)| h[..2] == SINGLE_OBJECT)
                        .ok_or("not an Avro single-object message (no C3 01 header)")?;
                    if header[2..] != parsed.fingerprint() {
                        return Err(format!(
                            "written with another schema (fingerprint {}), not this node's",
                            hex(&header[2..])
                        )
                        .into());
                    }
                    Ok(vec![datum(parsed, None, body)?])
                }
                AvroFraming::Confluent => {
                    let (id, body) = confluent_header(input)?;
                    let writer = self.writer_schema(id)?;
                    Ok(vec![datum(&writer, self.schema.as_ref(), body)?])
                }
            }
        }

        fn container(&self, input: &[u8]) -> Result<Vec<Value>, Failure> {
            self.read_container(Box::new(Cursor::new(input.to_vec())))?
                .collect()
        }

        /// A container file's records one at a time, block by block, as the
        /// node's schema has them (resolved from the writer's), else as
        /// written.
        pub fn read_container(
            &self,
            input: Box<dyn std::io::Read + Send>,
        ) -> Result<Box<dyn Iterator<Item = Result<Value, Failure>> + Send>, Failure> {
            let reader = apache_avro::Reader::builder(input)
                .build()
                .map_err(|e| format!("not an Avro container file: {e}"))?;
            let writer = Parsed::new(reader.writer_schema().clone(), vec![]);
            let target = self
                .schema
                .as_ref()
                .map(|p| Parsed::new(p.schema.clone(), p.references.clone()));
            Ok(Box::new(reader.map(move |value| {
                let value = value.map_err(|e| format!("Avro: {e}"))?;
                match &target {
                    Some(p) => {
                        let resolved = value
                            .resolve_schemata(&p.schema, p.all())
                            .map_err(|e| format!("Avro: {e}"))?;
                        Ok(to_value(&resolved, &p.schema, &p.names)?)
                    }
                    None => Ok(to_value(&value, &writer.schema, &writer.names)?),
                }
            })))
        }

        /// A registry schema by id, parsed once.
        fn writer_schema(&self, id: u32) -> Result<Arc<Parsed>, Failure> {
            if let Some(p) = self.by_id.lock().get(&id) {
                return Ok(p.clone());
            }
            let registry = self.registry.as_ref().expect("checked at new");
            let fetched = registry.by_id(id)?;
            let parsed = Arc::new(parsed_of(&fetched)?);
            let mut cache = self.by_id.lock();
            if cache.len() >= 1000 {
                cache.clear();
            }
            cache.insert(id, parsed.clone());
            Ok(parsed)
        }

        pub fn encode(&self, value: &Value) -> Result<Vec<u8>, Failure> {
            match self.options.framing {
                AvroFraming::Container => {
                    let parsed = self
                        .schema
                        .as_ref()
                        .ok_or("avro.schema: writing a container file needs the schema")?;
                    let codec = match self.options.compression {
                        AvroCompression::Null => Codec::Null,
                        AvroCompression::Deflate => Codec::Deflate(DeflateSettings::default()),
                        AvroCompression::Snappy => Codec::Snappy,
                        AvroCompression::Zstandard => {
                            Codec::Zstandard(ZstandardSettings::default())
                        }
                    };
                    let items: Vec<&Value> = match value {
                        Value::Array(items)
                            if !matches!(
                                deref(&parsed.schema, &parsed.names)?,
                                Schema::Array(_)
                            ) =>
                        {
                            items.iter().collect()
                        }
                        other => vec![other],
                    };
                    let mut writer = apache_avro::Writer::builder()
                        .schema(&parsed.schema)
                        .schemata(parsed.all())
                        .writer(Vec::new())
                        .codec(codec)
                        .build()
                        .map_err(|e| e.to_string())?;
                    for item in items {
                        let datum = from_value(item, &parsed.schema, &parsed.names, "")?;
                        writer
                            .append_value(datum)
                            .map_err(|e| format!("Avro: {e}"))?;
                    }
                    Ok(writer.into_inner().map_err(|e| e.to_string())?)
                }
                AvroFraming::Datum => {
                    let parsed = self.schema.as_ref().expect("checked at new");
                    Ok(write_datum(parsed, value)?)
                }
                AvroFraming::SingleObject => {
                    let parsed = self.schema.as_ref().expect("checked at new");
                    let mut out = SINGLE_OBJECT.to_vec();
                    out.extend(parsed.fingerprint());
                    out.extend(write_datum(parsed, value)?);
                    Ok(out)
                }
                AvroFraming::Confluent => {
                    let (id, parsed) = self.writing()?;
                    let mut out = vec![0];
                    out.extend(id.to_be_bytes());
                    out.extend(write_datum(&parsed, value)?);
                    Ok(out)
                }
            }
        }

        /// The schema written through the registry and its id: the node's
        /// schema looked up (or registered) under the subject, else the
        /// subject's version.
        fn writing(&self) -> Result<(u32, Arc<Parsed>), Failure> {
            if let Some(w) = self.writing.lock().as_ref() {
                return Ok(w.clone());
            }
            let registry = self.registry.as_ref().expect("checked at new");
            let found = match &self.schema {
                Some(parsed) => {
                    let text = parsed.schema.canonical_form();
                    let id = registry.writer_id(&text, SchemaType::Avro)?;
                    (
                        id,
                        Arc::new(Parsed::new(
                            parsed.schema.clone(),
                            parsed.references.clone(),
                        )),
                    )
                }
                None => {
                    let fetched = registry.subject_version()?;
                    (fetched.id, Arc::new(parsed_of(&fetched)?))
                }
            };
            *self.writing.lock() = Some(found.clone());
            Ok(found)
        }

        /// The record's fields, from the node's schema or the registry
        /// subject's (configurators).
        pub fn record_fields(&self) -> Option<Result<Vec<FieldDefinition>, Failure>> {
            if let Some(parsed) = &self.schema {
                return Some(fields_of(parsed).map_err(Failure::from));
            }
            let registry = self.registry.as_ref()?;
            registry.subject()?;
            Some(
                registry
                    .subject_version()
                    .and_then(|f| Ok(fields_of(&parsed_of(&f)?)?)),
            )
        }
    }

    fn parsed_of(fetched: &Fetched) -> Result<Parsed, Failure> {
        if fetched.schema_type != SchemaType::Avro {
            return Err(format!(
                "registry schema {} is {}, not Avro",
                fetched.id,
                fetched.schema_type.name()
            )
            .into());
        }
        let references: Vec<String> = fetched.references.iter().map(|(_, t)| t.clone()).collect();
        Ok(Parsed::parse(&fetched.text, &references)
            .map_err(|e| format!("registry schema {}: {e}", fetched.id))?)
    }

    fn confluent_header(input: &[u8]) -> Result<(u32, &[u8]), String> {
        match input {
            [0, a, b, c, d, rest @ ..] => Ok((u32::from_be_bytes([*a, *b, *c, *d]), rest)),
            _ => Err("not a schema registry message (no magic byte 0 and schema id)".into()),
        }
    }

    pub(super) fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// One datum, written with `writer`, read as `reader` (schema
    /// resolution: defaults, promotions) when given.
    fn datum(writer: &Parsed, reader: Option<&Parsed>, input: &[u8]) -> Result<Value, String> {
        let mut cursor = Cursor::new(input);
        let builder = apache_avro::reader::datum::GenericDatumReader::builder(&writer.schema)
            .writer_schemata(writer.all())
            .map_err(|e| e.to_string())?;
        let value = match reader {
            Some(r) => builder
                .reader_schema(&r.schema)
                .reader_schemata(r.all())
                .map_err(|e| e.to_string())?
                .build(),
            None => builder.build(),
        }
        .map_err(|e| e.to_string())?
        .read_value(&mut cursor)
        .map_err(|e| format!("Avro: {e}"))?;
        let left = input.len() - cursor.position() as usize;
        if left > 0 {
            return Err(format!("{left} bytes after the Avro datum"));
        }
        let shown = reader.unwrap_or(writer);
        to_value(&value, &shown.schema, &shown.names)
    }

    fn write_datum(parsed: &Parsed, value: &Value) -> Result<Vec<u8>, String> {
        let datum = from_value(value, &parsed.schema, &parsed.names, "")?;
        apache_avro::writer::datum::GenericDatumWriter::builder(&parsed.schema)
            .schemata(parsed.all())
            .map_err(|e| e.to_string())?
            .build()
            .map_err(|e| e.to_string())?
            .write_value_to_vec(datum)
            .map_err(|e| format!("Avro: {e}"))
    }

    fn datetime(seconds: i64, nanos: i64) -> Value {
        Value::DateTime(Timestamp {
            seconds: seconds + nanos.div_euclid(1_000_000_000),
            nanos: nanos.rem_euclid(1_000_000_000) as i32,
        })
    }

    fn time_text(micros: i64, digits: usize) -> String {
        let (s, frac) = (micros.div_euclid(1_000_000), micros.rem_euclid(1_000_000));
        let frac = format!("{frac:06}");
        format!(
            "{:02}:{:02}:{:02}.{}",
            s / 3600,
            s / 60 % 60,
            s % 60,
            &frac[..digits]
        )
    }

    fn parse_time(text: &str) -> Option<i64> {
        let (hms, frac) = text.split_once('.').unwrap_or((text, ""));
        let mut parts = hms.split(':').map(|p| p.parse::<i64>().ok());
        let (h, m, s) = (
            parts.next()??,
            parts.next()??,
            parts.next().unwrap_or(Some(0))?,
        );
        if parts.next().is_some()
            || !(0..24).contains(&h)
            || !(0..60).contains(&m)
            || !(0..61).contains(&s)
        {
            return None;
        }
        if frac.len() > 6 || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let micros = format!("{frac:0<6}").parse::<i64>().ok()?;
        Some(((h * 60 + m) * 60 + s) * 1_000_000 + micros)
    }

    /// A decimal's unscaled value from its two's-complement bytes.
    fn unscaled(bytes: &[u8]) -> Result<i128, String> {
        if bytes.len() > 16 {
            return Err("a decimal of more than 38 digits".into());
        }
        let fill = if bytes.first().is_some_and(|b| b & 0x80 != 0) {
            0xFF
        } else {
            0
        };
        let mut buf = [fill; 16];
        buf[16 - bytes.len()..].copy_from_slice(bytes);
        Ok(i128::from_be_bytes(buf))
    }

    fn decimal_text(n: i128, scale: usize) -> String {
        let digits = n.unsigned_abs().to_string();
        let digits = format!("{digits:0>width$}", width = scale + 1);
        let (int, frac) = digits.split_at(digits.len() - scale);
        let sign = if n < 0 { "-" } else { "" };
        if scale == 0 {
            format!("{sign}{int}")
        } else {
            format!("{sign}{int}.{frac}")
        }
    }

    /// A decimal's unscaled value from a number or its text.
    fn scaled(v: &Value, scale: u32) -> Option<i128> {
        let pow = 10i128.checked_pow(scale)?;
        match v {
            Value::I32(n) => i128::from(*n).checked_mul(pow),
            Value::I64(n) => i128::from(*n).checked_mul(pow),
            Value::U32(n) => i128::from(*n).checked_mul(pow),
            Value::U64(n) => i128::from(*n).checked_mul(pow),
            Value::F32(_) | Value::F64(_) | Value::String(_) => {
                let text = match v {
                    Value::String(s) => s.trim().to_string(),
                    Value::F32(f) => f.to_string(),
                    Value::F64(f) => f.to_string(),
                    _ => unreachable!(),
                };
                let (neg, text) = match text.strip_prefix('-') {
                    Some(t) => (true, t.to_string()),
                    None => (false, text.trim_start_matches('+').to_string()),
                };
                let (int, frac) = text.split_once('.').unwrap_or((&text, ""));
                if int.is_empty() && frac.is_empty()
                    || !int.bytes().chain(frac.bytes()).all(|b| b.is_ascii_digit())
                    || frac.len() > scale as usize
                {
                    return None;
                }
                let digits = format!("{int}{frac:0<width$}", width = scale as usize);
                let n = digits.trim_start_matches('0').parse::<i128>().unwrap_or(0);
                Some(if neg { -n } else { n })
            }
            _ => None,
        }
    }

    fn twos_complement(n: i128, size: Option<usize>) -> Vec<u8> {
        let bytes = n.to_be_bytes();
        let fill = if n < 0 { 0xFF } else { 0 };
        // The shortest form that keeps the sign.
        let mut start = 0;
        while start < 15 && bytes[start] == fill && (bytes[start + 1] & 0x80 != 0) == (n < 0) {
            start += 1;
        }
        let mut out = bytes[start..].to_vec();
        if let Some(size) = size
            && out.len() < size
        {
            let mut padded = vec![fill; size - out.len()];
            padded.extend(out);
            out = padded;
        }
        out
    }

    /// An Avro value as a flwrs value, guided by its schema.
    fn to_value(v: &AValue, s: &Schema, names: &HashMap<String, Schema>) -> Result<Value, String> {
        let s = deref(s, names)?;
        Ok(match (v, s) {
            (AValue::Union(i, inner), Schema::Union(u)) => {
                let variant = u
                    .variants()
                    .get(*i as usize)
                    .ok_or("a union index out of range")?;
                to_value(inner, variant, names)?
            }
            (AValue::Union(_, inner), _) => to_value(inner, s, names)?,
            (AValue::Null, _) => Value::Null,
            (AValue::Boolean(b), _) => Value::Bool(*b),
            (AValue::Int(n), _) => Value::I32(*n),
            (AValue::Long(n), _) => Value::I64(*n),
            (AValue::Float(n), _) => Value::F32(*n),
            (AValue::Double(n), _) => Value::F64(*n),
            (AValue::Bytes(b), _) | (AValue::Fixed(_, b), _) => Value::Bytes(b.clone()),
            (AValue::String(t), _) => Value::String(t.clone()),
            (AValue::Enum(_, symbol), _) => Value::String(symbol.clone()),
            (AValue::Array(items), Schema::Array(a)) => Value::Array(
                items
                    .iter()
                    .map(|i| to_value(i, &a.items, names))
                    .collect::<Result<_, _>>()?,
            ),
            (AValue::Map(m), Schema::Map(ms)) => Value::Map(
                m.iter()
                    .map(|(k, v)| Ok((k.clone(), to_value(v, &ms.types, names)?)))
                    .collect::<Result<BTreeMap<_, _>, String>>()?,
            ),
            (AValue::Record(fields), Schema::Record(r)) => Value::Object(
                fields
                    .iter()
                    .map(|(k, v)| {
                        let field = r.lookup.get(k).map(|i| &r.fields[*i].schema);
                        let value = match field {
                            Some(fs) => to_value(v, fs, names)?,
                            None => return Err(format!("a field {k} its record schema lacks")),
                        };
                        Ok((k.clone(), value))
                    })
                    .collect::<Result<_, String>>()?,
            ),
            (AValue::Date(days), _) => datetime(i64::from(*days) * 86_400, 0),
            (AValue::Decimal(d), Schema::Decimal(ds)) => {
                let bytes = Vec::<u8>::try_from(d).map_err(|e| e.to_string())?;
                let text = decimal_text(unscaled(&bytes)?, ds.scale);
                match text.parse::<f64>() {
                    Ok(f) if ds.precision.get() <= 15 => Value::F64(f),
                    _ => Value::String(text),
                }
            }
            (AValue::BigDecimal(b), _) => Value::String(b.to_string()),
            (AValue::TimeMillis(ms), _) => Value::String(time_text(i64::from(*ms) * 1000, 3)),
            (AValue::TimeMicros(us), _) => Value::String(time_text(*us, 6)),
            (AValue::TimestampMillis(ms), _) | (AValue::LocalTimestampMillis(ms), _) => {
                datetime(ms.div_euclid(1000), ms.rem_euclid(1000) * 1_000_000)
            }
            (AValue::TimestampMicros(us), _) | (AValue::LocalTimestampMicros(us), _) => {
                datetime(us.div_euclid(1_000_000), us.rem_euclid(1_000_000) * 1000)
            }
            (AValue::TimestampNanos(ns), _) | (AValue::LocalTimestampNanos(ns), _) => {
                datetime(0, *ns)
            }
            (AValue::Duration(d), _) => Value::Object(vec![
                ("months".into(), Value::U32(u32::from(d.months()))),
                ("days".into(), Value::U32(u32::from(d.days()))),
                ("millis".into(), Value::U32(u32::from(d.millis()))),
            ]),
            (AValue::Uuid(u), _) => Value::String(u.to_string()),
            (other, _) => {
                return Err(format!(
                    "an Avro value that doesn't fit its schema: {other:?}"
                ));
            }
        })
    }

    fn int(v: &Value) -> Option<i128> {
        match v {
            Value::I32(n) => Some(i128::from(*n)),
            Value::I64(n) => Some(i128::from(*n)),
            Value::U32(n) => Some(i128::from(*n)),
            Value::U64(n) => Some(i128::from(*n)),
            _ => None,
        }
    }

    fn float(v: &Value) -> Option<f64> {
        match v {
            Value::F32(f) => Some(f64::from(*f)),
            Value::F64(f) => Some(*f),
            other => int(other).map(|n| n as f64),
        }
    }

    fn micros(t: &Timestamp) -> i128 {
        i128::from(t.seconds) * 1_000_000 + i128::from(t.nanos / 1000)
    }

    /// A flwrs value as an Avro value of the schema.
    fn from_value(
        v: &Value,
        s: &Schema,
        names: &HashMap<String, Schema>,
        at: &str,
    ) -> Result<AValue, String> {
        let s = deref(s, names)?;
        let wrong = || {
            let at = if at.is_empty() {
                "the value".to_string()
            } else {
                at.to_string()
            };
            format!(
                "{at}: a {} doesn't fit Avro {}",
                v.type_name(),
                schema_name(s)
            )
        };
        let fits = |n: Option<i128>, lo: i128, hi: i128| n.filter(|n| (lo..=hi).contains(n));
        Ok(match s {
            Schema::Union(u) => {
                if *v == Value::Null {
                    let i = u
                        .variants()
                        .iter()
                        .position(|v| matches!(v, Schema::Null))
                        .ok_or_else(wrong)?;
                    return Ok(AValue::Union(i as u32, Box::new(AValue::Null)));
                }
                for (i, variant) in u.variants().iter().enumerate() {
                    if matches!(variant, Schema::Null) {
                        continue;
                    }
                    if let Ok(inner) = from_value(v, variant, names, at) {
                        return Ok(AValue::Union(i as u32, Box::new(inner)));
                    }
                }
                return Err(wrong());
            }
            Schema::Null if *v == Value::Null => AValue::Null,
            Schema::Boolean => match v {
                Value::Bool(b) => AValue::Boolean(*b),
                _ => return Err(wrong()),
            },
            Schema::Int => AValue::Int(
                fits(int(v), i32::MIN.into(), i32::MAX.into()).ok_or_else(wrong)? as i32,
            ),
            Schema::Long => AValue::Long(
                fits(int(v), i64::MIN.into(), i64::MAX.into()).ok_or_else(wrong)? as i64,
            ),
            Schema::Float => AValue::Float(float(v).ok_or_else(wrong)? as f32),
            Schema::Double => AValue::Double(float(v).ok_or_else(wrong)?),
            Schema::Bytes => match v {
                Value::Bytes(b) => AValue::Bytes(b.clone()),
                Value::String(t) => AValue::Bytes(t.as_bytes().to_vec()),
                _ => return Err(wrong()),
            },
            Schema::String => match v {
                Value::String(t) => AValue::String(t.clone()),
                _ => return Err(wrong()),
            },
            Schema::Fixed(f) => match v {
                Value::Bytes(b) if b.len() == f.size => AValue::Fixed(f.size, b.clone()),
                _ => return Err(wrong()),
            },
            Schema::Enum(e) => match v {
                Value::String(t) => {
                    let i = e.symbols.iter().position(|s| s == t).ok_or_else(|| {
                        format!(
                            "{}: {t:?} isn't one of the enum's symbols",
                            if at.is_empty() { "the value" } else { at }
                        )
                    })?;
                    AValue::Enum(i as u32, t.clone())
                }
                _ => return Err(wrong()),
            },
            Schema::Array(a) => {
                let items = match v {
                    Value::Array(items) => items.clone(),
                    Value::Packed(p) => p.to_values(),
                    _ => return Err(wrong()),
                };
                AValue::Array(
                    items
                        .iter()
                        .enumerate()
                        .map(|(i, item)| from_value(item, &a.items, names, &format!("{at}[{i}]")))
                        .collect::<Result<_, _>>()?,
                )
            }
            Schema::Map(m) => {
                let entries: Vec<(String, Value)> = match v {
                    Value::Map(m) => m.clone().into_iter().collect(),
                    Value::Object(f) => f.clone(),
                    _ => return Err(wrong()),
                };
                AValue::Map(
                    entries
                        .iter()
                        .map(|(k, item)| {
                            Ok((
                                k.clone(),
                                from_value(item, &m.types, names, &format!("{at}.{k}"))?,
                            ))
                        })
                        .collect::<Result<HashMap<_, _>, String>>()?,
                )
            }
            Schema::Record(r) => {
                record(v, r, names, at).map_err(|e| if e.is_empty() { wrong() } else { e })?
            }
            Schema::Date => match v {
                Value::DateTime(t) => {
                    AValue::Date(i32::try_from(t.seconds.div_euclid(86_400)).map_err(|_| wrong())?)
                }
                _ => return Err(wrong()),
            },
            Schema::Decimal(ds) => {
                let n = scaled(v, ds.scale as u32)
                    .filter(|n| n.unsigned_abs().to_string().len() <= ds.precision.get())
                    .ok_or_else(|| {
                        format!(
                            "{}: not a decimal of precision {} and scale {}",
                            if at.is_empty() { "the value" } else { at },
                            ds.precision,
                            ds.scale
                        )
                    })?;
                let size = match &ds.inner {
                    InnerDecimalSchema::Fixed(f) => Some(f.size),
                    InnerDecimalSchema::Bytes => None,
                };
                AValue::Decimal(
                    apache_avro::Decimal::new(twos_complement(n, size))
                        .map_err(|e| e.to_string())?,
                )
            }
            Schema::Uuid(_) => match v {
                Value::String(t) => {
                    AValue::Uuid(apache_avro::Uuid::parse_str(t).map_err(|_| wrong())?)
                }
                _ => return Err(wrong()),
            },
            Schema::TimeMillis | Schema::TimeMicros => {
                let us = match v {
                    Value::String(t) => parse_time(t).ok_or_else(wrong)?,
                    other => fits(int(other), 0, 86_400_999_999).ok_or_else(wrong)? as i64,
                };
                if matches!(s, Schema::TimeMillis) {
                    AValue::TimeMillis((us / 1000) as i32)
                } else {
                    AValue::TimeMicros(us)
                }
            }
            Schema::TimestampMillis
            | Schema::LocalTimestampMillis
            | Schema::TimestampMicros
            | Schema::LocalTimestampMicros
            | Schema::TimestampNanos
            | Schema::LocalTimestampNanos => {
                let Value::DateTime(t) = v else {
                    return Err(wrong());
                };
                let us = micros(t);
                let ns = i128::from(t.seconds) * 1_000_000_000 + i128::from(t.nanos);
                let n = |x: i128| i64::try_from(x).map_err(|_| wrong());
                match s {
                    Schema::TimestampMillis => AValue::TimestampMillis(n(us.div_euclid(1000))?),
                    Schema::LocalTimestampMillis => {
                        AValue::LocalTimestampMillis(n(us.div_euclid(1000))?)
                    }
                    Schema::TimestampMicros => AValue::TimestampMicros(n(us)?),
                    Schema::LocalTimestampMicros => AValue::LocalTimestampMicros(n(us)?),
                    Schema::TimestampNanos => AValue::TimestampNanos(n(ns)?),
                    _ => AValue::LocalTimestampNanos(n(ns)?),
                }
            }
            Schema::Duration(_) => {
                let Value::Object(fields) = v else {
                    return Err(wrong());
                };
                let part = |name: &str| {
                    fields
                        .iter()
                        .find(|(k, _)| k == name)
                        .and_then(|(_, v)| fits(int(v), 0, u32::MAX.into()))
                        .map_or(0, |n| n as u32)
                };
                AValue::Duration(apache_avro::Duration::new(
                    apache_avro::Months::new(part("months")),
                    apache_avro::Days::new(part("days")),
                    apache_avro::Millis::new(part("millis")),
                ))
            }
            _ => return Err(wrong()),
        })
    }

    fn record(
        v: &Value,
        r: &RecordSchema,
        names: &HashMap<String, Schema>,
        at: &str,
    ) -> Result<AValue, String> {
        let fields: Vec<(String, Value)> = match v {
            Value::Object(f) => f.clone(),
            Value::Map(m) => m.clone().into_iter().collect(),
            _ => return Err(String::new()),
        };
        let mut out = vec![];
        for field in &r.fields {
            let path = if at.is_empty() {
                field.name.clone()
            } else {
                format!("{at}.{}", field.name)
            };
            let value = fields
                .iter()
                .find(|(k, _)| *k == field.name)
                .map_or(Value::Null, |(_, v)| v.clone());
            let nullable = match deref(&field.schema, names)? {
                Schema::Union(u) => u.variants().iter().any(|v| matches!(v, Schema::Null)),
                Schema::Null => true,
                _ => false,
            };
            let avro = match (&value, &field.default) {
                (Value::Null, Some(default)) if !nullable => {
                    let value = flwrs_types::value::from_json(default, None)?;
                    from_value(&value, &field.schema, names, &path)?
                }
                (Value::Null, None) if !nullable => {
                    return Err(format!("{path}: required by the Avro schema, and missing"));
                }
                _ => from_value(&value, &field.schema, names, &path)?,
            };
            out.push((field.name.clone(), avro));
        }
        Ok(AValue::Record(out))
    }

    fn schema_name(s: &Schema) -> String {
        match s {
            Schema::Record(r) => format!("record {}", r.name.fullname(None)),
            Schema::Enum(e) => format!("enum {}", e.name.fullname(None)),
            Schema::Fixed(f) => format!("fixed {}", f.name.fullname(None)),
            other => {
                let json = serde_json::to_value(other).unwrap_or_default();
                match json.get("logicalType").or(json.get("type")) {
                    Some(serde_json::Value::String(t)) => t.clone(),
                    _ => json.to_string(),
                }
            }
        }
    }

    fn typed(key: &str, t: FieldType) -> FieldDefinition {
        FieldDefinition {
            key: key.into(),
            r#type: t as i32,
            ..Default::default()
        }
    }

    /// A top-level record's fields as flwrs field definitions.
    fn fields_of(parsed: &Parsed) -> Result<Vec<FieldDefinition>, String> {
        match deref(&parsed.schema, &parsed.names)? {
            Schema::Record(r) => {
                let mut stack = vec![r.name.fullname(None)];
                r.fields
                    .iter()
                    .map(|f| {
                        def_of(
                            &f.name,
                            &f.schema,
                            &parsed.names,
                            &mut stack,
                            &f.name,
                            f.doc.as_deref(),
                        )
                    })
                    .collect()
            }
            other => Err(format!(
                "the Avro schema is {}: the record's fields come from a record schema",
                schema_name(other)
            )),
        }
    }

    fn def_of(
        key: &str,
        s: &Schema,
        names: &HashMap<String, Schema>,
        stack: &mut Vec<String>,
        at: &str,
        doc: Option<&str>,
    ) -> Result<FieldDefinition, String> {
        if stack.len() > flwrs_types::codec::MAX_DEPTH {
            return Err(format!(
                "{at}: nested deeper than {} levels",
                flwrs_types::codec::MAX_DEPTH
            ));
        }
        let s = deref(s, names)?;
        let mut def = match s {
            Schema::Null => return Err(format!("{at}: a field that is always null")),
            Schema::Boolean => typed(key, FieldType::Bool),
            Schema::Int => typed(key, FieldType::I32),
            Schema::Long => typed(key, FieldType::I64),
            Schema::Float => typed(key, FieldType::F32),
            Schema::Double => typed(key, FieldType::F64),
            Schema::Bytes | Schema::Fixed(_) => typed(key, FieldType::Bytes),
            Schema::String | Schema::Enum(_) | Schema::Uuid(_) => typed(key, FieldType::String),
            Schema::TimeMillis | Schema::TimeMicros | Schema::BigDecimal => {
                typed(key, FieldType::String)
            }
            Schema::Decimal(d) if d.precision.get() <= 15 => typed(key, FieldType::F64),
            Schema::Decimal(_) => typed(key, FieldType::String),
            Schema::Date
            | Schema::TimestampMillis
            | Schema::TimestampMicros
            | Schema::TimestampNanos
            | Schema::LocalTimestampMillis
            | Schema::LocalTimestampMicros
            | Schema::LocalTimestampNanos => typed(key, FieldType::Datetime),
            Schema::Duration(_) => FieldDefinition {
                object_fields: ["months", "days", "millis"]
                    .iter()
                    .map(|k| typed(k, FieldType::U32))
                    .collect(),
                ..typed(key, FieldType::Object)
            },
            Schema::Array(a) => FieldDefinition {
                nested_type_definition: Some(Box::new(def_of(
                    "",
                    &a.items,
                    names,
                    stack,
                    &format!("{at}[]"),
                    None,
                )?)),
                ..typed(key, FieldType::Array)
            },
            Schema::Map(m) => FieldDefinition {
                nested_type_definition: Some(Box::new(def_of(
                    "",
                    &m.types,
                    names,
                    stack,
                    &format!("{at}.*"),
                    None,
                )?)),
                ..typed(key, FieldType::Map)
            },
            Schema::Union(u) => {
                let others: Vec<&Schema> = u
                    .variants()
                    .iter()
                    .filter(|v| !matches!(v, Schema::Null))
                    .collect();
                match others.as_slice() {
                    [one] => return def_of(key, one, names, stack, at, doc),
                    _ => {
                        return Err(format!(
                            "{at}: a union of several types (a flwrs field has one type)"
                        ));
                    }
                }
            }
            Schema::Record(r) => {
                let name = r.name.fullname(None);
                if stack.contains(&name) {
                    return Err(format!("{at}: the record {name} contains itself"));
                }
                stack.push(name);
                let fields = r
                    .fields
                    .iter()
                    .map(|f| {
                        def_of(
                            &f.name,
                            &f.schema,
                            names,
                            stack,
                            &format!("{at}.{}", f.name),
                            f.doc.as_deref(),
                        )
                    })
                    .collect::<Result<_, _>>();
                stack.pop();
                FieldDefinition {
                    object_fields: fields?,
                    ..typed(key, FieldType::Object)
                }
            }
            Schema::Ref { .. } => unreachable!("dereferenced"),
        };
        if let Some(doc) = doc {
            def.description = doc.to_string();
        }
        Ok(def)
    }

    #[cfg(test)]
    pub(super) fn single_object_header(schema: &str) -> Vec<u8> {
        let schema = Schema::parse_str(schema).unwrap();
        let mut writer =
            apache_avro::GenericSingleObjectWriter::new_with_capacity(&schema, 64).unwrap();
        let mut out = vec![];
        writer.write_value(AValue::Int(0), &mut out).unwrap();
        out[..10].to_vec()
    }
}

#[cfg(feature = "avro")]
pub use imp::Avro;

/// Without the `avro` feature: refuses to be made.
#[cfg(not(feature = "avro"))]
pub struct Avro;

#[cfg(not(feature = "avro"))]
impl Avro {
    pub fn new(_: &AvroOptions, _: Option<Arc<Registry>>) -> Result<Avro, String> {
        Err("this build has no Avro support".into())
    }
    pub fn decode_all(&self, _: &[u8]) -> Result<Vec<Value>, Failure> {
        unreachable!("never made")
    }
    pub fn read_container(
        &self,
        _: Box<dyn std::io::Read + Send>,
    ) -> Result<Box<dyn Iterator<Item = Result<Value, Failure>> + Send>, Failure> {
        unreachable!("never made")
    }
    pub fn encode(&self, _: &Value) -> Result<Vec<u8>, Failure> {
        unreachable!("never made")
    }
    pub fn record_fields(&self) -> Option<Result<Vec<FieldDefinition>, Failure>> {
        unreachable!("never made")
    }
}

#[cfg(all(test, feature = "avro"))]
mod tests {
    use super::*;
    use crate::formats::AvroFraming;
    use serde_json::json;

    fn avro(framing: AvroFraming, schema: serde_json::Value) -> Avro {
        Avro::new(
            &AvroOptions {
                schema: Some(schema),
                framing,
                ..Default::default()
            },
            None,
        )
        .unwrap()
    }

    fn schema() -> serde_json::Value {
        json!({
            "type": "record", "name": "Reading", "namespace": "flwrs.test",
            "fields": [
                {"name": "id", "type": "long"},
                {"name": "sensor", "type": {"type": "enum", "name": "Kind", "symbols": ["TEMP", "HUMIDITY"]}},
                {"name": "value", "type": ["null", "double"], "default": null},
                {"name": "price", "type": {"type": "bytes", "logicalType": "decimal", "precision": 9, "scale": 2}},
                {"name": "time", "type": {"type": "long", "logicalType": "timestamp-micros"}},
                {"name": "day", "type": {"type": "int", "logicalType": "date"}},
                {"name": "at", "type": {"type": "int", "logicalType": "time-millis"}},
                {"name": "tags", "type": {"type": "array", "items": "string"}},
                {"name": "extra", "type": {"type": "map", "values": "int"}},
                {"name": "unit", "type": "string", "default": "C"},
                {"name": "next", "type": ["null", "Reading"], "default": null}
            ]
        })
    }

    fn reading() -> Value {
        let ts = |seconds, nanos| Value::DateTime(pbjson_types::Timestamp { seconds, nanos });
        Value::Object(vec![
            ("id".into(), Value::I64(7)),
            ("sensor".into(), Value::String("HUMIDITY".into())),
            ("value".into(), Value::F64(-1.25)),
            ("price".into(), Value::F64(-12.05)),
            ("time".into(), ts(1_765_000_000, 123_456_000)),
            ("day".into(), ts(1_764_979_200, 0)),
            ("at".into(), Value::String("08:30:15.250".into())),
            ("tags".into(), Value::Array(vec![Value::String("a".into())])),
            (
                "extra".into(),
                Value::Map([("k".to_string(), Value::I32(1))].into()),
            ),
            ("unit".into(), Value::String("C".into())),
            ("next".into(), Value::Null),
        ])
    }

    #[test]
    fn round_trips_every_framing_but_the_registry() {
        for framing in [
            AvroFraming::Container,
            AvroFraming::Datum,
            AvroFraming::SingleObject,
        ] {
            let codec = avro(framing, schema());
            let bytes = codec.encode(&Value::Array(vec![reading(), reading()])).ok();
            let one = codec.encode(&reading()).unwrap();
            let back = codec.decode_all(&one).unwrap();
            assert_eq!(back, vec![reading()], "{framing:?}");
            // A container holds the rows of a list; the others one datum.
            assert_eq!(
                bytes.is_some(),
                framing == AvroFraming::Container,
                "{framing:?}"
            );
        }
        let container = avro(AvroFraming::Container, schema());
        let file = container
            .encode(&Value::Array(vec![reading(), reading()]))
            .unwrap();
        assert_eq!(&file[..4], b"Obj\x01");
        assert_eq!(container.decode_all(&file).unwrap().len(), 2);
        // Without a schema, a container file still reads (its own schema).
        let plain = Avro::new(&AvroOptions::default(), None).unwrap();
        assert_eq!(plain.decode_all(&file).unwrap(), vec![reading(), reading()]);
    }

    #[test]
    fn single_object_header_matches_the_reference_writer() {
        let codec = avro(AvroFraming::SingleObject, json!("int"));
        let mine = codec.encode(&Value::I32(0)).unwrap();
        assert_eq!(mine[..10], imp::single_object_header("\"int\""));
        let other = avro(AvroFraming::SingleObject, json!("long"));
        let e = other.decode_all(&mine).unwrap_err();
        assert!(e.message.contains("another schema"), "{e}");
    }

    #[test]
    fn defaults_missing_fields_and_refusals() {
        let codec = avro(AvroFraming::Datum, schema());
        let Value::Object(mut fields) = reading() else {
            panic!()
        };
        fields.retain(|(k, _)| k != "unit" && k != "value");
        let back = codec
            .decode_all(&codec.encode(&Value::Object(fields.clone())).unwrap())
            .unwrap();
        let Value::Object(back) = &back[0] else {
            panic!()
        };
        assert!(back.contains(&("unit".into(), Value::String("C".into()))));
        assert!(back.contains(&("value".into(), Value::Null)));
        fields.retain(|(k, _)| k != "id");
        let e = codec.encode(&Value::Object(fields)).unwrap_err();
        assert_eq!(e.message, "id: required by the Avro schema, and missing");
        let Value::Object(mut fields) = reading() else {
            panic!()
        };
        fields[1].1 = Value::String("WIND".into());
        let e = codec.encode(&Value::Object(fields)).unwrap_err();
        assert!(e.message.contains("\"WIND\" isn't one of"), "{e}");
        assert!(codec.decode_all(b"\x02").is_err());
    }

    #[test]
    fn record_fields_from_the_schema() {
        let codec = avro(AvroFraming::Datum, schema());
        let e = codec.record_fields().unwrap().unwrap_err();
        assert_eq!(
            e.message,
            "next: the record flwrs.test.Reading contains itself"
        );
        let mut s = schema();
        s["fields"].as_array_mut().unwrap().pop();
        let fields = avro(AvroFraming::Datum, s)
            .record_fields()
            .unwrap()
            .unwrap();
        let types: Vec<(&str, i32)> = fields.iter().map(|f| (f.key.as_str(), f.r#type)).collect();
        use flwrs_plugin::schema::payload::field_type::Enum as T;
        assert_eq!(
            types,
            [
                ("id", T::I64 as i32),
                ("sensor", T::String as i32),
                ("value", T::F64 as i32),
                ("price", T::F64 as i32),
                ("time", T::Datetime as i32),
                ("day", T::Datetime as i32),
                ("at", T::String as i32),
                ("tags", T::Array as i32),
                ("extra", T::Map as i32),
                ("unit", T::String as i32),
            ]
        );
    }
}

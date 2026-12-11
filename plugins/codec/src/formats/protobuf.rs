//! Protocol Buffers (feature `protobuf`): messages typed by `.proto` files
//! (compiled in the plugin, no `protoc`) or compiled descriptor sets, framed
//! as one message, a stream of length-delimited messages, or the Confluent
//! wire format through a schema registry. Values follow the message: fields
//! by their proto names, enums as their value names, `repeated` as arrays,
//! maps as maps (keys as text), messages as objects; unset fields with
//! presence (`optional`, messages, oneof members) are null, others their
//! default. Well-known types: `Timestamp` is a DATETIME, `Duration` text
//! (`"1.5s"`), the wrappers (`Int32Value`, …) their value.

use super::{Failure, ProtobufOptions};
use crate::registry::Registry;
use flwrs_plugin::schema::payload::FieldDefinition;
use flwrs_types::value::Value;
use std::path::PathBuf;
use std::sync::Arc;

#[cfg(feature = "protobuf")]
mod imp {
    use super::*;
    use crate::formats::ProtobufFraming;
    use crate::registry::{Fetched, SchemaType};
    use flwrs_plugin::schema::payload::field_type::Enum as FieldType;
    use parking_lot::Mutex;
    use pbjson_types::Timestamp;
    use prost::Message;
    use prost_reflect::{
        DescriptorPool, DynamicMessage, FieldDescriptor, Kind, MapKey, MessageDescriptor,
        ReflectMessage, Value as PValue,
    };
    use protox::file::{ChainFileResolver, File, FileResolver, GoogleFileResolver};
    use std::collections::{BTreeMap, HashMap};

    /// `.proto` sources by file name; an import names a file by its path,
    /// found by its last part when no source has the whole path.
    struct Sources(Vec<(String, String)>);

    impl FileResolver for Sources {
        fn open_file(&self, name: &str) -> Result<File, protox::Error> {
            let base = name.rsplit('/').next().unwrap_or(name);
            let found = self.0.iter().find(|(n, _)| n == name).or_else(|| {
                self.0
                    .iter()
                    .find(|(n, _)| n.rsplit('/').next() == Some(base))
            });
            match found {
                Some((_, text)) => File::from_source(name, text),
                None => Err(protox::Error::file_not_found(name)),
            }
        }
    }

    /// The pool of messages `.proto` sources and descriptor sets declare.
    fn compile(
        sources: Vec<(String, String)>,
        sets: &[(String, Vec<u8>)],
    ) -> Result<DescriptorPool, String> {
        let names: Vec<String> = sources.iter().map(|(n, _)| n.clone()).collect();
        let mut pool = if names.is_empty() {
            DescriptorPool::new()
        } else {
            let mut resolver = ChainFileResolver::new();
            resolver.add(Sources(sources));
            resolver.add(GoogleFileResolver::new());
            let mut compiler = protox::Compiler::with_file_resolver(resolver);
            compiler.include_imports(true);
            compiler
                .open_files(&names)
                .map_err(|e| format!("protobuf: {e}"))?;
            compiler.descriptor_pool()
        };
        for (name, bytes) in sets {
            pool.decode_file_descriptor_set(bytes.as_slice())
                .map_err(|e| format!("{name}: not a protobuf descriptor set: {e}"))?;
        }
        Ok(pool)
    }

    /// A node's Protobuf codec.
    pub struct Protobuf {
        framing: ProtobufFraming,
        /// The node's message, if its schema is given.
        message: Option<MessageDescriptor>,
        /// The message's name to take from a registry schema.
        message_name: Option<String>,
        /// The node's main `.proto` source (registry lookups).
        main_source: Option<String>,
        registry: Option<Arc<Registry>>,
        by_id: Mutex<HashMap<u32, Arc<DescriptorPool>>>,
        writing: Mutex<Option<(u32, MessageDescriptor)>>,
    }

    impl Protobuf {
        /// `files`: uploaded `.proto` files and descriptor sets (`.desc`,
        /// `.pb`, `.binpb`), by path.
        pub fn new(
            options: &ProtobufOptions,
            files: &[PathBuf],
            registry: Option<Arc<Registry>>,
        ) -> Result<Protobuf, String> {
            let mut sources = vec![];
            let mut sets = vec![];
            if let Some(text) = &options.proto {
                sources.push(("node.proto".to_string(), text.clone()));
            }
            for path in files {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let bytes = std::fs::read(path).map_err(|e| format!("proto_files {name}: {e}"))?;
                if name.ends_with(".proto") {
                    let text = String::from_utf8(bytes)
                        .map_err(|_| format!("proto_files {name}: not UTF-8 text"))?;
                    sources.push((name, text));
                } else {
                    sets.push((name, bytes));
                }
            }
            let main = sources.first().map(|(n, t)| (n.clone(), t.clone()));
            let message = if sources.is_empty() && sets.is_empty() {
                None
            } else {
                let pool = compile(sources, &sets)?;
                Some(match &options.message {
                    Some(name) => pool
                        .get_message_by_name(name.trim_start_matches('.'))
                        .ok_or_else(|| {
                            format!("protobuf.message: no message {name} in the schema")
                        })?,
                    None => main
                        .as_ref()
                        .and_then(|(n, _)| pool.get_file_by_name(n))
                        .and_then(|f| f.messages().next())
                        .or_else(|| pool.all_messages().next())
                        .ok_or("protobuf: the schema declares no message")?,
                })
            };
            if message.is_none() {
                match options.framing {
                    ProtobufFraming::Confluent => {}
                    framing => {
                        return Err(format!(
                            "protobuf: the {} framing needs the schema (protobuf.proto or proto_files)",
                            framing.name()
                        ));
                    }
                }
            }
            if options.framing == ProtobufFraming::Confluent && registry.is_none() {
                return Err("protobuf.framing confluent needs a registry".into());
            }
            Ok(Protobuf {
                framing: options.framing,
                message,
                message_name: options.message.clone(),
                main_source: main.map(|(_, t)| t),
                registry,
                by_id: Mutex::new(HashMap::new()),
                writing: Mutex::new(None),
            })
        }

        pub fn decode_all(&self, input: &[u8]) -> Result<Vec<Value>, Failure> {
            match self.framing {
                ProtobufFraming::Plain => {
                    let message = self.message.as_ref().expect("checked at new");
                    Ok(vec![decode(message, input)?])
                }
                ProtobufFraming::Delimited => {
                    let message = self.message.as_ref().expect("checked at new");
                    let mut out = vec![];
                    let mut rest = input;
                    while !rest.is_empty() {
                        let len = prost::encoding::decode_varint(&mut rest)
                            .map_err(|e| format!("protobuf: a length prefix: {e}"))?;
                        let len = usize::try_from(len)
                            .ok()
                            .filter(|n| *n <= rest.len())
                            .ok_or("protobuf: a message longer than the document")?;
                        let (one, after) = rest.split_at(len);
                        out.push(decode(message, one)?);
                        rest = after;
                    }
                    Ok(out)
                }
                ProtobufFraming::Confluent => {
                    let [0, a, b, c, d, rest @ ..] = input else {
                        return Err(
                            "not a schema registry message (no magic byte 0 and schema id)".into(),
                        );
                    };
                    let id = u32::from_be_bytes([*a, *b, *c, *d]);
                    let (indexes, body) = message_indexes(rest)?;
                    let pool = self.pool(id)?;
                    let message = message_at(&pool, &format!("schema-{id}.proto"), &indexes)
                        .ok_or_else(|| {
                            format!("registry schema {id} has no message at {indexes:?}")
                        })?;
                    Ok(vec![decode(&message, body)?])
                }
            }
        }

        fn pool(&self, id: u32) -> Result<Arc<DescriptorPool>, Failure> {
            if let Some(p) = self.by_id.lock().get(&id) {
                return Ok(p.clone());
            }
            let fetched = self.registry.as_ref().expect("checked at new").by_id(id)?;
            let pool = Arc::new(pool_of(&fetched)?);
            let mut cache = self.by_id.lock();
            if cache.len() >= 1000 {
                cache.clear();
            }
            cache.insert(id, pool.clone());
            Ok(pool)
        }

        pub fn encode(&self, value: &Value) -> Result<Vec<u8>, Failure> {
            match self.framing {
                ProtobufFraming::Plain => {
                    let message = self.message.as_ref().expect("checked at new");
                    Ok(encode(message, value, "")?.encode_to_vec())
                }
                ProtobufFraming::Delimited => {
                    let message = self.message.as_ref().expect("checked at new");
                    let items: Vec<&Value> = match value {
                        Value::Array(items) => items.iter().collect(),
                        other => vec![other],
                    };
                    let mut out = vec![];
                    for (i, item) in items.iter().enumerate() {
                        let at = if items.len() > 1 {
                            format!("[{i}]")
                        } else {
                            String::new()
                        };
                        out.extend(encode(message, item, &at)?.encode_length_delimited_to_vec());
                    }
                    Ok(out)
                }
                ProtobufFraming::Confluent => {
                    let (id, message) = self.writing()?;
                    let mut out = vec![0];
                    out.extend(id.to_be_bytes());
                    out.extend(index_bytes(&index_path(&message)));
                    out.extend(encode(&message, value, "")?.encode_to_vec());
                    Ok(out)
                }
            }
        }

        fn writing(&self) -> Result<(u32, MessageDescriptor), Failure> {
            if let Some(w) = self.writing.lock().as_ref() {
                return Ok(w.clone());
            }
            let registry = self.registry.as_ref().expect("checked at new");
            let found = match (&self.message, &self.main_source) {
                (Some(message), Some(text)) => (
                    registry.writer_id(text, SchemaType::Protobuf)?,
                    message.clone(),
                ),
                (Some(_), None) => {
                    return Err(
                        "writing through the registry needs the schema as .proto text, not a descriptor set".into(),
                    );
                }
                (None, _) => {
                    let fetched = registry.subject_version()?;
                    let pool = pool_of(&fetched)?;
                    (fetched.id, self.registry_message(&pool, fetched.id)?)
                }
            };
            *self.writing.lock() = Some(found.clone());
            Ok(found)
        }

        /// The node's message in a registry schema: by name, else its first.
        fn registry_message(
            &self,
            pool: &DescriptorPool,
            id: u32,
        ) -> Result<MessageDescriptor, Failure> {
            match &self.message_name {
                Some(name) => pool
                    .get_message_by_name(name.trim_start_matches('.'))
                    .ok_or_else(|| format!("registry schema {id} has no message {name}").into()),
                None => message_at(pool, &format!("schema-{id}.proto"), &[0])
                    .ok_or_else(|| format!("registry schema {id} declares no message").into()),
            }
        }

        /// The record's fields, from the node's message or the registry
        /// subject's (configurators).
        pub fn record_fields(&self) -> Option<Result<Vec<FieldDefinition>, Failure>> {
            if let Some(message) = &self.message {
                return Some(fields_of(message).map_err(Failure::from));
            }
            let registry = self.registry.as_ref()?;
            registry.subject()?;
            Some((|| {
                let fetched = registry.subject_version()?;
                let pool = pool_of(&fetched)?;
                Ok(fields_of(&self.registry_message(&pool, fetched.id)?)?)
            })())
        }
    }

    fn pool_of(fetched: &Fetched) -> Result<DescriptorPool, Failure> {
        if fetched.schema_type != SchemaType::Protobuf {
            return Err(format!(
                "registry schema {} is {}, not PROTOBUF",
                fetched.id,
                fetched.schema_type.name()
            )
            .into());
        }
        let mut sources = vec![(format!("schema-{}.proto", fetched.id), fetched.text.clone())];
        sources.extend(fetched.references.iter().cloned());
        Ok(compile(sources, &[]).map_err(|e| format!("registry schema {}: {e}", fetched.id))?)
    }

    fn read_zigzag(input: &mut &[u8]) -> Result<i64, String> {
        let n =
            prost::encoding::decode_varint(input).map_err(|e| format!("a message index: {e}"))?;
        Ok(((n >> 1) as i64) ^ -((n & 1) as i64))
    }

    /// Confluent's message indexes: a count, then the path of the message
    /// in the schema's declarations (a lone 0: the first message).
    fn message_indexes(mut input: &[u8]) -> Result<(Vec<usize>, &[u8]), String> {
        let count = read_zigzag(&mut input)?;
        if count == 0 {
            return Ok((vec![0], input));
        }
        if !(1..=32).contains(&count) {
            return Err(format!("{count} message indexes"));
        }
        let mut indexes = vec![];
        for _ in 0..count {
            let i = read_zigzag(&mut input)?;
            indexes.push(usize::try_from(i).map_err(|_| format!("a message index {i}"))?);
        }
        Ok((indexes, input))
    }

    fn zigzag(n: i64) -> Vec<u8> {
        let mut out = vec![];
        prost::encoding::encode_varint(((n << 1) ^ (n >> 63)) as u64, &mut out);
        out
    }

    fn index_bytes(path: &[usize]) -> Vec<u8> {
        if path == [0] {
            return vec![0];
        }
        let mut out = zigzag(path.len() as i64);
        for i in path {
            out.extend(zigzag(*i as i64));
        }
        out
    }

    fn message_at(pool: &DescriptorPool, file: &str, path: &[usize]) -> Option<MessageDescriptor> {
        let file = pool.get_file_by_name(file)?;
        let (first, rest) = path.split_first()?;
        let mut message = file.messages().nth(*first)?;
        for i in rest {
            let child = message.child_messages().nth(*i)?;
            message = child;
        }
        Some(message)
    }

    /// Where a message is declared in its file, as message indexes.
    fn index_path(message: &MessageDescriptor) -> Vec<usize> {
        let mut path = vec![];
        let mut current = message.clone();
        loop {
            match current.parent_message() {
                Some(parent) => {
                    path.push(
                        parent
                            .child_messages()
                            .position(|m| m == current)
                            .unwrap_or(0),
                    );
                    current = parent;
                }
                None => {
                    let file = current.parent_file();
                    path.push(file.messages().position(|m| m == current).unwrap_or(0));
                    break;
                }
            }
        }
        path.reverse();
        path
    }

    fn decode(message: &MessageDescriptor, input: &[u8]) -> Result<Value, String> {
        let dynamic = DynamicMessage::decode(message.clone(), input)
            .map_err(|e| format!("protobuf: not a {} message: {e}", message.full_name()))?;
        Ok(message_value(&dynamic))
    }

    fn message_value(message: &DynamicMessage) -> Value {
        let desc = message.descriptor();
        match desc.full_name() {
            "google.protobuf.Timestamp" => {
                let get = |name: &str| {
                    desc.get_field_by_name(name)
                        .map(|f| message.get_field(&f).into_owned())
                };
                let seconds = match get("seconds") {
                    Some(PValue::I64(s)) => s,
                    _ => 0,
                };
                let nanos = match get("nanos") {
                    Some(PValue::I32(n)) => n,
                    _ => 0,
                };
                return Value::DateTime(Timestamp { seconds, nanos });
            }
            "google.protobuf.Duration" => {
                let get = |name: &str| {
                    desc.get_field_by_name(name)
                        .map(|f| message.get_field(&f).into_owned())
                };
                let (Some(PValue::I64(seconds)), Some(PValue::I32(nanos))) =
                    (get("seconds"), get("nanos"))
                else {
                    return Value::Null;
                };
                return Value::String(duration_text(seconds, nanos));
            }
            name if is_wrapper(name) => {
                let field = desc
                    .get_field_by_name("value")
                    .expect("wrappers have a value");
                return scalar(&field, &message.get_field(&field));
            }
            _ => {}
        }
        Value::Object(
            desc.fields()
                .map(|field| {
                    let value = if field.supports_presence() && !message.has_field(&field) {
                        Value::Null
                    } else {
                        field_value(&field, &message.get_field(&field))
                    };
                    (field.name().to_string(), value)
                })
                .collect(),
        )
    }

    fn is_wrapper(name: &str) -> bool {
        matches!(
            name,
            "google.protobuf.DoubleValue"
                | "google.protobuf.FloatValue"
                | "google.protobuf.Int64Value"
                | "google.protobuf.UInt64Value"
                | "google.protobuf.Int32Value"
                | "google.protobuf.UInt32Value"
                | "google.protobuf.BoolValue"
                | "google.protobuf.StringValue"
                | "google.protobuf.BytesValue"
        )
    }

    fn duration_text(seconds: i64, nanos: i32) -> String {
        if nanos == 0 {
            return format!("{seconds}s");
        }
        let sign = if seconds < 0 || nanos < 0 { "-" } else { "" };
        let frac = format!("{:09}", nanos.unsigned_abs());
        format!(
            "{sign}{}.{}s",
            seconds.unsigned_abs(),
            frac.trim_end_matches('0')
        )
    }

    fn parse_duration(text: &str) -> Option<(i64, i32)> {
        let body = text.strip_suffix('s')?;
        let (neg, body) = match body.strip_prefix('-') {
            Some(b) => (true, b),
            None => (false, body),
        };
        let (int, frac) = body.split_once('.').unwrap_or((body, ""));
        if int.is_empty()
            || frac.len() > 9
            || !int.bytes().chain(frac.bytes()).all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let seconds: i64 = int.parse().ok()?;
        let nanos: i32 = format!("{frac:0<9}").parse().ok()?;
        Some(if neg {
            (-seconds, -nanos)
        } else {
            (seconds, nanos)
        })
    }

    fn field_value(field: &FieldDescriptor, value: &PValue) -> Value {
        match value {
            PValue::List(items) => Value::Array(items.iter().map(|v| scalar(field, v)).collect()),
            PValue::Map(entries) => {
                let value_field = match field.kind() {
                    Kind::Message(entry) => entry.map_entry_value_field(),
                    _ => unreachable!("map fields hold entries"),
                };
                Value::Map(
                    entries
                        .iter()
                        .map(|(k, v)| (map_key_text(k), scalar(&value_field, v)))
                        .collect::<BTreeMap<_, _>>(),
                )
            }
            other => scalar(field, other),
        }
    }

    fn map_key_text(key: &MapKey) -> String {
        match key {
            MapKey::Bool(b) => b.to_string(),
            MapKey::I32(n) => n.to_string(),
            MapKey::I64(n) => n.to_string(),
            MapKey::U32(n) => n.to_string(),
            MapKey::U64(n) => n.to_string(),
            MapKey::String(s) => s.clone(),
        }
    }

    /// One value of a field's kind.
    fn scalar(field: &FieldDescriptor, value: &PValue) -> Value {
        match value {
            PValue::Bool(b) => Value::Bool(*b),
            PValue::I32(n) => Value::I32(*n),
            PValue::I64(n) => Value::I64(*n),
            PValue::U32(n) => Value::U32(*n),
            PValue::U64(n) => Value::U64(*n),
            PValue::F32(n) => Value::F32(*n),
            PValue::F64(n) => Value::F64(*n),
            PValue::String(s) => Value::String(s.clone()),
            PValue::Bytes(b) => Value::Bytes(b.to_vec()),
            PValue::EnumNumber(n) => match field.kind() {
                Kind::Enum(e) => Value::String(
                    e.get_value(*n)
                        .map_or_else(|| n.to_string(), |v| v.name().to_string()),
                ),
                _ => Value::I32(*n),
            },
            PValue::Message(m) => message_value(m),
            PValue::List(_) | PValue::Map(_) => field_value(field, value),
        }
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

    /// A value as a message of the descriptor.
    fn encode(
        message: &MessageDescriptor,
        value: &Value,
        at: &str,
    ) -> Result<DynamicMessage, String> {
        let mut out = DynamicMessage::new(message.clone());
        let fields: Vec<(String, Value)> = match value {
            Value::Object(f) => f.clone(),
            Value::Map(m) => m.clone().into_iter().collect(),
            other => {
                return Err(format!(
                    "{}: a {} isn't a {} message",
                    if at.is_empty() { "the value" } else { at },
                    other.type_name(),
                    message.full_name()
                ));
            }
        };
        for (key, v) in &fields {
            let path = if at.is_empty() {
                key.clone()
            } else {
                format!("{at}.{key}")
            };
            let field = message
                .get_field_by_name(key)
                .or_else(|| message.get_field_by_json_name(key))
                .ok_or_else(|| format!("{path}: no such field in {}", message.full_name()))?;
            if *v == Value::Null {
                continue;
            }
            let pvalue = if field.is_map() {
                let Kind::Message(entry) = field.kind() else {
                    unreachable!("map entries")
                };
                let (key_field, value_field) =
                    (entry.map_entry_key_field(), entry.map_entry_value_field());
                let entries: Vec<(String, Value)> = match v {
                    Value::Map(m) => m.clone().into_iter().collect(),
                    Value::Object(f) => f.clone(),
                    _ => return Err(format!("{path}: a {} isn't a map", v.type_name())),
                };
                let mut map = HashMap::new();
                for (k, item) in entries {
                    let key = map_key(&key_field, &k)
                        .ok_or_else(|| format!("{path}: {k:?} isn't a key of this map"))?;
                    map.insert(key, to_pvalue(&value_field, &item, &format!("{path}.{k}"))?);
                }
                PValue::Map(map)
            } else if field.is_list() {
                let items = match v {
                    Value::Array(items) => items.clone(),
                    Value::Packed(p) => p.to_values(),
                    _ => return Err(format!("{path}: a {} isn't a list", v.type_name())),
                };
                PValue::List(
                    items
                        .iter()
                        .enumerate()
                        .map(|(i, item)| to_pvalue(&field, item, &format!("{path}[{i}]")))
                        .collect::<Result<_, _>>()?,
                )
            } else {
                to_pvalue(&field, v, &path)?
            };
            out.try_set_field(&field, pvalue)
                .map_err(|e| format!("{path}: {e}"))?;
        }
        Ok(out)
    }

    fn map_key(field: &FieldDescriptor, text: &str) -> Option<MapKey> {
        Some(match field.kind() {
            Kind::String => MapKey::String(text.to_string()),
            Kind::Bool => MapKey::Bool(text.parse().ok()?),
            Kind::Int32 | Kind::Sint32 | Kind::Sfixed32 => MapKey::I32(text.parse().ok()?),
            Kind::Int64 | Kind::Sint64 | Kind::Sfixed64 => MapKey::I64(text.parse().ok()?),
            Kind::Uint32 | Kind::Fixed32 => MapKey::U32(text.parse().ok()?),
            Kind::Uint64 | Kind::Fixed64 => MapKey::U64(text.parse().ok()?),
            _ => return None,
        })
    }

    /// One value of the field's kind (an element of a list or map).
    fn to_pvalue(field: &FieldDescriptor, v: &Value, at: &str) -> Result<PValue, String> {
        let wrong = || {
            format!(
                "{at}: a {} doesn't fit a {:?} field",
                v.type_name(),
                field.kind()
            )
        };
        let fits = |lo: i128, hi: i128| int(v).filter(|n| (lo..=hi).contains(n)).ok_or_else(wrong);
        Ok(match field.kind() {
            Kind::Bool => match v {
                Value::Bool(b) => PValue::Bool(*b),
                _ => return Err(wrong()),
            },
            Kind::Int32 | Kind::Sint32 | Kind::Sfixed32 => {
                PValue::I32(fits(i32::MIN.into(), i32::MAX.into())? as i32)
            }
            Kind::Int64 | Kind::Sint64 | Kind::Sfixed64 => {
                PValue::I64(fits(i64::MIN.into(), i64::MAX.into())? as i64)
            }
            Kind::Uint32 | Kind::Fixed32 => PValue::U32(fits(0, u32::MAX.into())? as u32),
            Kind::Uint64 | Kind::Fixed64 => PValue::U64(fits(0, u64::MAX.into())? as u64),
            Kind::Float | Kind::Double => {
                let f = match v {
                    Value::F32(f) => f64::from(*f),
                    Value::F64(f) => *f,
                    other => int(other).ok_or_else(wrong)? as f64,
                };
                if field.kind() == Kind::Float {
                    PValue::F32(f as f32)
                } else {
                    PValue::F64(f)
                }
            }
            Kind::String => match v {
                Value::String(s) => PValue::String(s.clone()),
                _ => return Err(wrong()),
            },
            Kind::Bytes => match v {
                Value::Bytes(b) => PValue::Bytes(b.clone().into()),
                Value::String(s) => PValue::Bytes(s.clone().into_bytes().into()),
                _ => return Err(wrong()),
            },
            Kind::Enum(e) => match v {
                Value::String(name) => PValue::EnumNumber(
                    e.get_value_by_name(name)
                        .ok_or_else(|| {
                            format!("{at}: {name:?} isn't a value of {}", e.full_name())
                        })?
                        .number(),
                ),
                other => PValue::EnumNumber(
                    int(other)
                        .and_then(|n| i32::try_from(n).ok())
                        .ok_or_else(wrong)?,
                ),
            },
            Kind::Message(m) => PValue::Message(match (m.full_name(), v) {
                ("google.protobuf.Timestamp", Value::DateTime(t)) => {
                    let mut out = DynamicMessage::new(m.clone());
                    out.set_field_by_name("seconds", PValue::I64(t.seconds));
                    out.set_field_by_name("nanos", PValue::I32(t.nanos));
                    out
                }
                ("google.protobuf.Duration", Value::String(text)) => {
                    let (seconds, nanos) = parse_duration(text).ok_or_else(|| {
                        format!("{at}: {text:?} isn't a duration such as \"1.5s\"")
                    })?;
                    let mut out = DynamicMessage::new(m.clone());
                    out.set_field_by_name("seconds", PValue::I64(seconds));
                    out.set_field_by_name("nanos", PValue::I32(nanos));
                    out
                }
                (name, scalar) if is_wrapper(name) && !matches!(scalar, Value::Object(_)) => {
                    let inner = m.get_field_by_name("value").expect("wrappers have a value");
                    let mut out = DynamicMessage::new(m.clone());
                    out.set_field(&inner, to_pvalue(&inner, scalar, at)?);
                    out
                }
                _ => encode(&m, v, at)?,
            }),
        })
    }

    fn typed(key: &str, t: FieldType) -> FieldDefinition {
        FieldDefinition {
            key: key.into(),
            r#type: t as i32,
            ..Default::default()
        }
    }

    /// A message's fields as flwrs field definitions.
    fn fields_of(message: &MessageDescriptor) -> Result<Vec<FieldDefinition>, String> {
        let mut stack = vec![message.full_name().to_string()];
        message
            .fields()
            .map(|f| field_def(&f, &mut stack, f.name()))
            .collect()
    }

    fn field_def(
        field: &FieldDescriptor,
        stack: &mut Vec<String>,
        at: &str,
    ) -> Result<FieldDefinition, String> {
        if field.is_map() {
            let Kind::Message(entry) = field.kind() else {
                unreachable!("map entries")
            };
            let value = kind_def(
                "",
                &entry.map_entry_value_field().kind(),
                stack,
                &format!("{at}.*"),
            )?;
            return Ok(FieldDefinition {
                nested_type_definition: Some(Box::new(value)),
                ..typed(field.name(), FieldType::Map)
            });
        }
        let def = kind_def(field.name(), &field.kind(), stack, at)?;
        if field.is_list() {
            return Ok(FieldDefinition {
                nested_type_definition: Some(Box::new(FieldDefinition {
                    key: String::new(),
                    ..def
                })),
                ..typed(field.name(), FieldType::Array)
            });
        }
        Ok(def)
    }

    fn kind_def(
        key: &str,
        kind: &Kind,
        stack: &mut Vec<String>,
        at: &str,
    ) -> Result<FieldDefinition, String> {
        if stack.len() > flwrs_types::codec::MAX_DEPTH {
            return Err(format!(
                "{at}: nested deeper than {} levels",
                flwrs_types::codec::MAX_DEPTH
            ));
        }
        Ok(match kind {
            Kind::Double => typed(key, FieldType::F64),
            Kind::Float => typed(key, FieldType::F32),
            Kind::Int32 | Kind::Sint32 | Kind::Sfixed32 => typed(key, FieldType::I32),
            Kind::Int64 | Kind::Sint64 | Kind::Sfixed64 => typed(key, FieldType::I64),
            Kind::Uint32 | Kind::Fixed32 => typed(key, FieldType::U32),
            Kind::Uint64 | Kind::Fixed64 => typed(key, FieldType::U64),
            Kind::Bool => typed(key, FieldType::Bool),
            Kind::String | Kind::Enum(_) => typed(key, FieldType::String),
            Kind::Bytes => typed(key, FieldType::Bytes),
            Kind::Message(m) => match m.full_name() {
                "google.protobuf.Timestamp" => typed(key, FieldType::Datetime),
                "google.protobuf.Duration" => typed(key, FieldType::String),
                name if is_wrapper(name) => {
                    let inner = m.get_field_by_name("value").expect("wrappers have a value");
                    kind_def(key, &inner.kind(), stack, at)?
                }
                name @ ("google.protobuf.Struct"
                | "google.protobuf.Value"
                | "google.protobuf.ListValue"
                | "google.protobuf.Any") => {
                    return Err(format!("{at}: {name} has no fixed fields to type"));
                }
                name => {
                    if stack.iter().any(|n| n == name) {
                        return Err(format!("{at}: the message {name} contains itself"));
                    }
                    stack.push(name.to_string());
                    let fields = m
                        .fields()
                        .map(|f| field_def(&f, stack, &format!("{at}.{}", f.name())))
                        .collect::<Result<_, _>>();
                    stack.pop();
                    FieldDefinition {
                        object_fields: fields?,
                        ..typed(key, FieldType::Object)
                    }
                }
            },
        })
    }

    #[cfg(test)]
    pub(super) fn confluent_indexes(path: &[usize]) -> Vec<u8> {
        index_bytes(path)
    }
}

#[cfg(feature = "protobuf")]
pub use imp::Protobuf;

/// Without the `protobuf` feature: refuses to be made.
#[cfg(not(feature = "protobuf"))]
pub struct Protobuf;

#[cfg(not(feature = "protobuf"))]
impl Protobuf {
    pub fn new(
        _: &ProtobufOptions,
        _: &[PathBuf],
        _: Option<Arc<Registry>>,
    ) -> Result<Protobuf, String> {
        Err("this build has no Protobuf support".into())
    }
    pub fn decode_all(&self, _: &[u8]) -> Result<Vec<Value>, Failure> {
        unreachable!("never made")
    }
    pub fn encode(&self, _: &Value) -> Result<Vec<u8>, Failure> {
        unreachable!("never made")
    }
    pub fn record_fields(&self) -> Option<Result<Vec<FieldDefinition>, Failure>> {
        unreachable!("never made")
    }
}

#[cfg(all(test, feature = "protobuf"))]
mod tests {
    use super::*;
    use crate::formats::ProtobufFraming;
    use pbjson_types::Timestamp;

    const PROTO: &str = r#"
        syntax = "proto3";
        package shop;
        import "google/protobuf/timestamp.proto";
        import "google/protobuf/wrappers.proto";
        import "common.proto";

        message Order {
          enum State { NEW = 0; PAID = 1; }
          int64 id = 1;
          State state = 2;
          optional string note = 3;
          repeated Line lines = 4;
          map<string, int32> counts = 5;
          google.protobuf.Timestamp time = 6;
          google.protobuf.DoubleValue discount = 7;
          Money total = 8;
          bytes raw = 9;
          message Line { string sku = 1; uint32 qty = 2; }
        }
    "#;
    const COMMON: &str = "syntax = \"proto3\"; package shop; message Money { string currency = 1; sint64 cents = 2; }";

    fn codec(framing: ProtobufFraming) -> Protobuf {
        let dir = tempfile::tempdir().unwrap();
        let common = dir.path().join("common.proto");
        std::fs::write(&common, COMMON).unwrap();
        Protobuf::new(
            &ProtobufOptions {
                proto: Some(PROTO.into()),
                message: None,
                framing,
            },
            &[common],
            None,
        )
        .unwrap()
    }

    fn order() -> Value {
        Value::Object(vec![
            ("id".into(), Value::I64(42)),
            ("state".into(), Value::String("PAID".into())),
            ("note".into(), Value::Null),
            (
                "lines".into(),
                Value::Array(vec![Value::Object(vec![
                    ("sku".into(), Value::String("tea".into())),
                    ("qty".into(), Value::U32(2)),
                ])]),
            ),
            (
                "counts".into(),
                Value::Map([("a".to_string(), Value::I32(1))].into()),
            ),
            (
                "time".into(),
                Value::DateTime(Timestamp {
                    seconds: 1_765_000_000,
                    nanos: 5,
                }),
            ),
            ("discount".into(), Value::F64(0.1)),
            (
                "total".into(),
                Value::Object(vec![
                    ("currency".into(), Value::String("EUR".into())),
                    ("cents".into(), Value::I64(-350)),
                ]),
            ),
            ("raw".into(), Value::Bytes(vec![1, 2])),
        ])
    }

    #[test]
    fn round_trips_plain_and_delimited() {
        let plain = codec(ProtobufFraming::Plain);
        let bytes = plain.encode(&order()).unwrap();
        assert_eq!(plain.decode_all(&bytes).unwrap(), vec![order()]);
        let delimited = codec(ProtobufFraming::Delimited);
        let bytes = delimited
            .encode(&Value::Array(vec![order(), order()]))
            .unwrap();
        assert_eq!(
            delimited.decode_all(&bytes).unwrap(),
            vec![order(), order()]
        );
        // An unset optional and an unset message are null; implicit fields
        // their defaults.
        let empty = plain.decode_all(&[]).unwrap();
        let Value::Object(fields) = &empty[0] else {
            panic!()
        };
        assert_eq!(fields[0], ("id".into(), Value::I64(0)));
        assert_eq!(fields[2], ("note".into(), Value::Null));
        assert_eq!(fields[7], ("total".into(), Value::Null));
    }

    #[test]
    fn refusals() {
        let plain = codec(ProtobufFraming::Plain);
        let Value::Object(mut fields) = order() else {
            panic!()
        };
        fields[1].1 = Value::String("LOST".into());
        let e = plain.encode(&Value::Object(fields.clone())).unwrap_err();
        assert_eq!(
            e.message,
            "state: \"LOST\" isn't a value of shop.Order.State"
        );
        fields[1].1 = Value::String("NEW".into());
        fields.push(("nope".into(), Value::I32(1)));
        let e = plain.encode(&Value::Object(fields)).unwrap_err();
        assert_eq!(e.message, "nope: no such field in shop.Order");
        assert!(plain.decode_all(&[0xFF]).is_err());
        let e = Protobuf::new(
            &ProtobufOptions {
                proto: Some("syntax = \"proto3\"; message A { B b = 1; }".into()),
                ..Default::default()
            },
            &[],
            None,
        )
        .err()
        .unwrap();
        assert!(e.contains("B"), "{e}");
    }

    #[test]
    fn record_fields_from_the_message() {
        use flwrs_plugin::schema::payload::field_type::Enum as T;
        let fields = codec(ProtobufFraming::Plain)
            .record_fields()
            .unwrap()
            .unwrap();
        let types: Vec<(&str, i32)> = fields.iter().map(|f| (f.key.as_str(), f.r#type)).collect();
        assert_eq!(
            types,
            [
                ("id", T::I64 as i32),
                ("state", T::String as i32),
                ("note", T::String as i32),
                ("lines", T::Array as i32),
                ("counts", T::Map as i32),
                ("time", T::Datetime as i32),
                ("discount", T::F64 as i32),
                ("total", T::Object as i32),
                ("raw", T::Bytes as i32),
            ]
        );
        let line = fields[3].nested_type_definition.as_ref().unwrap();
        assert_eq!(line.object_fields.len(), 2);
    }

    #[test]
    fn confluent_message_indexes() {
        assert_eq!(imp::confluent_indexes(&[0]), [0]);
        assert_eq!(imp::confluent_indexes(&[1, 0]), [4, 2, 0]);
    }
}

//! Compiling a [`MappingSpec`] once (in the scene service to validate, in the
//! director when a scene loads) and applying it per event.

use super::path::Path;
use super::value::{self, Value, convertible};
use super::{Codec, MappingMode, MappingSpec, ROOT};
use flwrs_plugin::schema::payload::{
    FieldDefinition, PluginPayload, SchemaDefinition, field_type::Enum as FieldType,
};
use flwrs_plugin::schema::protocol::EventMetadata;
use flwrs_types::codec::Format;
use flwrs_types::digest::{Algorithm, TextEncoding};
use flwrs_types::json;
use std::sync::Arc;

/// A document decoded and fitted to `def` (JSON as constants are; the other
/// formats with their own shaping: CSV cells read as numbers, …).
fn decode(format: &Format, text: &[u8], def: Option<&FieldDefinition>) -> Result<Value, String> {
    match format {
        Format::Json => json::decode(text, def),
        _ => {
            let value = format.decode(text)?;
            match def {
                Some(def) => flwrs_types::codec::shape::shape(value, def, &format.shaping()),
                None => Ok(value),
            }
        }
    }
}

/// A compiled mapping: dot-notation rules, plus Lua rules,
/// `script` and `filter` with the `mapping-lua` feature.
pub(crate) trait Mapping: Send + Sync + std::fmt::Debug {
    /// The payload to send along the edge; `None` = filtered out.
    fn apply(
        &self,
        input: &PluginPayload,
        meta: Option<&EventMetadata>,
    ) -> Result<Option<PluginPayload>, String>;

    /// Its schemas have `BLOB_REF` fields: references may have to become
    /// bytes or text, or bytes references ([`Mapping::apply_with_blobs`]).
    fn uses_blobs(&self) -> bool {
        false
    }

    /// [`Mapping::apply`], turning references into what the target wants
    /// with `io` (blocking: call it off the runtime's workers).
    fn apply_with_blobs(
        &self,
        input: &PluginPayload,
        meta: Option<&EventMetadata>,
        io: &dyn value::BlobIo,
    ) -> Result<Option<PluginPayload>, String> {
        let _ = io;
        self.apply(input, meta)
    }
}

/// An edge without a mapping whose source declares `BLOB_REF` fields its
/// target declares otherwise (`BYTES`, `STRING`): the references are turned
/// into what the target declares, so a plugin sees references only where
/// its schema has them. Nothing else changes. `None`: nothing to convert.
pub(crate) fn blob_pass(schemas: Schemas<'_>) -> Option<Arc<dyn Mapping>> {
    let (source, target) = (schemas.source?, schemas.target?);
    if !value::has_blob_fields(&source.fields)
        || flwrs_plugin::schema::rules::diff(source, target).is_empty()
    {
        return None;
    }
    Some(Arc::new(BlobPass {
        target: target.clone(),
    }))
}

#[derive(Debug)]
struct BlobPass {
    target: SchemaDefinition,
}

impl Mapping for BlobPass {
    fn apply(
        &self,
        input: &PluginPayload,
        _: Option<&EventMetadata>,
    ) -> Result<Option<PluginPayload>, String> {
        Ok(Some(input.clone()))
    }

    fn uses_blobs(&self) -> bool {
        true
    }

    fn apply_with_blobs(
        &self,
        input: &PluginPayload,
        _: Option<&EventMetadata>,
        io: &dyn value::BlobIo,
    ) -> Result<Option<PluginPayload>, String> {
        value::convert_blobs(Value::from_payload(input), &self.target, io)?
            .into_payload()
            .map(Some)
    }
}

/// The payload schemas around an edge, when they're known (a plugin may not
/// be installed, e.g. right after an import).
#[derive(Clone, Copy, Default)]
pub(crate) struct Schemas<'a> {
    /// The source node's `out` schema.
    pub source: Option<&'a SchemaDefinition>,
    /// The target node's `in` schema.
    pub target: Option<&'a SchemaDefinition>,
}

/// Compiles `spec`. Paths are checked against the schemas that are known,
/// constants are converted to their target field's type, and copies must be
/// between convertible types. Returns every problem.
pub(crate) fn compile(
    spec: &MappingSpec,
    schemas: Schemas,
) -> Result<Arc<dyn Mapping>, Vec<String>> {
    let mut errors = vec![];
    let when = match spec
        .when
        .as_ref()
        .map(|w| super::when::compile(w, schemas.source))
    {
        None => None,
        Some(Ok(w)) => Some(w),
        Some(Err(e)) => {
            errors.extend(e);
            None
        }
    };
    let sources: Vec<(usize, &str)> = spec
        .rules
        .iter()
        .flatten()
        .enumerate()
        .filter_map(|(i, r)| Some((i, r.template.as_deref()?)))
        .collect();
    let templates = match super::template::Templates::compile(&sources) {
        Ok(t) => t,
        Err(e) => {
            errors.extend(e);
            Default::default()
        }
    };
    let lua = match LuaParts::compile(spec, schemas) {
        Ok(lua) => lua,
        Err(e) => {
            errors.extend(e);
            return Err(errors);
        }
    };
    let mut rules = vec![];
    for (i, rule) in spec.rules.iter().flatten().enumerate() {
        let label = format!("mapping.rules[{i}]");
        let text_codec = |c: Option<Codec>| c.and_then(Codec::text_encoding);
        if let Some(source) = &rule.source
            && (rule.hash.is_some()
                || text_codec(rule.encode).is_some()
                || text_codec(rule.decode).is_some())
        {
            let op = match (rule.hash, text_codec(rule.encode), text_codec(rule.decode)) {
                (Some(algorithm), encoding, _) => BytesOp::Hash(algorithm, encoding),
                (None, Some(encoding), _) => BytesOp::Encode(encoding),
                (None, None, Some(encoding)) => BytesOp::Decode(encoding),
                (None, None, None) => unreachable!(),
            };
            match compile_bytes(op, source, &rule.target, schemas) {
                Ok(rule) => rules.push(rule),
                Err(e) => errors.push(format!("{label}: {e}")),
            }
            continue;
        }
        if let (Some(codec), Some(source)) = (rule.decode, &rule.source) {
            match compile_decode(codec, source, &rule.target, schemas) {
                Ok(rule) => rules.push(rule),
                Err(e) => errors.push(format!("{label}: {e}")),
            }
            continue;
        }
        if let (Some(codec), Some(source)) = (rule.encode, &rule.source) {
            match compile_encode(codec, source, &rule.target, schemas) {
                Ok(rule) => rules.push(rule),
                Err(e) => errors.push(format!("{label}: {e}")),
            }
            continue;
        }
        let target = match Path::parse(&rule.target) {
            Ok(path) => path,
            Err(e) => {
                errors.push(format!("{label}.target: {e}"));
                continue;
            }
        };
        let target_def = match schemas.target.map(|s| target.resolve(s)).transpose() {
            Ok(def) => def,
            Err(e) => {
                errors.push(format!("{label}.target: {e} (target's input schema)"));
                continue;
            }
        };
        if rule.template.is_some() {
            let as_string = match target_def.map(|d| d.r#type()) {
                None | Some(FieldType::String) => true,
                Some(FieldType::Bytes) => false,
                Some(other) => {
                    errors.push(format!(
                        "{label}: {target} is a {}; a template renders into STRING or BYTES",
                        other.as_str_name()
                    ));
                    continue;
                }
            };
            rules.push(Rule::Template {
                target,
                index: i,
                as_string,
            });
        } else if rule.lua.is_some() {
            match lua.rule_chunk(i) {
                Some(chunk) => rules.push(Rule::Lua {
                    target,
                    target_def: target_def.cloned(),
                    chunk,
                }),
                None => errors.push(format!("{label}.lua: not compiled")),
            }
        } else if rule.delete == Some(true) {
            rules.push(Rule::Delete { target });
        } else if let Some(json) = &rule.value {
            match value::from_json(json, target_def) {
                Ok(value) => rules.push(Rule::Set { target, value }),
                Err(e) => errors.push(format!("{label}.value: {e}")),
            }
        } else if let Some(source) = &rule.source {
            let source = match Path::parse(source) {
                Ok(path) => path,
                Err(e) => {
                    errors.push(format!("{label}.source: {e}"));
                    continue;
                }
            };
            match schemas.source.map(|s| source.resolve(s)).transpose() {
                Err(e) => errors.push(format!("{label}.source: {e} (source's output schema)")),
                Ok(source_def) => {
                    if let (Some(from), Some(to)) = (source_def, target_def)
                        && !convertible(from.r#type(), to.r#type())
                    {
                        errors.push(format!(
                            "{label}: {source} is a {}, which can't become {target} ({})",
                            from.r#type().as_str_name(),
                            to.r#type().as_str_name()
                        ));
                    } else {
                        rules.push(Rule::Copy { source, target });
                    }
                }
            }
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(Arc::new(DotMapping {
        when,
        mode: spec.mode.unwrap_or_default(),
        rules,
        target_schema: schemas.target.cloned(),
        uses_blobs: schemas
            .source
            .is_some_and(|s| value::has_blob_fields(&s.fields))
            || schemas
                .target
                .is_some_and(|s| value::has_blob_fields(&s.fields)),
        lua,
        templates,
    }))
}

/// Where a decoded value goes.
#[derive(Debug)]
enum Output {
    /// The whole output (target `"."`).
    Root,
    Path(Path),
}

/// What an encode rule encodes.
#[derive(Debug)]
enum Input {
    /// The whole input (source `"."`).
    Root,
    Path(Path),
}

/// A decode rule: text at `source` becomes a value shaped by `def`.
fn compile_decode(
    codec: Codec,
    source: &str,
    target: &str,
    schemas: Schemas,
) -> Result<Rule, String> {
    let format = codec.format()?;
    let source = Path::parse(source).map_err(|e| format!("source: {e}"))?;
    if let Some(def) = schemas
        .source
        .map(|s| source.resolve(s))
        .transpose()
        .map_err(|e| format!("source: {e} (source's output schema)"))?
    {
        match def.r#type() {
            FieldType::Bytes => {}
            FieldType::String if !codec.is_binary() => {}
            FieldType::String => {
                return Err(format!(
                    "{source} is a STRING; {} is binary, decoded from BYTES",
                    codec.name()
                ));
            }
            other => {
                return Err(format!(
                    "{source} is a {}; only BYTES or STRING can be decoded",
                    other.as_str_name()
                ));
            }
        }
    }
    if codec == Codec::Csv && target == ROOT {
        return Err(
            "csv decodes to a list of rows: decode it into an ARRAY field, not \".\"".into(),
        );
    }
    let (target, def) = if target == ROOT {
        let def = schemas.target.map(|s| FieldDefinition {
            r#type: FieldType::Object as i32,
            object_fields: s.fields.clone(),
            ..Default::default()
        });
        (Output::Root, def)
    } else {
        let path = Path::parse(target).map_err(|e| format!("target: {e}"))?;
        let def = schemas
            .target
            .map(|s| path.resolve(s))
            .transpose()
            .map_err(|e| format!("target: {e} (target's input schema)"))?
            .cloned();
        (Output::Path(path), def)
    };
    if codec == Codec::Csv
        && let Some(def) = &def
        && def.r#type() != FieldType::Array
    {
        return Err(format!(
            "target: a {}; csv decodes to a list of rows (an ARRAY)",
            def.r#type().as_str_name()
        ));
    }
    Ok(Rule::Decode {
        source,
        target,
        def,
        format,
    })
}

/// An encode rule: the value at `source` becomes text at `target`.
fn compile_encode(
    codec: Codec,
    source: &str,
    target: &str,
    schemas: Schemas,
) -> Result<Rule, String> {
    let format = codec.format()?;
    let source = if source == ROOT {
        Input::Root
    } else {
        let path = Path::parse(source).map_err(|e| format!("source: {e}"))?;
        if let Some(schema) = schemas.source {
            path.resolve(schema)
                .map_err(|e| format!("source: {e} (source's output schema)"))?;
        }
        Input::Path(path)
    };
    let path = Path::parse(target).map_err(|e| format!("target: {e}"))?;
    let def = schemas
        .target
        .map(|s| path.resolve(s))
        .transpose()
        .map_err(|e| format!("target: {e} (target's input schema)"))?;
    let as_string = match def.map(|d| d.r#type()) {
        None | Some(FieldType::Bytes) => false,
        Some(FieldType::String) if !codec.is_binary() => true,
        Some(FieldType::String) => {
            return Err(format!(
                "{path} is a STRING; {} is binary, encoded into BYTES",
                codec.name()
            ));
        }
        Some(other) => {
            return Err(format!(
                "{path} is a {}; encoded text goes into BYTES or STRING",
                other.as_str_name()
            ));
        }
    };
    Ok(Rule::Encode {
        source,
        target: path,
        as_string,
        format,
    })
}

/// A rule on the source's bytes: hashed, or written as text, or read
/// back from text.
#[derive(Debug, Clone, Copy)]
enum BytesOp {
    /// A digest, written as the text encoding if given.
    Hash(Algorithm, Option<TextEncoding>),
    Encode(TextEncoding),
    Decode(TextEncoding),
}

/// What a bytes rule writes.
#[derive(Debug, Clone, Copy)]
enum BytesOut {
    /// A STRING of this text encoding.
    Text(TextEncoding),
    /// The same text, as BYTES.
    TextBytes(TextEncoding),
    /// The bytes themselves.
    Raw,
    /// The bytes as a STRING (they must be UTF-8).
    Utf8,
    /// A checksum as an integer of this type.
    Number(FieldType),
}

fn compile_bytes(
    op: BytesOp,
    source: &str,
    target: &str,
    schemas: Schemas,
) -> Result<Rule, String> {
    let source = if source == ROOT {
        if !matches!(op, BytesOp::Hash(..)) {
            return Err("source \".\" (the whole input) can be hashed, not written as text".into());
        }
        Input::Root
    } else {
        let path = Path::parse(source).map_err(|e| format!("source: {e}"))?;
        if let Some(def) = schemas
            .source
            .map(|s| path.resolve(s))
            .transpose()
            .map_err(|e| format!("source: {e} (source's output schema)"))?
            && !matches!(op, BytesOp::Hash(..))
            && !matches!(def.r#type(), FieldType::Bytes | FieldType::String)
        {
            return Err(format!(
                "{path} is a {}; only BYTES or STRING can be {}",
                def.r#type().as_str_name(),
                match op {
                    BytesOp::Decode(_) => "decoded",
                    _ => "encoded",
                }
            ));
        }
        Input::Path(path)
    };
    if target == ROOT {
        return Err("target \".\": this rule writes a field".into());
    }
    let path = Path::parse(target).map_err(|e| format!("target: {e}"))?;
    let def = schemas
        .target
        .map(|s| path.resolve(s))
        .transpose()
        .map_err(|e| format!("target: {e} (target's input schema)"))?;
    let target_type = def.map(|d| d.r#type());
    let refuse = |what: &str| {
        Err(format!(
            "{path} is a {}; {what}",
            target_type.map_or("?", |t| t.as_str_name())
        ))
    };
    let out = match (op, target_type) {
        (BytesOp::Hash(_, Some(e)) | BytesOp::Encode(e), None | Some(FieldType::String)) => {
            BytesOut::Text(e)
        }
        (BytesOp::Hash(_, Some(e)) | BytesOp::Encode(e), Some(FieldType::Bytes)) => {
            BytesOut::TextBytes(e)
        }
        (BytesOp::Hash(_, Some(_)) | BytesOp::Encode(_), _) => {
            return refuse("text goes into STRING or BYTES");
        }
        (BytesOp::Hash(_, None), None | Some(FieldType::String)) => {
            BytesOut::Text(TextEncoding::Hex)
        }
        (BytesOp::Hash(_, None), Some(FieldType::Bytes)) => BytesOut::Raw,
        (BytesOp::Hash(a, None), Some(t @ (FieldType::U32 | FieldType::U64 | FieldType::I64))) => {
            match (a.number_bits(), t) {
                (None, _) => {
                    return refuse(&format!(
                        "{} is a hash, not a checksum: it goes into STRING or BYTES",
                        a.name()
                    ));
                }
                (Some(64), FieldType::U32 | FieldType::I64) => {
                    return refuse(&format!("{} is 64 bits: use a U64", a.name()));
                }
                _ => BytesOut::Number(t),
            }
        }
        (BytesOp::Hash(..), _) => return refuse("a digest goes into STRING, BYTES or an integer"),
        (BytesOp::Decode(_), None | Some(FieldType::Bytes)) => BytesOut::Raw,
        (BytesOp::Decode(_), Some(FieldType::String)) => BytesOut::Utf8,
        (BytesOp::Decode(_), _) => return refuse("decoded bytes go into BYTES or STRING"),
    };
    Ok(Rule::Bytes {
        source,
        target: path,
        op,
        out,
    })
}

/// A value's bytes for a hash: BYTES as they are, STRING as UTF-8,
/// anything else its JSON text.
fn bytes_of(value: &Value) -> Result<std::borrow::Cow<'_, [u8]>, String> {
    use std::borrow::Cow;
    Ok(match value {
        Value::Bytes(b) => Cow::Borrowed(b),
        Value::String(s) => Cow::Borrowed(s.as_bytes()),
        other => Cow::Owned(json::encode(other)?.into_bytes()),
    })
}

impl BytesOp {
    fn apply(self, value: &Value, out: BytesOut) -> Result<Value, String> {
        let bytes = match (self, value) {
            (BytesOp::Hash(a, _), v) => {
                let data = bytes_of(v)?;
                if let BytesOut::Number(t) = out {
                    let n = a.number(&data).unwrap_or_default();
                    return Ok(match t {
                        FieldType::U32 => Value::U32(n as u32),
                        FieldType::I64 => Value::I64(n as i64),
                        _ => Value::U64(n),
                    });
                }
                a.digest(&data)
            }
            (BytesOp::Encode(_), Value::Bytes(b)) => b.clone(),
            (BytesOp::Encode(_), Value::String(s)) => s.as_bytes().to_vec(),
            (BytesOp::Decode(e), Value::String(s)) => e.decode(s.as_bytes())?,
            (BytesOp::Decode(e), Value::Bytes(b)) => e.decode(b)?,
            (_, other) => {
                return Err(format!("a {} isn't BYTES or STRING", other.type_name()));
            }
        };
        Ok(match out {
            BytesOut::Text(e) => Value::String(e.encode(&bytes)),
            BytesOut::TextBytes(e) => Value::Bytes(e.encode(&bytes).into_bytes()),
            BytesOut::Raw => Value::Bytes(bytes),
            BytesOut::Utf8 => Value::String(
                String::from_utf8(bytes).map_err(|_| "the decoded bytes aren't UTF-8 text")?,
            ),
            BytesOut::Number(_) => unreachable!("numbers are hashes"),
        })
    }
}

#[derive(Debug)]
enum Rule {
    /// The source's bytes hashed, encoded as text or decoded from it.
    Bytes {
        source: Input,
        target: Path,
        op: BytesOp,
        out: BytesOut,
    },
    Copy {
        source: Path,
        target: Path,
    },
    /// A document at `source` → a value (shaped by `def`) at `target`.
    Decode {
        source: Path,
        target: Output,
        def: Option<FieldDefinition>,
        format: Format,
    },
    /// The value at `source` → a document at `target` (STRING, else BYTES).
    Encode {
        source: Input,
        target: Path,
        as_string: bool,
        format: Format,
    },
    Set {
        target: Path,
        value: Value,
    },
    Delete {
        target: Path,
    },
    /// Rule `index`'s template, rendered into `target` (STRING, else BYTES).
    #[cfg_attr(not(feature = "mapping-template"), allow(dead_code))]
    Template {
        target: Path,
        index: usize,
        as_string: bool,
    },
    /// The chunk's result goes to `target`; `nil` removes it.
    #[cfg_attr(not(feature = "mapping-lua"), allow(dead_code))]
    Lua {
        target: Path,
        target_def: Option<flwrs_plugin::schema::payload::FieldDefinition>,
        chunk: LuaChunkRef,
    },
}

#[derive(Debug)]
struct DotMapping {
    when: Option<super::when::When>,
    mode: MappingMode,
    rules: Vec<Rule>,
    /// The output is shaped to it (lossless conversions; undeclared fields dropped).
    target_schema: Option<SchemaDefinition>,
    /// Either schema has BLOB_REF fields.
    uses_blobs: bool,
    lua: LuaParts,
    templates: super::template::Templates,
}

impl Mapping for DotMapping {
    fn apply(
        &self,
        input: &PluginPayload,
        meta: Option<&EventMetadata>,
    ) -> Result<Option<PluginPayload>, String> {
        self.run(input, meta, None)
    }

    fn uses_blobs(&self) -> bool {
        self.uses_blobs
    }

    fn apply_with_blobs(
        &self,
        input: &PluginPayload,
        meta: Option<&EventMetadata>,
        io: &dyn value::BlobIo,
    ) -> Result<Option<PluginPayload>, String> {
        self.run(input, meta, Some(io))
    }
}

impl DotMapping {
    /// The output shaped to the target's schema (references converted first,
    /// given `io`).
    fn shape(&self, out: Value, io: Option<&dyn value::BlobIo>) -> Result<Value, String> {
        match &self.target_schema {
            Some(schema) => {
                let out = match io {
                    Some(io) => value::convert_blobs(out, schema, io)?,
                    None => out,
                };
                value::coerce_payload(out, schema)
            }
            None => Ok(out),
        }
    }

    fn run(
        &self,
        input: &PluginPayload,
        meta: Option<&EventMetadata>,
        io: Option<&dyn value::BlobIo>,
    ) -> Result<Option<PluginPayload>, String> {
        let input = Value::from_payload(input);
        if let Some(when) = &self.when
            && !when.holds(&input)
        {
            return Ok(None);
        }
        if !self.lua.filter(&input, meta)? {
            return Ok(None);
        }
        if let Some(scripted) = self.lua.script(&input, meta, self.target_schema.as_ref()) {
            let Some(out) = scripted? else {
                return Ok(None); // `return nil` drops the event on this edge
            };
            return self.shape(out, io)?.into_payload().map(Some);
        }
        let mut out = match self.mode {
            MappingMode::Merge => input.clone(),
            MappingMode::Replace => Value::Object(vec![]),
        };
        for rule in &self.rules {
            match rule {
                // Sources read the input, not the output so far. A source
                // that isn't there leaves the target alone.
                Rule::Bytes {
                    source,
                    target,
                    op,
                    out: kind,
                } => {
                    let found = match source {
                        Input::Root => &input,
                        Input::Path(path) => match path.get(&input) {
                            None | Some(Value::Null) => continue,
                            Some(found) => found,
                        },
                    };
                    let value = op.apply(found, *kind).map_err(|e| match source {
                        Input::Root => format!("{target}: {e}"),
                        Input::Path(path) => format!("{path}: {e}"),
                    })?;
                    target.set(&mut out, value)?;
                }
                Rule::Copy { source, target } => {
                    if let Some(found) = source.get(&input) {
                        target.set(&mut out, found.clone())?;
                    }
                }
                Rule::Decode {
                    source,
                    target,
                    def,
                    format,
                } => {
                    let text = match source.get(&input) {
                        None | Some(Value::Null) => continue,
                        Some(Value::String(s)) => s.as_bytes(),
                        Some(Value::Bytes(b)) => b.as_slice(),
                        Some(other) => {
                            return Err(format!(
                                "{source}: a {} isn't a {} document",
                                other.type_name(),
                                format.name()
                            ));
                        }
                    };
                    let decoded =
                        decode(format, text, def.as_ref()).map_err(|e| format!("{source}: {e}"))?;
                    match target {
                        Output::Root => match decoded {
                            Value::Object(_) => out = decoded,
                            other => {
                                return Err(format!(
                                    "{source}: the {} document is a {}, but the whole output must be an object",
                                    format.name(),
                                    other.type_name()
                                ));
                            }
                        },
                        Output::Path(path) => path.set(&mut out, decoded)?,
                    }
                }
                Rule::Encode {
                    source,
                    target,
                    as_string,
                    format,
                } => {
                    let found = match source {
                        Input::Root => &input,
                        Input::Path(path) => match path.get(&input) {
                            Some(found) => found,
                            None => continue,
                        },
                    };
                    let bytes = format.encode(found).map_err(|e| format!("{target}: {e}"))?;
                    let text = if *as_string {
                        Value::String(String::from_utf8(bytes).map_err(|_| {
                            format!("{target}: the {} document isn't UTF-8 text", format.name())
                        })?)
                    } else {
                        Value::Bytes(bytes)
                    };
                    target.set(&mut out, text)?;
                }
                Rule::Set { target, value } => target.set(&mut out, value.clone())?,
                Rule::Delete { target } => {
                    target.delete(&mut out);
                }
                Rule::Template {
                    target,
                    index,
                    as_string,
                } => {
                    let text = self
                        .templates
                        .render(*index, &input, meta)
                        .map_err(|e| format!("{target}: {e}"))?;
                    let text = if *as_string {
                        Value::String(text)
                    } else {
                        Value::Bytes(text.into_bytes())
                    };
                    target.set(&mut out, text)?;
                }
                Rule::Lua {
                    target,
                    target_def,
                    chunk,
                } => {
                    let result = self
                        .lua
                        .rule(chunk, &input, meta, target_def.as_ref())
                        .map_err(|e| format!("{target}: {e}"))?;
                    if result == Value::Null {
                        // nil removes the field, like `delete`.
                        target.delete(&mut out);
                    } else {
                        target.set(&mut out, result)?;
                    }
                }
            }
        }
        self.shape(out, io)?.into_payload().map(Some)
    }
}

// --- the Lua parts of a mapping, or their absence ---

#[cfg(feature = "mapping-lua")]
type LuaChunkRef = super::lua::Chunk;
#[cfg(not(feature = "mapping-lua"))]
type LuaChunkRef = ();

/// A mapping's Lua state and chunks (empty when it has no Lua).
#[derive(Debug, Default)]
struct LuaParts {
    #[cfg(feature = "mapping-lua")]
    runtime: Option<super::lua::Runtime>,
    #[cfg(feature = "mapping-lua")]
    filter: Option<super::lua::Chunk>,
    #[cfg(feature = "mapping-lua")]
    script: Option<super::lua::Chunk>,
    #[cfg(feature = "mapping-lua")]
    rules: Vec<Option<super::lua::Chunk>>,
}

#[cfg(not(feature = "mapping-lua"))]
impl LuaParts {
    fn compile(spec: &MappingSpec, _schemas: Schemas) -> Result<Self, Vec<String>> {
        if spec.uses_lua() {
            return Err(vec![
                "mapping uses Lua, but this server was built without Lua support (the mapping-lua feature)".into(),
            ]);
        }
        Ok(Self::default())
    }

    fn rule_chunk(&self, _rule: usize) -> Option<LuaChunkRef> {
        None
    }

    fn filter(&self, _input: &Value, _meta: Option<&EventMetadata>) -> Result<bool, String> {
        Ok(true)
    }

    fn script(
        &self,
        _input: &Value,
        _meta: Option<&EventMetadata>,
        _schema: Option<&SchemaDefinition>,
    ) -> Option<Result<Option<Value>, String>> {
        None
    }

    fn rule(
        &self,
        _chunk: &LuaChunkRef,
        _input: &Value,
        _meta: Option<&EventMetadata>,
        _def: Option<&flwrs_plugin::schema::payload::FieldDefinition>,
    ) -> Result<Value, String> {
        Err("no Lua support".into())
    }
}

#[cfg(feature = "mapping-lua")]
impl LuaParts {
    /// Creates the edge's Lua state (only if the mapping has Lua) and
    /// compiles every chunk; returns every syntax error.
    fn compile(spec: &MappingSpec, _schemas: Schemas) -> Result<Self, Vec<String>> {
        use super::lua::{Limits, Runtime};
        if !spec.uses_lua() {
            return Ok(Self::default());
        }
        let defaults = Limits::default();
        let limits = spec.lua.as_ref().map_or(defaults, |l| Limits {
            max_instructions: l.max_instructions.unwrap_or(defaults.max_instructions),
            timeout: l
                .timeout_ms
                .map_or(defaults.timeout, std::time::Duration::from_millis),
            max_memory_bytes: l.max_memory_bytes.unwrap_or(defaults.max_memory_bytes),
        });
        let runtime = Runtime::new(limits).map_err(|e| vec![e])?;
        let mut errors = vec![];
        let mut compile = |label: &str, code: &str| match runtime.chunk(label, code) {
            Ok(chunk) => Some(chunk),
            Err(e) => {
                errors.push(format!("{label}.lua: {e}"));
                None
            }
        };
        let filter = spec
            .filter
            .as_ref()
            .and_then(|f| compile("mapping.filter", &f.lua));
        let script = spec
            .script
            .as_ref()
            .and_then(|s| compile("mapping.script", &s.lua));
        let rules = spec
            .rules
            .iter()
            .flatten()
            .enumerate()
            .map(|(i, r)| {
                r.lua
                    .as_ref()
                    .and_then(|code| compile(&format!("mapping.rules[{i}]"), code))
            })
            .collect();
        if !errors.is_empty() {
            return Err(errors);
        }
        Ok(Self {
            runtime: Some(runtime),
            filter,
            script,
            rules,
        })
    }

    fn rule_chunk(&self, rule: usize) -> Option<LuaChunkRef> {
        self.rules.get(rule).cloned().flatten()
    }

    fn runtime(&self) -> &super::lua::Runtime {
        self.runtime.as_ref().expect("chunks imply a runtime")
    }

    /// Whether the event goes along the edge (no filter: yes).
    fn filter(&self, input: &Value, meta: Option<&EventMetadata>) -> Result<bool, String> {
        match &self.filter {
            None => Ok(true),
            Some(chunk) => self
                .runtime()
                .call(chunk, input, meta)
                .map(|v| super::lua::truthy(&v))
                .map_err(|e| format!("filter: {e}")),
        }
    }

    /// The script's output, if the mapping is a script; `Ok(None)` = dropped.
    fn script(
        &self,
        input: &Value,
        meta: Option<&EventMetadata>,
        schema: Option<&SchemaDefinition>,
    ) -> Option<Result<Option<Value>, String>> {
        let chunk = self.script.as_ref()?;
        Some(
            self.runtime()
                .call(chunk, input, meta)
                .and_then(|result| {
                    if result.is_nil() {
                        Ok(None)
                    } else {
                        super::lua::payload_from_lua(result, schema).map(Some)
                    }
                })
                .map_err(|e| format!("script: {e}")),
        )
    }

    fn rule(
        &self,
        chunk: &LuaChunkRef,
        input: &Value,
        meta: Option<&EventMetadata>,
        def: Option<&flwrs_plugin::schema::payload::FieldDefinition>,
    ) -> Result<Value, String> {
        let result = self.runtime().call(chunk, input, meta)?;
        super::lua::from_lua(result, def)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flwrs_plugin::schema::payload::{Field, FieldValue, field_value::Value as Pb};
    use flwrs_plugin::schema::rules::parse_json;
    use serde_json::json;

    /// One blob, `hello`, read by any id; writes refused.
    struct OneBlob;

    impl value::BlobIo for OneBlob {
        fn fetch(&self, _: &flwrs_plugin::schema::payload::BlobRef) -> Result<Vec<u8>, String> {
            Ok(b"hello".to_vec())
        }
        fn put(
            &self,
            _: Vec<u8>,
            _: &str,
        ) -> Result<flwrs_plugin::schema::payload::BlobRef, String> {
            Err("no writes".into())
        }
    }

    #[test]
    fn unmapped_edges_turn_references_into_what_the_target_declares() {
        let source = parse_json(
            r#"{"fields": [{"key": "doc", "type": "BLOB_REF"}, {"key": "n", "type": "I32"}]}"#,
        )
        .unwrap();
        let bytes = parse_json(
            r#"{"fields": [{"key": "doc", "type": "BYTES"}, {"key": "n", "type": "I32"}]}"#,
        )
        .unwrap();
        let plain = parse_json(r#"{"fields": [{"key": "n", "type": "I32"}]}"#).unwrap();
        let pass = |source, target| {
            blob_pass(Schemas {
                source: Some(source),
                target: Some(target),
            })
        };
        // Nothing to do: the same schema, no references, or unknown schemas.
        assert!(pass(&source, &source).is_none());
        assert!(pass(&plain, &bytes).is_none());
        assert!(blob_pass(Schemas::default()).is_none());
        let pass = pass(&source, &bytes).unwrap();
        assert!(pass.uses_blobs());
        let input = PluginPayload {
            fields: vec![
                field(
                    "doc",
                    Pb::BlobRef(flwrs_plugin::schema::payload::BlobRef {
                        id: "a".into(),
                        size: 5,
                        ..Default::default()
                    }),
                ),
                field("n", Pb::I32(7)),
            ],
        };
        let out = pass
            .apply_with_blobs(&input, None, &OneBlob)
            .unwrap()
            .unwrap();
        assert_eq!(
            out.fields[0].value,
            Some(FieldValue {
                value: Some(Pb::Bytes(b"hello".to_vec()))
            })
        );
        assert_eq!(out.fields[1], input.fields[1]);
    }

    /// A target that takes blobs (as the MQTT sink's `payload_blob`): the
    /// store is asked for only by an event that has something to convert.
    #[test]
    fn the_blob_store_is_only_asked_when_a_value_needs_it() {
        use crate::modules::blobs::NoIo;
        let target = parse_json(
            r#"{"fields": [{"key": "payload", "type": "BYTES"}, {"key": "payload_blob", "type": "BLOB_REF"}]}"#,
        )
        .unwrap();
        let mapping = |rules| {
            compile(
                &spec(json!({"mode": "replace", "rules": rules})),
                Schemas {
                    source: None,
                    target: Some(&target),
                },
            )
            .unwrap()
        };
        let input = PluginPayload {
            fields: vec![field("body", Pb::Bytes(b"hi".to_vec()))],
        };
        let plain = mapping(json!([{"target": "payload", "source": "body"}]));
        assert!(plain.uses_blobs(), "the schema has a blob field");
        let io = NoIo::default();
        let out = plain.apply_with_blobs(&input, None, &io).unwrap().unwrap();
        assert!(!io.asked());
        assert_eq!(out, plain.apply(&input, None).unwrap().unwrap());
        // Bytes for the blob field: a new blob.
        let blob = mapping(json!([{"target": "payload_blob", "source": "body"}]));
        let io = NoIo::default();
        assert!(blob.apply_with_blobs(&input, None, &io).is_err());
        assert!(io.asked());
    }

    fn spec(json: serde_json::Value) -> MappingSpec {
        MappingSpec::parse(&json).unwrap().unwrap()
    }

    fn source_schema() -> SchemaDefinition {
        parse_json(
            r#"{"fields": [
                {"key": "endpoint", "type": "STRING"},
                {"key": "count", "type": "I32"},
                {"key": "readings", "type": "ARRAY", "nested_type_definition": {"type": "OBJECT", "object_fields": [{"key": "value", "type": "F64"}]}},
                {"key": "debug", "type": "STRING"}
            ]}"#,
        )
        .unwrap()
    }

    fn target_schema() -> SchemaDefinition {
        parse_json(
            r#"{"fields": [
                {"key": "url", "type": "STRING"},
                {"key": "method", "type": "STRING"},
                {"key": "total", "type": "I64"},
                {"key": "first", "type": "F64"},
                {"key": "headers", "type": "MAP", "nested_type_definition": {"type": "ARRAY", "nested_type_definition": {"type": "STRING"}}},
                {"key": "debug", "type": "STRING"}
            ]}"#,
        )
        .unwrap()
    }

    fn field(key: &str, value: Pb) -> Field {
        Field {
            key: key.into(),
            value: Some(FieldValue { value: Some(value) }),
        }
    }

    fn input() -> PluginPayload {
        let reading = |v: f64| FieldValue {
            value: Some(Pb::Object(flwrs_plugin::schema::payload::MapValue {
                value: [(
                    "value".to_string(),
                    FieldValue {
                        value: Some(Pb::F64(v)),
                    },
                )]
                .into(),
            })),
        };
        PluginPayload {
            fields: vec![
                field("endpoint", Pb::String("http://x".into())),
                field("count", Pb::I32(3)),
                field(
                    "readings",
                    Pb::Array(flwrs_plugin::schema::payload::ArrayValue {
                        value: vec![reading(1.5), reading(2.5)],
                    }),
                ),
                field("debug", Pb::String("noisy".into())),
            ],
        }
    }

    fn get(payload: &PluginPayload, key: &str) -> Option<Value> {
        Path::parse(key)
            .unwrap()
            .get(&Value::from_payload(payload))
            .cloned()
    }

    #[test]
    fn the_plan_example_maps_and_shapes_the_output() {
        let (s, t) = (source_schema(), target_schema());
        let mapping = compile(
            &spec(json!({"mode": "merge", "rules": [
                {"target": "url", "source": "endpoint"},
                {"target": "method", "value": "POST"},
                {"target": "headers.content-type", "value": ["application/json"]},
                {"target": "total", "source": "count"},
                {"target": "first", "source": "readings[0].value"},
                {"target": "debug", "delete": true}
            ]})),
            Schemas {
                source: Some(&s),
                target: Some(&t),
            },
        )
        .unwrap();
        let out = mapping.apply(&input(), None).unwrap().unwrap();
        assert_eq!(get(&out, "url"), Some(Value::String("http://x".into())));
        assert_eq!(get(&out, "method"), Some(Value::String("POST".into())));
        assert_eq!(
            get(&out, "total"),
            Some(Value::I64(3)),
            "I32 coerced to the target's I64"
        );
        assert_eq!(get(&out, "first"), Some(Value::F64(1.5)));
        assert_eq!(
            get(&out, r#"headers["content-type"][0]"#),
            Some(Value::String("application/json".into()))
        );
        assert_eq!(get(&out, "debug"), None, "deleted");
        assert_eq!(
            get(&out, "endpoint"),
            None,
            "merged, but not in the target schema: dropped"
        );
    }

    #[test]
    fn replace_starts_empty_and_missing_sources_are_skipped() {
        let mapping = compile(
            &spec(json!({"mode": "replace", "rules": [
                {"target": "a", "source": "endpoint"},
                {"target": "b", "source": "nope"}
            ]})),
            Schemas::default(),
        )
        .unwrap();
        let out = mapping.apply(&input(), None).unwrap().unwrap();
        assert_eq!(out.fields.len(), 1);
        assert_eq!(get(&out, "a"), Some(Value::String("http://x".into())));
    }

    #[test]
    fn config_time_checks_against_the_schemas() {
        let (s, t) = (source_schema(), target_schema());
        let errors = compile(
            &spec(json!({"rules": [
                {"target": "nope", "value": 1},
                {"target": "url", "source": "missing"},
                {"target": "url", "source": "count"},
                {"target": "total", "value": "not a number"},
                {"target": "url.x", "value": "y"}
            ]})),
            Schemas {
                source: Some(&s),
                target: Some(&t),
            },
        )
        .unwrap_err();
        assert_eq!(errors.len(), 5, "{errors:?}");
        assert!(
            errors[0].contains("no field \"nope\"") && errors[0].contains("target's input schema")
        );
        assert!(
            errors[1].contains("no field \"missing\"")
                && errors[1].contains("source's output schema")
        );
        assert!(errors[2].contains("count is a I32, which can't become url (STRING)"));
        assert!(errors[3].contains("can't be a I64"));
        assert!(errors[4].contains("url is a STRING"));
        // Without schemas only the syntax is checked.
        assert!(
            compile(
                &spec(json!({"rules": [{"target": "nope", "source": "missing"}]})),
                Schemas::default()
            )
            .is_ok()
        );
    }

    #[test]
    fn run_time_errors_skip_the_event() {
        let t = target_schema();
        // An I64 above I32's range... into a STRING target can't be coerced.
        let mapping = compile(
            &spec(json!({"rules": [{"target": "url", "source": "count"}]})),
            Schemas {
                source: None,
                target: Some(&t),
            },
        )
        .unwrap();
        let err = mapping.apply(&input(), None).unwrap_err();
        assert!(err.contains("url: expected STRING, got I32"), "{err}");
    }

    #[cfg(not(feature = "mapping-lua"))]
    #[test]
    fn a_build_without_lua_refuses_lua_mappings() {
        for lua in [
            json!({"rules": [{"target": "a", "lua": "return 1"}]}),
            json!({"script": {"lua": "return payload"}}),
            json!({"filter": {"lua": "return true"}}),
        ] {
            let errors = compile(&spec(lua), Schemas::default()).unwrap_err();
            assert!(
                errors[0].contains("built without Lua support"),
                "{errors:?}"
            );
        }
    }

    fn body_schema() -> SchemaDefinition {
        parse_json(
            r#"{"fields": [
                {"key": "body", "type": "BYTES"},
                {"key": "topic", "type": "STRING"}
            ]}"#,
        )
        .unwrap()
    }

    fn reading_schema() -> SchemaDefinition {
        parse_json(
            r#"{"fields": [
                {"key": "device", "type": "STRING"},
                {"key": "temp", "type": "F64"},
                {"key": "count", "type": "U64"}
            ]}"#,
        )
        .unwrap()
    }

    fn body(text: &str) -> PluginPayload {
        Value::Object(vec![
            ("body".into(), Value::Bytes(text.as_bytes().to_vec())),
            ("topic".into(), Value::String("t".into())),
        ])
        .into_payload()
        .unwrap()
    }

    fn apply(mapping: &Arc<dyn Mapping>, input: &PluginPayload) -> Result<Value, String> {
        mapping
            .apply(input, None)
            .map(|p| Value::from_payload(&p.expect("not filtered")))
    }

    #[test]
    fn decodes_json_bodies() {
        let (from, to) = (body_schema(), reading_schema());
        let schemas = Schemas {
            source: Some(&from),
            target: Some(&to),
        };
        // the whole body becomes the output
        let whole = compile(
            &spec(json!({"mode": "replace", "rules": [{"target": ".", "source": "body", "decode": "json"}]})),
            schemas,
        )
        .unwrap();
        let out = apply(
            &whole,
            &body(r#"{"device": "d1", "temp": 21.5, "count": 3, "extra": 1}"#),
        );
        assert_eq!(
            out,
            Ok(Value::Object(vec![
                ("device".into(), Value::String("d1".into())),
                ("temp".into(), Value::F64(21.5)),
                ("count".into(), Value::U64(3)),
            ]))
        );
        // bad JSON, or the wrong shape: a mapping error
        assert!(
            apply(&whole, &body("{nope"))
                .unwrap_err()
                .contains("body: not JSON")
        );
        let e = apply(&whole, &body("[1]")).unwrap_err();
        assert!(e.contains("can't be a OBJECT"), "{e}");
        assert!(apply(&whole, &body(r#"{"temp": "warm"}"#)).is_err());
        // into one field
        let one = compile(
            &spec(json!({"mode": "replace", "rules": [
                {"target": "device", "source": "topic"},
                {"target": "temp", "source": "body", "decode": "json"}
            ]})),
            schemas,
        )
        .unwrap();
        let out = apply(&one, &body("19")).unwrap();
        assert_eq!(
            out,
            Value::Object(vec![
                ("device".into(), Value::String("t".into())),
                ("temp".into(), Value::F64(19.0))
            ])
        );
    }

    #[test]
    fn encodes_values_as_json() {
        let (from, to) = (reading_schema(), body_schema());
        let schemas = Schemas {
            source: Some(&from),
            target: Some(&to),
        };
        let mapping = compile(
            &spec(json!({"mode": "replace", "rules": [
                {"target": "body", "source": ".", "encode": "json"},
                {"target": "topic", "source": "device", "encode": "json"}
            ]})),
            schemas,
        )
        .unwrap();
        let input = Value::Object(vec![
            ("device".into(), Value::String("d1".into())),
            ("temp".into(), Value::F64(21.5)),
            ("count".into(), Value::U64(u64::MAX)),
        ])
        .into_payload()
        .unwrap();
        let Value::Object(out) = apply(&mapping, &input).unwrap() else {
            panic!()
        };
        let Value::Bytes(text) = &out[0].1 else {
            panic!("{out:?}")
        };
        let json: serde_json::Value = serde_json::from_slice(text).unwrap();
        assert_eq!(
            json,
            json!({"device": "d1", "temp": 21.5, "count": 18446744073709551615u64})
        );
        assert_eq!(out[1].1, Value::String("\"d1\"".into()));
    }

    #[test]
    fn hashes_and_text_encodings() {
        let from = body_schema();
        let to = parse_json(
            r#"{"fields": [
                {"key": "hex", "type": "STRING"}, {"key": "b64", "type": "STRING"},
                {"key": "raw", "type": "BYTES"}, {"key": "crc", "type": "U32"},
                {"key": "xx", "type": "U64"}, {"key": "whole", "type": "STRING"},
                {"key": "text", "type": "STRING"}, {"key": "back", "type": "BYTES"}
            ]}"#,
        )
        .unwrap();
        let schemas = Schemas {
            source: Some(&from),
            target: Some(&to),
        };
        let m = compile(
            &spec(json!({"mode": "replace", "rules": [
                {"target": "hex", "source": "body", "hash": "sha256"},
                {"target": "b64", "source": "body", "hash": "sha256", "encode": "base64"},
                {"target": "raw", "source": "body", "hash": "sha256"},
                {"target": "crc", "source": "body", "hash": "crc32"},
                {"target": "xx", "source": "body", "hash": "xxh64"},
                {"target": "whole", "source": ".", "hash": "sha256"},
                {"target": "text", "source": "body", "encode": "base64url"},
                {"target": "back", "source": "topic", "decode": "hex"}
            ]})),
            schemas,
        )
        .unwrap();
        let input = Value::Object(vec![
            ("body".into(), Value::Bytes(b"abc".to_vec())),
            ("topic".into(), Value::String("FBff".into())),
        ]);
        let out = apply(&m, &input.clone().into_payload().unwrap()).unwrap();
        let get = |k: &str| Path::parse(k).unwrap().get(&out).cloned().unwrap();
        let sha = flwrs_types::digest::Algorithm::Sha256.digest(b"abc");
        assert_eq!(
            get("hex"),
            Value::String(
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into()
            )
        );
        assert_eq!(get("b64"), Value::String(TextEncoding::Base64.encode(&sha)));
        assert_eq!(get("raw"), Value::Bytes(sha));
        assert_eq!(
            get("crc"),
            Value::U32(Algorithm::Crc32.number(b"abc").unwrap() as u32)
        );
        assert_eq!(
            get("xx"),
            Value::U64(Algorithm::Xxh64.number(b"abc").unwrap())
        );
        // The whole input is hashed as its JSON text.
        let text = json::encode(&input).unwrap();
        assert_eq!(
            get("whole"),
            Value::String(TextEncoding::Hex.encode(&Algorithm::Sha256.digest(text.as_bytes())))
        );
        assert_eq!(get("text"), Value::String("YWJj".into()));
        assert_eq!(get("back"), Value::Bytes(vec![0xfb, 0xff]));
        // Bad text is a mapping error; a missing source a no-op.
        let bad = Value::Object(vec![("topic".into(), Value::String("xyz".into()))]);
        assert!(
            apply(&m, &bad.into_payload().unwrap())
                .unwrap_err()
                .contains("topic: not hex")
        );

        let problems = |rule: serde_json::Value| {
            compile(&spec(json!({"rules": [rule]})), schemas)
                .err()
                .map(|e| e.join("; "))
                .unwrap_or_default()
        };
        assert!(
            problems(json!({"target": "xx", "source": "body", "hash": "sha256"}))
                .contains("not a checksum")
        );
        assert!(
            problems(json!({"target": "crc", "source": "body", "hash": "xxh64"}))
                .contains("64 bits")
        );
        assert!(
            problems(json!({"target": "crc", "source": "body", "encode": "hex"}))
                .contains("STRING or BYTES")
        );
        assert!(
            problems(json!({"target": "text", "source": ".", "encode": "hex"}))
                .contains("can be hashed")
        );
        let e = MappingSpec::parse(&json!({"rules": [
            {"target": "a", "source": "b", "hash": "sha256", "encode": "json"},
            {"target": "a", "source": "b", "hash": "sha256", "decode": "hex"},
            {"target": "a", "value": 1, "hash": "sha256"}
        ]}))
        .unwrap_err()
        .join("; ");
        assert!(
            e.contains("encoded as base64, base64url or hex, not json"),
            "{e}"
        );
        assert!(e.contains("hash can't go with decode"), "{e}");
        assert!(e.contains("go with a source"), "{e}");
        assert!(
            MappingSpec::parse(&json!({"rules": [{"target": "a", "source": "b", "hash": "md5"}]}))
                .is_err()
        );
    }

    #[test]
    fn codec_rules_are_checked() {
        let (bodies, readings) = (body_schema(), reading_schema());
        let check = |rules: serde_json::Value, mode: Option<&str>| {
            let mut m = json!({"rules": rules});
            if let Some(mode) = mode {
                m["mode"] = json!(mode);
            }
            MappingSpec::parse(&m)
        };
        for (rules, mode, expected) in [
            (
                json!([{"target": ".", "source": "body"}]),
                Some("replace"),
                "only for a decode rule",
            ),
            (
                json!([{"target": ".", "source": "body", "decode": "json"}]),
                None,
                "needs \"mode\": \"replace\"",
            ),
            (
                json!([{"target": "x", "source": ".", "decode": "json"}]),
                None,
                "only for an encode or hash rule",
            ),
            (
                json!([{"target": "x", "value": 1, "decode": "json"}]),
                None,
                "go with a source",
            ),
            (
                json!([{"target": "x", "source": "a", "decode": "json", "encode": "json"}]),
                None,
                "not both",
            ),
            (
                json!([{"target": "x", "source": "a", "decode": "toml"}]),
                None,
                "unknown variant",
            ),
        ] {
            let errors = check(rules, mode).unwrap_err();
            assert!(
                errors.iter().any(|e| e.contains(expected)),
                "{expected:?} not in {errors:?}"
            );
        }
        // against the schemas: decode only from text, encode only into text
        let errors = compile(
            &spec(json!({"rules": [{"target": "device", "source": "temp", "decode": "json"}]})),
            Schemas {
                source: Some(&readings),
                target: Some(&readings),
            },
        )
        .unwrap_err();
        assert!(
            errors[0].contains("only BYTES or STRING can be decoded"),
            "{errors:?}"
        );
        let errors = compile(
            &spec(json!({"rules": [{"target": "temp", "source": "device", "encode": "json"}]})),
            Schemas {
                source: Some(&readings),
                target: Some(&readings),
            },
        )
        .unwrap_err();
        assert!(
            errors[0].contains("goes into BYTES or STRING"),
            "{errors:?}"
        );
        // no schemas known: accepted
        assert!(
            compile(
                &spec(json!({"rules": [{"target": "x", "source": "body", "decode": "json"}]})),
                Schemas {
                    source: Some(&bodies),
                    target: None
                },
            )
            .is_ok()
        );
    }

    #[cfg(feature = "mapping-formats")]
    #[test]
    fn decodes_and_encodes_other_formats() {
        let (from, to) = (body_schema(), reading_schema());
        let schemas = Schemas {
            source: Some(&from),
            target: Some(&to),
        };
        let whole = |codec: &str| {
            compile(
                &spec(json!({"mode": "replace", "rules": [{"target": ".", "source": "body", "decode": codec}]})),
                schemas,
            )
            .unwrap()
        };
        let expected = Value::Object(vec![
            ("device".into(), Value::String("d1".into())),
            ("temp".into(), Value::F64(21.5)),
            ("count".into(), Value::U64(3)),
        ]);
        // YAML and XML: text where numbers are declared is read as numbers.
        let yaml = apply(
            &whole("yaml"),
            &body("device: d1\ntemp: '21.5'\ncount: 3\n"),
        );
        assert_eq!(yaml, Ok(expected.clone()));
        let xml = apply(
            &whole("xml"),
            &body("<r><device>d1</device><temp>21.5</temp><count>3</count></r>"),
        );
        assert_eq!(xml, Ok(expected.clone()));
        // MessagePack round trip: encoded from a reading, decoded back.
        let (r, b) = (reading_schema(), body_schema());
        let encode = compile(
            &spec(json!({"mode": "replace", "rules": [{"target": "body", "source": ".", "encode": "msgpack"}]})),
            Schemas {
                source: Some(&r),
                target: Some(&b),
            },
        )
        .unwrap();
        let reading = expected.clone().into_payload().unwrap();
        let packed = apply(&encode, &reading).unwrap();
        let back = apply(&whole("msgpack"), &packed.into_payload().unwrap());
        assert_eq!(back, Ok(expected));
        // CSV: rows into an ARRAY field, typed by its element.
        let rows: SchemaDefinition = parse_json(
            r#"{"fields": [{"key": "rows", "type": "ARRAY", "nested_type_definition": {"type": "OBJECT",
                "object_fields": [{"key": "id", "type": "I32"}, {"key": "name", "type": "STRING"}]}}]}"#,
        )
        .unwrap();
        let csv = compile(
            &spec(json!({"mode": "replace", "rules": [{"target": "rows", "source": "body", "decode": "csv"}]})),
            Schemas {
                source: Some(&from),
                target: Some(&rows),
            },
        )
        .unwrap();
        let out = apply(&csv, &body("id,name\n1,a\n2,b\n")).unwrap();
        let json = flwrs_types::json::to_json(&out).unwrap();
        assert_eq!(
            json,
            json!({"rows": [{"id": 1, "name": "a"}, {"id": 2, "name": "b"}]})
        );
        // Refused when saved: CSV into the whole output or a non-array,
        // MessagePack from or into STRING.
        let refused =
            |rules: serde_json::Value, source: &SchemaDefinition, target: &SchemaDefinition| {
                compile(
                    &spec(json!({"mode": "replace", "rules": rules})),
                    Schemas {
                        source: Some(source),
                        target: Some(target),
                    },
                )
                .unwrap_err()
                .join("; ")
            };
        let e = refused(
            json!([{"target": ".", "source": "body", "decode": "csv"}]),
            &from,
            &to,
        );
        assert!(e.contains("decode it into an ARRAY field"), "{e}");
        let e = refused(
            json!([{"target": "temp", "source": "body", "decode": "csv"}]),
            &from,
            &to,
        );
        assert!(e.contains("a F64; csv decodes to a list of rows"), "{e}");
        let e = refused(
            json!([{"target": "temp", "source": "topic", "decode": "msgpack"}]),
            &from,
            &to,
        );
        assert!(e.contains("msgpack is binary, decoded from BYTES"), "{e}");
        let e = refused(
            json!([{"target": "topic", "source": ".", "encode": "msgpack"}]),
            &r,
            &b,
        );
        assert!(e.contains("msgpack is binary, encoded into BYTES"), "{e}");
    }

    #[cfg(not(feature = "mapping-formats"))]
    #[test]
    fn a_build_without_formats_refuses_them() {
        for codec in ["yaml", "msgpack", "csv", "xml"] {
            let errors = compile(
                &spec(json!({"rules": [{"target": "x", "source": "body", "decode": codec}]})),
                Schemas::default(),
            )
            .unwrap_err();
            assert!(
                errors[0].contains("the mapping-formats feature"),
                "{errors:?}"
            );
        }
        // JSON needs no feature.
        compile(
            &spec(json!({"rules": [{"target": "x", "source": "body", "decode": "json"}]})),
            Schemas::default(),
        )
        .unwrap();
    }
}

//! The node's settings: the launch args as the configurator gets them (JSON)
//! and as the plugin gets them (flags and files, turned back into the same
//! JSON by [`Args::form`]), checked once by [`Form::check`].

use crate::ops::{AeadAlgorithm, Compression, Encoding, HashAlgorithm, HmacAlgorithm};
use clap::Parser;
use flwrs_plugin::cli::{Bootstrap, read_json};
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::rules;
use flwrs_plugin_kit::binary::BinaryAs;
use flwrs_types::path::Path as DotPath;
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// The most a decompressed (or decrypted) value may be, by default: the
/// hub's default event size.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 16 << 20;
/// The most steps one node runs.
pub const MAX_STEPS: usize = 32;

/// flwrs transform plugin for hashes, HMAC signatures, authenticated
/// encryption, compression and byte encodings
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(flatten)]
    pub bootstrap: Bootstrap,

    /// JSON file: the operations, run in order ([{"op": …}, …])
    #[arg(long)]
    pub steps: PathBuf,
    /// JSON file: the input payload's schema ({"fields": […]}; default: a
    /// BYTES field `data`)
    #[arg(long)]
    pub in_schema: Option<PathBuf>,
    /// JSON file (a secret): the keys by id
    #[arg(long)]
    pub keys: Option<PathBuf>,
    /// nack, drop or emit
    #[arg(long, default_value = "nack")]
    pub on_error: String,
    /// The output field an error's message goes to (on_error emit)
    #[arg(long)]
    pub error_field: Option<String>,
    /// Most bytes a decompressed or decrypted value may have
    #[arg(long)]
    pub max_output_bytes: Option<u64>,
    /// bytes or blob: how the steps' byte outputs are declared and made
    #[arg(long)]
    pub binary_as: Option<String>,
    /// JSON file: the node's payload schemas, {"in": …, "out": …} (configured)
    #[arg(long)]
    pub schemas: Option<PathBuf>,
}

impl Args {
    /// The settings as the launch args' JSON (files read), for [`Form`].
    pub fn form(&self) -> Result<Json, Vec<String>> {
        let mut problems = vec![];
        let mut out = Map::new();
        out.insert("on_error".into(), json!(self.on_error));
        if let Some(field) = &self.error_field {
            out.insert("error_field".into(), json!(field));
        }
        if let Some(n) = self.max_output_bytes {
            out.insert("max_output_bytes".into(), json!(n));
        }
        if let Some(b) = &self.binary_as {
            out.insert("binary_as".into(), json!(b));
        }
        let mut file = |key: &str, path: Option<&PathBuf>| {
            if let Some(path) = path {
                match read_json(path) {
                    Ok(v) => {
                        out.insert(key.into(), v);
                    }
                    Err(e) => problems.push(format!("--{}: {e}", key.replace('_', "-"))),
                }
            }
        };
        file("steps", Some(&self.steps));
        file("in_schema", self.in_schema.as_ref());
        file("keys", self.keys.as_ref());
        file("schemas", self.schemas.as_ref());
        if problems.is_empty() {
            Ok(Json::Object(out))
        } else {
            Err(problems)
        }
    }
}

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OnError {
    Nack,
    Drop,
    Emit,
}

/// What a failed `verify` does.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OnInvalid {
    /// The event goes on, with `false` in the step's output.
    Flag,
    /// The event is left out (a WARN).
    Drop,
    /// The event is refused (the error catch reports it).
    Nack,
}

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Hash,
    Hmac,
    Verify,
    Encrypt,
    Decrypt,
    Compress,
    Decompress,
    Encode,
    Decode,
}

impl Op {
    pub fn name(self) -> &'static str {
        match self {
            Op::Hash => "hash",
            Op::Hmac => "hmac",
            Op::Verify => "verify",
            Op::Encrypt => "encrypt",
            Op::Decrypt => "decrypt",
            Op::Compress => "compress",
            Op::Decompress => "decompress",
            Op::Encode => "encode",
            Op::Decode => "decode",
        }
    }

    /// The step settings it takes beside `op`.
    fn takes(self) -> &'static [&'static str] {
        match self {
            Op::Hash => &["input", "output", "algorithm", "encoding"],
            Op::Hmac => &[
                "input",
                "message",
                "output",
                "algorithm",
                "key",
                "encoding",
                "prefix",
            ],
            Op::Verify => &[
                "input",
                "message",
                "signature",
                "output",
                "algorithm",
                "keys",
                "encoding",
                "prefix",
                "on_invalid",
            ],
            Op::Encrypt => &["input", "output", "algorithm", "key", "aad", "encoding"],
            Op::Decrypt => &[
                "input",
                "output",
                "algorithm",
                "keys",
                "aad",
                "encoding",
                "as_text",
            ],
            Op::Compress => &["input", "output", "algorithm", "level", "encoding"],
            Op::Decompress => &["input", "output", "algorithm", "encoding", "as_text"],
            Op::Encode => &["input", "output", "encoding"],
            Op::Decode => &["input", "output", "encoding", "as_text"],
        }
    }

    /// Whether its input is a document (BYTES, STRING or BLOB_REF) to be read back,
    /// rather than any value.
    pub fn reads_document(self) -> bool {
        matches!(self, Op::Decrypt | Op::Decompress | Op::Decode)
    }
}

/// A step as written.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct StepForm {
    op: Op,
    input: Option<String>,
    message: Option<Vec<PartForm>>,
    output: Option<String>,
    algorithm: Option<Json>,
    encoding: Option<Encoding>,
    key: Option<String>,
    keys: Option<Vec<String>>,
    signature: Option<String>,
    prefix: Option<String>,
    aad: Option<Vec<PartForm>>,
    as_text: Option<bool>,
    level: Option<i32>,
    on_invalid: Option<OnInvalid>,
}

/// A piece of a signed message or of associated data: a field's value, or
/// fixed text.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct PartForm {
    field: Option<String>,
    text: Option<String>,
}

/// Where a step reads: the payload as it is at that step (its JSON text), or
/// a field.
#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    Whole,
    Path(DotPath),
}

impl std::fmt::Display for Input {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Input::Whole => f.write_str("."),
            Input::Path(p) => p.fmt(f),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    Value(Input),
    Text(String),
}

#[derive(Debug, Clone)]
pub enum Action {
    Hash {
        algorithm: HashAlgorithm,
    },
    Hmac {
        algorithm: HmacAlgorithm,
        key: String,
        prefix: String,
    },
    Verify {
        algorithm: HmacAlgorithm,
        signature: DotPath,
        keys: Option<Vec<String>>,
        prefix: String,
        on_invalid: OnInvalid,
    },
    Encrypt {
        algorithm: AeadAlgorithm,
        key: String,
        aad: Vec<Part>,
    },
    Decrypt {
        algorithm: AeadAlgorithm,
        keys: Option<Vec<String>>,
        aad: Vec<Part>,
    },
    Compress {
        algorithm: Compression,
        level: Option<i32>,
    },
    Decompress {
        algorithm: Compression,
    },
    Encode,
    Decode,
}

/// A checked step.
#[derive(Debug, Clone)]
pub struct Step {
    pub op: Op,
    /// What it reads (one part for most; HMAC's message may have several).
    pub input: Vec<Part>,
    /// The top-level field it writes (`None`: a verify that only checks).
    pub output: Option<String>,
    /// The output's encoding, or for the reading ops the input's.
    pub encoding: Encoding,
    /// The result is UTF-8 text (a STRING field).
    pub as_text: bool,
    pub action: Action,
}

impl Step {
    /// A label for messages: `steps[2] (hmac)`.
    pub fn label(&self, index: usize) -> String {
        format!("steps[{index}] ({})", self.op.name())
    }

    /// The key ids it names (all keys: `None` inside).
    pub fn key_ids(&self) -> Vec<&str> {
        match &self.action {
            Action::Hmac { key, .. } | Action::Encrypt { key, .. } => vec![key],
            Action::Verify { keys: Some(k), .. } | Action::Decrypt { keys: Some(k), .. } => {
                k.iter().map(String::as_str).collect()
            }
            _ => vec![],
        }
    }

    /// Whether it needs keys at all.
    pub fn uses_keys(&self) -> bool {
        matches!(
            self.action,
            Action::Hmac { .. }
                | Action::Verify { .. }
                | Action::Encrypt { .. }
                | Action::Decrypt { .. }
        )
    }

    /// Whether it needs 32-byte keys.
    pub fn uses_aead(&self) -> bool {
        matches!(self.action, Action::Encrypt { .. } | Action::Decrypt { .. })
    }
}

/// A key, as written: text (its UTF-8 bytes), or `{"base64": …}` / `{"hex":
/// …}`.
#[derive(Deserialize)]
#[serde(untagged)]
enum KeyForm {
    Text(String),
    Encoded(EncodedKey),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EncodedKey {
    base64: Option<String>,
    hex: Option<String>,
}

/// The keys by id (a secret: never logged, never in messages).
#[derive(Clone, Default)]
pub struct Keys(pub BTreeMap<String, Vec<u8>>);

impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.0.keys()).finish()
    }
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub steps: Vec<Step>,
    pub in_schema: SchemaDefinition,
    pub keys: Option<Keys>,
    pub on_error: OnError,
    pub error_field: String,
    pub max_output_bytes: usize,
    /// How byte outputs (and the default input field) are declared and made.
    pub binary_as: BinaryAs,
    /// The configured payload schemas, if set.
    pub schemas: Option<(SchemaDefinition, SchemaDefinition)>,
}

/// The launch args as JSON (the configured `schemas` and the secret `keys`
/// may be missing: the configurator sees neither).
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Form {
    steps: Vec<Json>,
    in_schema: Option<Json>,
    keys: Option<Map<String, Json>>,
    on_error: Option<OnError>,
    error_field: Option<String>,
    max_output_bytes: Option<u64>,
    binary_as: Option<BinaryAs>,
    schemas: Option<Json>,
}

impl Form {
    pub fn parse(launch_args: &Json) -> Result<Self, Vec<String>> {
        serde_json::from_value(launch_args.clone()).map_err(|e| vec![e.to_string()])
    }

    pub fn check(self) -> Result<Settings, Vec<String>> {
        let mut problems = vec![];
        if self.steps.is_empty() {
            problems.push("steps: at least one step".into());
        }
        if self.steps.len() > MAX_STEPS {
            problems.push(format!("steps: at most {MAX_STEPS}"));
        }
        let mut steps = vec![];
        for (i, raw) in self.steps.iter().enumerate() {
            match step(raw) {
                Ok(s) => steps.push(s),
                Err(errors) => {
                    let op = raw.get("op").and_then(Json::as_str).unwrap_or("?");
                    for e in errors {
                        problems.push(format!("steps[{i}] ({op}): {e}"));
                    }
                }
            }
        }
        let binary_as = self.binary_as.unwrap_or_default();
        let in_schema = match &self.in_schema {
            None => default_in_schema(binary_as),
            Some(json) => schema_of("in_schema", json, &mut problems).unwrap_or_default(),
        };
        let keys = self.keys.as_ref().map(|k| keys(k, &mut problems));
        let error_field = self.error_field.unwrap_or_else(|| "error".into());
        if error_field.is_empty() {
            problems.push("error_field: empty".into());
        }
        let max_output_bytes = match self.max_output_bytes {
            Some(0) => {
                problems.push("max_output_bytes must be at least 1".into());
                0
            }
            Some(n) => usize::try_from(n).unwrap_or(usize::MAX),
            None => DEFAULT_MAX_OUTPUT_BYTES,
        };
        let schemas = self.schemas.as_ref().and_then(|j| {
            let input = schema_of(
                "schemas.in",
                j.get("in").unwrap_or(&Json::Null),
                &mut problems,
            );
            let output = schema_of(
                "schemas.out",
                j.get("out").unwrap_or(&Json::Null),
                &mut problems,
            );
            input.zip(output)
        });
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(Settings {
            steps,
            in_schema,
            keys,
            on_error: self.on_error.unwrap_or(OnError::Nack),
            error_field,
            max_output_bytes,
            binary_as,
            schemas,
        })
    }
}

/// A field `data`: what most sources' bodies are, BYTES or (`binary_as:
/// blob`) a BLOB_REF.
pub fn default_in_schema(binary_as: BinaryAs) -> SchemaDefinition {
    let t = binary_as.field_type().as_str_name();
    rules::parse_json(&format!(
        r#"{{"fields": [{{"key": "data", "type": "{t}"}}]}}"#
    ))
    .expect("valid")
}

fn schema_of(name: &str, json: &Json, problems: &mut Vec<String>) -> Option<SchemaDefinition> {
    match rules::parse_json(&json.to_string()) {
        Ok(schema) => {
            let errors = rules::check_well_formed(&schema);
            if errors.is_empty() {
                Some(schema)
            } else {
                problems.extend(errors.into_iter().map(|e| format!("{name}: {e}")));
                None
            }
        }
        Err(e) => {
            problems.push(format!("{name}: {e}"));
            None
        }
    }
}

fn keys(raw: &Map<String, Json>, problems: &mut Vec<String>) -> Keys {
    let mut out = BTreeMap::new();
    for (id, value) in raw {
        // Never the key's text in a message.
        let bytes = match serde_json::from_value::<KeyForm>(value.clone()) {
            Ok(KeyForm::Text(text)) => Ok(text.into_bytes()),
            Ok(KeyForm::Encoded(EncodedKey {
                base64: Some(b),
                hex: None,
            })) => Encoding::Base64
                .decode(b.as_bytes())
                .map_err(|_| "isn't valid base64"),
            Ok(KeyForm::Encoded(EncodedKey {
                base64: None,
                hex: Some(h),
            })) => Encoding::Hex
                .decode(h.as_bytes())
                .map_err(|_| "isn't valid hex"),
            _ => Err("must be text, {\"base64\": …} or {\"hex\": …}"),
        };
        match bytes {
            Ok(b) if b.is_empty() => problems.push(format!("keys.{id}: empty")),
            Ok(b) => {
                out.insert(id.clone(), b);
            }
            Err(e) => problems.push(format!("keys.{id}: {e}")),
        }
    }
    Keys(out)
}

fn input_of(text: &str) -> Result<Input, String> {
    if text == "." {
        return Ok(Input::Whole);
    }
    DotPath::parse(text).map(Input::Path)
}

fn parts(raw: &[PartForm], name: &str, errors: &mut Vec<String>) -> Vec<Part> {
    let mut out = vec![];
    if raw.is_empty() {
        errors.push(format!("{name}: at least one part"));
    }
    for (i, p) in raw.iter().enumerate() {
        match (&p.field, &p.text) {
            (Some(f), None) => match input_of(f) {
                Ok(input) => out.push(Part::Value(input)),
                Err(e) => errors.push(format!("{name}[{i}].field: {e}")),
            },
            (None, Some(t)) => out.push(Part::Text(t.clone())),
            _ => errors.push(format!("{name}[{i}]: one of field or text")),
        }
    }
    out
}

/// `field` as a top-level field name, if it is one.
fn top_level(text: &str) -> Option<String> {
    let simple = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    simple.then(|| text.to_string())
}

fn algorithm<T: for<'de> Deserialize<'de> + Default>(
    raw: &Option<Json>,
    errors: &mut Vec<String>,
) -> T {
    match raw {
        None => T::default(),
        Some(v) => serde_json::from_value(v.clone()).unwrap_or_else(|e| {
            errors.push(format!("algorithm: {e}"));
            T::default()
        }),
    }
}

fn step(raw: &Json) -> Result<Step, Vec<String>> {
    let form: StepForm = serde_json::from_value(raw.clone()).map_err(|e| vec![e.to_string()])?;
    let op = form.op;
    let mut errors = vec![];
    // Settings this op doesn't take.
    if let Some(object) = raw.as_object() {
        for key in object.keys() {
            if key != "op" && !op.takes().contains(&key.as_str()) && !object[key].is_null() {
                errors.push(format!("{key}: not a setting of {}", op.name()));
            }
        }
    }
    // What it reads.
    let input = match (&form.input, &form.message) {
        (Some(_), Some(_)) => {
            errors.push("input or message, not both".into());
            vec![]
        }
        (None, Some(m)) => parts(m, "message", &mut errors),
        (Some(i), None) => match input_of(i) {
            Ok(Input::Whole) if op.reads_document() => {
                errors.push(format!(
                    "input: {} reads a field (BYTES, STRING or BLOB_REF), not the whole payload",
                    op.name()
                ));
                vec![]
            }
            Ok(input) => vec![Part::Value(input)],
            Err(e) => {
                errors.push(format!("input: {e}"));
                vec![]
            }
        },
        (None, None) => {
            errors.push("input: missing".into());
            vec![]
        }
    };
    // Where it writes: by default the input field itself.
    let in_place = match &form.input {
        Some(i) => top_level(i),
        None => None,
    };
    let default_output = match op {
        Op::Hmac => Some("signature".to_string()),
        Op::Verify => match form.on_invalid {
            Some(OnInvalid::Flag) => Some("valid".to_string()),
            _ => None,
        },
        _ => in_place,
    };
    let output = match &form.output {
        Some(o) => match top_level(o) {
            Some(o) => Some(o),
            None => {
                errors.push(format!(
                    "output: {o:?} isn't a top-level field name (letters, digits, _ and -)"
                ));
                None
            }
        },
        None => {
            if default_output.is_none() && op != Op::Verify {
                errors.push(
                    "output: needed (the input isn't a top-level field to write back to)".into(),
                );
            }
            default_output
        }
    };
    if op == Op::Verify && form.on_invalid == Some(OnInvalid::Flag) && output.is_none() {
        errors.push("output: needed for on_invalid flag".into());
    }
    // How its bytes are written (or, reading, how they're read).
    let encoding = form.encoding.unwrap_or(match op {
        Op::Hash | Op::Hmac | Op::Verify => Encoding::Hex,
        Op::Encode | Op::Decode => Encoding::Base64,
        _ => Encoding::Bytes,
    });
    let as_text = form.as_text.unwrap_or(false);
    let prefix = form.prefix.clone().unwrap_or_default();
    let key_list = |errors: &mut Vec<String>| match &form.keys {
        Some(k) if k.is_empty() => {
            errors.push("keys: empty (leave it out for every key)".into());
            None
        }
        other => other.clone(),
    };
    let action = match op {
        Op::Hash => {
            let algorithm: HashAlgorithm = algorithm(&form.algorithm, &mut errors);
            if encoding == Encoding::Number && algorithm.number_bits().is_none() {
                errors.push("encoding: number is for crc32, xxh64 and xxh3_64".into());
            }
            Action::Hash { algorithm }
        }
        Op::Hmac => Action::Hmac {
            algorithm: algorithm(&form.algorithm, &mut errors),
            key: form.key.clone().unwrap_or_else(|| {
                errors.push("key: missing (a key id)".into());
                String::new()
            }),
            prefix: prefix.clone(),
        },
        Op::Verify => Action::Verify {
            algorithm: algorithm(&form.algorithm, &mut errors),
            signature: match form.signature.as_deref().map(DotPath::parse) {
                Some(Ok(p)) => p,
                Some(Err(e)) => {
                    errors.push(format!("signature: {e}"));
                    DotPath::parse("signature").expect("valid")
                }
                None => {
                    errors.push("signature: missing (the field holding it)".into());
                    DotPath::parse("signature").expect("valid")
                }
            },
            keys: key_list(&mut errors),
            prefix: prefix.clone(),
            on_invalid: form.on_invalid.unwrap_or(OnInvalid::Drop),
        },
        Op::Encrypt => Action::Encrypt {
            algorithm: algorithm(&form.algorithm, &mut errors),
            key: form.key.clone().unwrap_or_else(|| {
                errors.push("key: missing (a key id)".into());
                String::new()
            }),
            aad: form
                .aad
                .as_deref()
                .map(|a| parts(a, "aad", &mut errors))
                .unwrap_or_default(),
        },
        Op::Decrypt => Action::Decrypt {
            algorithm: algorithm(&form.algorithm, &mut errors),
            keys: key_list(&mut errors),
            aad: form
                .aad
                .as_deref()
                .map(|a| parts(a, "aad", &mut errors))
                .unwrap_or_default(),
        },
        Op::Compress => {
            let algorithm: Compression = algorithm(&form.algorithm, &mut errors);
            match (algorithm.levels(), form.level) {
                (None, Some(_)) => errors.push(format!("level: {algorithm:?} has no levels")),
                (Some((lo, hi, _)), Some(l)) if l < lo || l > hi => {
                    errors.push(format!("level: from {lo} to {hi}"))
                }
                _ => {}
            }
            Action::Compress {
                algorithm,
                level: form.level,
            }
        }
        Op::Decompress => Action::Decompress {
            algorithm: algorithm(&form.algorithm, &mut errors),
        },
        Op::Encode | Op::Decode => {
            if form.algorithm.is_some() {
                errors.push(format!("algorithm: not a setting of {}", op.name()));
            }
            if op == Op::Encode && matches!(form.encoding, Some(Encoding::Bytes | Encoding::Number))
            {
                errors.push("encoding: hex, base64 or base64url (the text written)".into());
            }
            if op == Op::Encode {
                Action::Encode
            } else {
                Action::Decode
            }
        }
    };
    // Encodings each op can use.
    match op {
        Op::Hmac | Op::Verify if !(encoding.is_text() || encoding == Encoding::Bytes) => {
            errors.push("encoding: hex, base64, base64url or bytes".into())
        }
        Op::Decode if !encoding.is_text() => {
            errors.push("encoding: hex, base64 or base64url (the text read)".into())
        }
        Op::Encrypt | Op::Decrypt | Op::Compress | Op::Decompress
            if encoding == Encoding::Number =>
        {
            errors.push("encoding: bytes, hex, base64 or base64url".into())
        }
        _ => {}
    }
    if !prefix.is_empty() && !encoding.is_text() {
        errors.push("prefix: only with a text encoding (hex, base64, base64url)".into());
    }
    if errors.is_empty() {
        Ok(Step {
            op,
            input,
            output,
            encoding,
            as_text,
            action,
        })
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(steps: Json) -> Result<Settings, Vec<String>> {
        Form::parse(&json!({"steps": steps}))?.check()
    }

    #[test]
    fn steps_get_their_defaults() {
        let s = check(json!([
            {"op": "hash", "input": "data"},
            {"op": "hmac", "input": "data", "key": "k"},
            {"op": "verify", "input": "data", "signature": "headers[\"x-sig\"]", "on_invalid": "flag"},
            {"op": "compress", "input": "data", "algorithm": "zstd", "level": 19},
            {"op": "encode", "input": "data"}
        ]))
        .unwrap();
        assert_eq!(s.steps[0].output.as_deref(), Some("data"));
        assert_eq!(s.steps[0].encoding, Encoding::Hex);
        assert_eq!(s.steps[1].output.as_deref(), Some("signature"));
        assert_eq!(s.steps[2].output.as_deref(), Some("valid"));
        assert_eq!(s.steps[3].encoding, Encoding::Bytes);
        assert_eq!(s.steps[4].encoding, Encoding::Base64);
        assert_eq!(s.in_schema, default_in_schema(BinaryAs::Bytes));
        let blob =
            Form::parse(&json!({"steps": [{"op": "hash", "input": "data"}], "binary_as": "blob"}))
                .unwrap()
                .check()
                .unwrap();
        assert_eq!(blob.binary_as, BinaryAs::Blob);
        assert_eq!(
            blob.in_schema.fields[0].r#type(),
            BinaryAs::Blob.field_type()
        );
        assert!(
            Form::parse(&json!({"steps": [], "binary_as": "file"})).is_err(),
            "an unknown binary_as"
        );
        assert_eq!(s.max_output_bytes, DEFAULT_MAX_OUTPUT_BYTES);
    }

    #[test]
    fn every_problem_is_reported() {
        let e = check(json!([
            {"op": "hash", "input": ".", "encoding": "number"},
            {"op": "hmac", "input": "a.b", "level": 3},
            {"op": "decrypt", "input": "."},
            {"op": "compress", "input": "data", "algorithm": "lz4", "level": 1},
            {"op": "verify", "message": [{"field": "t", "text": "x"}]},
            {"op": "encode", "input": "data", "encoding": "bytes"},
            {"op": "sign", "input": "data"}
        ]))
        .unwrap_err();
        let expected = [
            "steps[0] (hash): output: needed (the input isn't a top-level field to write back to)",
            "steps[0] (hash): encoding: number is for crc32, xxh64 and xxh3_64",
            "steps[1] (hmac): level: not a setting of hmac",
            "steps[1] (hmac): key: missing (a key id)",
            "steps[2] (decrypt): input: decrypt reads a field (BYTES, STRING or BLOB_REF), not the whole payload",
            "steps[3] (compress): level: Lz4 has no levels",
            "steps[4] (verify): message[0]: one of field or text",
            "steps[4] (verify): signature: missing (the field holding it)",
            "steps[5] (encode): encoding: hex, base64 or base64url (the text written)",
        ];
        for x in expected {
            assert!(e.contains(&x.to_string()), "{x:?} not in {e:#?}");
        }
        assert!(
            e.iter()
                .any(|m| m.starts_with("steps[6] (sign): unknown variant")),
            "{e:#?}"
        );
    }

    #[test]
    fn keys_are_read_and_kept_out_of_messages() {
        let s = Form::parse(&json!({
            "steps": [{"op": "hash", "input": "data"}],
            "keys": {"text": "whsec_abc", "b": {"base64": "AAEC"}, "h": {"hex": "0a0B"}}
        }))
        .unwrap()
        .check()
        .unwrap();
        let keys = s.keys.unwrap();
        assert_eq!(keys.0["text"], b"whsec_abc");
        assert_eq!(keys.0["b"], [0, 1, 2]);
        assert_eq!(keys.0["h"], [10, 11]);
        assert_eq!(format!("{keys:?}"), r#"["b", "h", "text"]"#);
        let e = Form::parse(&json!({
            "steps": [{"op": "hash", "input": "data"}],
            "keys": {"x": {"base64": "%%secret%%"}, "y": "", "z": 5}
        }))
        .unwrap()
        .check()
        .unwrap_err();
        assert_eq!(
            e,
            [
                "keys.x: isn't valid base64",
                "keys.y: empty",
                "keys.z: must be text, {\"base64\": …} or {\"hex\": …}"
            ]
        );
        assert!(!e.join("").contains("secret"));
    }
}

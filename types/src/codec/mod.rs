//! Data formats beside JSON, shared by edge mappings and the codec plugin:
//! CSV, XML, YAML and MessagePack (each behind its cargo feature; without
//! it, its functions answer that the build lacks it), plus what every
//! decoder needs around them:
//!
//! - decoding gives a plain [`Value`] (text stays text, as the format has it),
//!   which [`shape`] then fits to the declared schema with the format's
//!   [`Shaping`] (CSV cells read as numbers, an XML element as a one-item
//!   array, …);
//! - [`infer`] proposes a schema from samples, for configurators.
//!
//! JSON's own codec stays in [`crate::json`]; [`Format::Json`] uses it.

pub mod csv;
pub mod infer;
pub mod msgpack;
pub mod shape;
pub mod xml;
pub mod yaml;

pub use shape::{Shaping, TextBytes};

use crate::value::Value;
use serde::{Deserialize, Serialize};

/// Nesting limit of decoded and encoded documents, as for payloads.
pub const MAX_DEPTH: usize = crate::json::MAX_DEPTH;

/// A data format with its options.
#[derive(Debug, Clone, PartialEq)]
pub enum Format {
    Json,
    Yaml,
    Msgpack,
    Csv(CsvOptions),
    Xml(XmlOptions),
}

/// CSV's options. JSON field names as in a node's settings.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct CsvOptions {
    /// One ASCII character: `,`, `;`, a tab, `|`.
    pub delimiter: char,
    pub quote: char,
    /// The first row names the columns (decoding); a header row is written
    /// (encoding).
    pub header: bool,
    /// Column names: instead of the header's when decoding, and the columns
    /// written, in order, when encoding (default: every row's keys).
    pub columns: Vec<String>,
    /// Lines starting with this character are skipped.
    pub comment: Option<char>,
    /// Spaces around cells are removed.
    pub trim: bool,
    /// An empty cell is null (else empty text).
    pub empty_is_null: bool,
}

impl Default for CsvOptions {
    fn default() -> Self {
        Self {
            delimiter: ',',
            quote: '"',
            header: true,
            columns: vec![],
            comment: None,
            trim: false,
            empty_is_null: true,
        }
    }
}

/// XML's options.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct XmlOptions {
    /// Attributes' keys: this prefix + the name.
    pub attribute_prefix: String,
    /// The key of an element's text when it also has attributes or children.
    pub text_key: String,
    /// Namespace prefixes stay in names (`g:price`), and `xmlns` attributes
    /// are kept; else both go.
    pub keep_namespaces: bool,
    /// The root element's name when encoding (default `root`).
    pub root: Option<String>,
    /// An XML declaration is written first when encoding.
    pub declaration: bool,
}

impl Default for XmlOptions {
    fn default() -> Self {
        Self {
            attribute_prefix: "@".into(),
            text_key: "#text".into(),
            keep_namespaces: false,
            root: None,
            declaration: true,
        }
    }
}

impl Format {
    /// The format's name, as settings write it.
    pub fn name(&self) -> &'static str {
        match self {
            Format::Json => "json",
            Format::Yaml => "yaml",
            Format::Msgpack => "msgpack",
            Format::Csv(_) => "csv",
            Format::Xml(_) => "xml",
        }
    }

    /// The input as one value: a JSON, YAML or MessagePack document (an
    /// input holding several is an error), a CSV document's rows as an
    /// array, an XML document's root element.
    pub fn decode(&self, input: &[u8]) -> Result<Value, String> {
        match self {
            Format::Csv(options) => csv::decode(input, options).map(Value::Array),
            Format::Xml(options) => xml::decode(input, options),
            _ => {
                let mut all = self.decode_all(input)?;
                match all.len() {
                    1 => Ok(all.remove(0)),
                    0 => Err("the input holds no document".into()),
                    n => Err(format!("the input holds {n} documents, not one")),
                }
            }
        }
    }

    /// The input's records: every document of a YAML stream, every value of
    /// a MessagePack stream, a CSV document's rows, the one JSON or XML
    /// document.
    pub fn decode_all(&self, input: &[u8]) -> Result<Vec<Value>, String> {
        match self {
            Format::Json => {
                let json: serde_json::Value =
                    serde_json::from_slice(input).map_err(|e| format!("not JSON: {e}"))?;
                crate::value::from_json_base64(&json, None).map(|v| vec![v])
            }
            Format::Yaml => yaml::decode_all(input),
            Format::Msgpack => msgpack::decode_all(input),
            Format::Csv(options) => csv::decode(input, options),
            Format::Xml(options) => xml::decode(input, options).map(|v| vec![v]),
        }
    }

    /// A value in this format.
    pub fn encode(&self, value: &Value) -> Result<Vec<u8>, String> {
        match self {
            Format::Json => crate::json::encode(value).map(String::into_bytes),
            Format::Yaml => yaml::encode(value),
            Format::Msgpack => msgpack::encode(value),
            Format::Csv(options) => csv::encode(value, options),
            Format::Xml(options) => xml::encode(value, options),
        }
    }

    /// How this format's decoded values are fitted to a schema.
    pub fn shaping(&self) -> Shaping {
        match self {
            Format::Json => Shaping::STRICT,
            // YAML's scalars are typed, but often loosely (`version: 1.0`
            // for text, quoted numbers).
            Format::Yaml => Shaping {
                text: true,
                ..Shaping::STRICT
            },
            // MessagePack carries bytes as bytes; text for BYTES is UTF-8.
            Format::Msgpack => Shaping {
                bytes: TextBytes::Utf8,
                ..Shaping::STRICT
            },
            Format::Csv(_) => Shaping {
                text: true,
                ..Shaping::STRICT
            },
            Format::Xml(options) => Shaping {
                text: true,
                bytes: TextBytes::Base64,
                wrap: true,
                text_key: Some(options.text_key.clone()),
            },
        }
    }

    /// Whether text values are guessed as numbers, booleans and datetimes
    /// when a schema is inferred (the format has nothing but text).
    pub fn guesses_text(&self) -> bool {
        matches!(self, Format::Csv(_) | Format::Xml(_))
    }
}

/// A scalar as text (CSV cells, XML text and attributes): numbers and
/// booleans as written, datetimes as RFC 3339, bytes as base64, nested
/// values as JSON, null as nothing.
pub fn text_of(value: &Value) -> Result<String, String> {
    use base64::Engine;
    Ok(match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::I32(n) => n.to_string(),
        Value::I64(n) => n.to_string(),
        Value::U32(n) => n.to_string(),
        Value::U64(n) => n.to_string(),
        Value::F32(n) => n.to_string(),
        Value::F64(n) => n.to_string(),
        Value::DateTime(t) => datetime_text(t)?,
        Value::Bytes(b) => base64::engine::general_purpose::STANDARD.encode(b),
        nested => crate::json::encode(nested)?,
    })
}

/// A datetime as RFC 3339 text in UTC.
pub fn datetime_text(t: &pbjson_types::Timestamp) -> Result<String, String> {
    let time = chrono::DateTime::from_timestamp(t.seconds, t.nanos.max(0) as u32)
        .ok_or_else(|| format!("datetime {}s is out of range", t.seconds))?;
    Ok(time.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true))
}

#[allow(dead_code, reason = "used only by builds without some format")]
pub(crate) fn not_built(name: &str) -> String {
    format!("this build has no {name} support")
}

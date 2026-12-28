//! The formats a node can use: `flwrs-types`' text and MessagePack codecs,
//! plus the plugin's own spreadsheets (feature `spreadsheet`) and Parquet
//! (feature `parquet`), which are documents of rows, and the schema-typed
//! binary formats Avro (feature `avro`) and Protobuf (feature `protobuf`),
//! optionally through a schema registry (feature `registry`).

pub mod avro;
pub mod parquet;
pub mod protobuf;
pub mod sheet;

use flwrs_plugin::schema::payload::FieldDefinition;
use flwrs_types::codec::{Format, Shaping};
use flwrs_types::value::Value;
use serde::Deserialize;
use std::sync::Arc;

/// Why a document couldn't be decoded or encoded; `retry`: it may work
/// later (a schema registry out of reach), so the event is refused for
/// redelivery whatever `on_error` says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub message: String,
    pub retry: bool,
}

impl Failure {
    pub fn retryable(message: impl Into<String>) -> Failure {
        Failure {
            message: message.into(),
            retry: true,
        }
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Failure {
        Failure {
            message,
            retry: false,
        }
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Failure {
        Failure::from(message.to_string())
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Avro options.
#[derive(Debug, Clone, PartialEq, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct AvroOptions {
    /// The Avro schema (JSON, or its text): needed for `datum` and
    /// `single_object`; with `container` and `confluent`, what values are
    /// read as (schema resolution).
    pub schema: Option<serde_json::Value>,
    pub framing: AvroFraming,
    /// Writing container files.
    pub compression: AvroCompression,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AvroFraming {
    /// An object container file (`Obj` 1, its schema inside, rows).
    #[default]
    Container,
    /// One bare datum.
    Datum,
    /// One datum after `C3 01` and the schema's fingerprint.
    SingleObject,
    /// One datum after a 0 byte and the registry's schema id.
    Confluent,
}

impl AvroFraming {
    pub fn name(self) -> &'static str {
        match self {
            AvroFraming::Container => "container",
            AvroFraming::Datum => "datum",
            AvroFraming::SingleObject => "single_object",
            AvroFraming::Confluent => "confluent",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AvroCompression {
    Null,
    Deflate,
    #[default]
    Snappy,
    Zstandard,
}

/// Protobuf options.
#[derive(Debug, Clone, PartialEq, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct ProtobufOptions {
    /// A `.proto` file's text (it may import uploaded `proto_files`).
    pub proto: Option<String>,
    /// The message's full name (`package.Message`); default: the first
    /// message of the main file.
    pub message: Option<String>,
    pub framing: ProtobufFraming,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProtobufFraming {
    /// One message.
    #[default]
    Plain,
    /// Messages each after its varint length.
    Delimited,
    /// One message after a 0 byte, the registry's schema id and the
    /// message indexes.
    Confluent,
}

impl ProtobufFraming {
    pub fn name(self) -> &'static str {
        match self {
            ProtobufFraming::Plain => "plain",
            ProtobufFraming::Delimited => "delimited",
            ProtobufFraming::Confluent => "confluent",
        }
    }
}

/// Spreadsheet options.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SheetOptions {
    /// The sheet read (default: the first) or written (default `Sheet1`).
    pub sheet: Option<String>,
    /// The first row (after `skip_rows`) names the columns; a header row is
    /// written.
    pub header: bool,
    /// Column names instead of the header's; the columns written, in order.
    pub columns: Vec<String>,
    /// Rows skipped at the top of the sheet's used area before the header.
    pub skip_rows: u32,
}

impl Default for SheetOptions {
    fn default() -> Self {
        Self {
            sheet: None,
            header: true,
            columns: vec![],
            skip_rows: 0,
        }
    }
}

/// Parquet options (encoding).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ParquetOptions {
    pub compression: ParquetCompression,
    /// Rows per row group.
    pub row_group_rows: usize,
}

impl Default for ParquetOptions {
    fn default() -> Self {
        Self {
            compression: ParquetCompression::Snappy,
            row_group_rows: 100_000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParquetCompression {
    None,
    Snappy,
    Gzip,
    Zstd,
    Lz4,
    Brotli,
}

/// A node's format with its options.
#[derive(Clone)]
pub enum Codec {
    /// JSON, YAML, MessagePack, CSV, XML.
    Text(Format),
    Sheet(SheetOptions),
    Parquet(ParquetOptions),
    Avro(Arc<avro::Avro>, AvroFraming),
    Protobuf(Arc<protobuf::Protobuf>, ProtobufFraming),
}

impl std::fmt::Debug for Codec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Codec::Text(format) => write!(f, "{format:?}"),
            Codec::Sheet(o) => write!(f, "Sheet({o:?})"),
            Codec::Parquet(o) => write!(f, "Parquet({o:?})"),
            Codec::Avro(_, framing) => write!(f, "Avro({framing:?})"),
            Codec::Protobuf(_, framing) => write!(f, "Protobuf({framing:?})"),
        }
    }
}

impl Codec {
    /// The media type of its documents (an encoded document's blob).
    pub fn media_type(&self) -> &'static str {
        match self {
            Codec::Text(Format::Json) => "application/json",
            Codec::Text(Format::Yaml) => "application/yaml",
            Codec::Text(Format::Msgpack) => "application/vnd.msgpack",
            Codec::Text(Format::Csv(_)) => "text/csv",
            Codec::Text(Format::Xml(_)) => "application/xml",
            Codec::Sheet(_) => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            Codec::Parquet(_) => "application/vnd.apache.parquet",
            Codec::Avro(_, AvroFraming::Container) => "application/avro",
            Codec::Avro(..) => "avro/binary",
            Codec::Protobuf(..) => "application/x-protobuf",
        }
    }

    /// Its documents are binary: never a STRING field.
    pub fn is_binary(&self) -> bool {
        matches!(
            self,
            Codec::Text(Format::Msgpack)
                | Codec::Sheet(_)
                | Codec::Parquet(_)
                | Codec::Avro(..)
                | Codec::Protobuf(..)
        )
    }

    /// A document is a list of rows (objects).
    pub fn has_rows(&self) -> bool {
        matches!(
            self,
            Codec::Text(Format::Csv(_))
                | Codec::Sheet(_)
                | Codec::Parquet(_)
                | Codec::Avro(_, AvroFraming::Container)
                | Codec::Protobuf(_, ProtobufFraming::Delimited)
        )
    }

    pub fn is_xml(&self) -> bool {
        matches!(self, Codec::Text(Format::Xml(_)))
    }

    /// The document as one value (rows as an array).
    pub fn decode(&self, input: &[u8]) -> Result<Value, Failure> {
        Ok(match self {
            Codec::Text(f) => f.decode(input)?,
            Codec::Avro(..) | Codec::Protobuf(..) if !self.has_rows() => {
                self.decode_all(input)?.pop().unwrap_or(Value::Null)
            }
            _ => Value::Array(self.decode_all(input)?),
        })
    }

    /// The document's records (rows, a stream's documents, or the document).
    pub fn decode_all(&self, input: &[u8]) -> Result<Vec<Value>, Failure> {
        Ok(match self {
            Codec::Text(f) => f.decode_all(input)?,
            Codec::Sheet(o) => sheet::decode(input, o)?,
            Codec::Parquet(_) => parquet::decode(input)?,
            Codec::Avro(a, _) => a.decode_all(input)?,
            Codec::Protobuf(p, _) => p.decode_all(input)?,
        })
    }

    /// A value as a document; `record`: the declared fields of a record
    /// (columns for spreadsheets and Parquet).
    pub fn encode(&self, value: &Value, record: &[FieldDefinition]) -> Result<Vec<u8>, Failure> {
        Ok(match self {
            Codec::Text(f) => f.encode(value)?,
            Codec::Sheet(o) => sheet::encode(value, o, record)?,
            Codec::Parquet(o) => parquet::encode(value, o, record)?,
            Codec::Avro(a, _) => a.encode(value)?,
            Codec::Protobuf(p, _) => p.encode(value)?,
        })
    }

    /// The record's fields as the format's own schema declares them (Avro,
    /// Protobuf, or the registry's), if it has one.
    pub fn record_fields(&self) -> Option<Result<Vec<FieldDefinition>, Failure>> {
        match self {
            Codec::Avro(a, _) => a.record_fields(),
            Codec::Protobuf(p, _) => p.record_fields(),
            _ => None,
        }
    }

    /// How decoded values are fitted to the schema.
    pub fn shaping(&self) -> Shaping {
        match self {
            Codec::Text(f) => f.shaping(),
            // Typed cells, but text that holds numbers or dates is common,
            // and numbers are floats.
            Codec::Sheet(_) => Shaping {
                text: true,
                ..Shaping::STRICT
            },
            // Typed; long decimals come as text.
            Codec::Parquet(_) | Codec::Avro(..) | Codec::Protobuf(..) => Shaping {
                text: true,
                ..Shaping::STRICT
            },
        }
    }

    /// Text is guessed as numbers, booleans and dates when inferring a
    /// schema from a sample.
    pub fn guesses_text(&self) -> bool {
        match self {
            Codec::Text(f) => f.guesses_text(),
            Codec::Sheet(_) => true,
            Codec::Parquet(_) | Codec::Avro(..) | Codec::Protobuf(..) => false,
        }
    }
}

/// The rows of a value to encode: a list of objects, or one object.
#[cfg_attr(
    not(any(feature = "spreadsheet", feature = "parquet")),
    allow(dead_code, reason = "used by the spreadsheet and Parquet encoders")
)]
pub(crate) fn rows(value: &Value) -> Result<Vec<Vec<(String, Value)>>, String> {
    let row = |v: &Value| match v {
        Value::Object(f) => Ok(f.clone()),
        Value::Map(m) => Ok(m.clone().into_iter().collect()),
        other => Err(format!("a row is an object, not a {}", other.type_name())),
    };
    match value {
        Value::Array(items) => items.iter().map(row).collect(),
        other => Ok(vec![row(other)?]),
    }
}

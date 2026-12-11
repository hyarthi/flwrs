//! Records streamed from and to files, for the file plugins: a document of
//! any size read one record at a time, and records written as documents
//! (a batch) or appended to one.
//!
//! What streams (memory: one record): CSV rows, JSON (an array's items, or
//! values one after another: JSON lines; also at a path of keys inside the
//! document), MessagePack values, XML elements at a path, Avro container
//! files (block by block), Parquet files on disk (row group by row group).
//! The rest (YAML, spreadsheets, Protobuf, other paths) is read whole, up to
//! [`Limits::max_document_bytes`], then split as the codec transform splits
//! (`records: split`): the value at the path, an array's items, nothing for
//! null, else one record.

use crate::formats::{
    AvroFraming, AvroOptions, Codec, Failure, ParquetOptions, ProtobufOptions, SheetOptions,
    avro::Avro, protobuf::Protobuf,
};
use flwrs_plugin::schema::payload::FieldDefinition;
use flwrs_types::codec::{CsvOptions, Format, XmlOptions};
use flwrs_types::path::{Path as DotPath, Segment};
use flwrs_types::value::Value;
use serde::Deserialize;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// How large things may get.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// A document that can't stream is read whole up to this size.
    pub max_document_bytes: u64,
    /// One streamed record's encoded size (JSON, XML).
    pub max_record_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_document_bytes: 64 << 20,
            max_record_bytes: 16 << 20,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormatName {
    Json,
    Yaml,
    Msgpack,
    Csv,
    Xml,
    Spreadsheet,
    Parquet,
    Avro,
    Protobuf,
}

/// A file format with its options, as the file plugins' settings write it
/// (the codec transform's format settings, without a schema registry).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormatForm {
    pub format: FormatName,
    /// JSON written as one value per line (JSON lines), not one array.
    #[serde(default)]
    pub json_lines: bool,
    #[serde(default)]
    pub csv: CsvOptions,
    #[serde(default)]
    pub xml: XmlOptions,
    #[serde(default)]
    pub spreadsheet: SheetOptions,
    #[serde(default)]
    pub parquet: ParquetOptions,
    #[serde(default)]
    pub avro: AvroOptions,
    #[serde(default)]
    pub protobuf: ProtobufOptions,
    /// Uploaded .proto files and descriptor sets.
    #[serde(default)]
    pub proto_files: Vec<String>,
}

/// A checked [`FormatForm`].
#[derive(Debug, Clone)]
pub struct FileFormat {
    pub codec: Codec,
    pub json_lines: bool,
}

impl FormatForm {
    /// The codec, uploads in `dir`; every problem reported.
    pub fn build(&self, dir: &Path) -> Result<FileFormat, Vec<String>> {
        let mut problems = vec![];
        if !self.proto_files.is_empty() && self.format != FormatName::Protobuf {
            problems.push("proto_files: for the protobuf format".into());
        }
        if self.json_lines && self.format != FormatName::Json {
            problems.push("json_lines: for the json format".into());
        }
        let codec = match self.format {
            FormatName::Json => Codec::Text(Format::Json),
            FormatName::Yaml => Codec::Text(Format::Yaml),
            FormatName::Msgpack => Codec::Text(Format::Msgpack),
            FormatName::Csv => {
                let o = &self.csv;
                for (what, c) in [("delimiter", o.delimiter), ("quote", o.quote)]
                    .into_iter()
                    .chain(o.comment.map(|c| ("comment", c)))
                {
                    if !c.is_ascii() {
                        problems.push(format!("csv.{what} must be one ASCII character"));
                    }
                }
                Codec::Text(Format::Csv(o.clone()))
            }
            FormatName::Xml => Codec::Text(Format::Xml(self.xml.clone())),
            FormatName::Spreadsheet => Codec::Sheet(self.spreadsheet.clone()),
            FormatName::Parquet => {
                if self.parquet.row_group_rows == 0 {
                    problems.push("parquet.row_group_rows must be at least 1".into());
                }
                Codec::Parquet(self.parquet.clone())
            }
            FormatName::Avro => match Avro::new(&self.avro, None) {
                Ok(a) => Codec::Avro(Arc::new(a), self.avro.framing),
                Err(e) => {
                    problems.push(e);
                    Codec::Text(Format::Json)
                }
            },
            FormatName::Protobuf => {
                let files: Vec<PathBuf> = self.proto_files.iter().map(|f| dir.join(f)).collect();
                match Protobuf::new(&self.protobuf, &files, None) {
                    Ok(p) => Codec::Protobuf(Arc::new(p), self.protobuf.framing),
                    Err(e) => {
                        problems.push(e);
                        Codec::Text(Format::Json)
                    }
                }
            }
        };
        if problems.is_empty() {
            Ok(FileFormat {
                codec,
                json_lines: self.json_lines,
            })
        } else {
            Err(problems)
        }
    }
}

/// Where a document comes from.
pub enum Input {
    /// A file on this machine (Parquet and spreadsheets need one to stream
    /// or seek).
    File(std::fs::File),
    /// Any byte stream.
    Reader(Box<dyn Read + Send>),
}

impl Input {
    fn into_reader(self) -> Box<dyn Read + Send> {
        match self {
            Input::File(f) => Box::new(f),
            Input::Reader(r) => r,
        }
    }

    fn read_whole(self, limits: &Limits) -> Result<Vec<u8>, Failure> {
        let mut bytes = vec![];
        let max = limits.max_document_bytes;
        self.into_reader()
            .take(max + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| Failure::retryable(format!("reading: {e}")))?;
        if bytes.len() as u64 > max {
            return Err(format!(
                "the document is larger than {max} bytes, and this format and path are read whole (CSV, JSON, MessagePack, XML at a path, Avro and Parquet stream)"
            )
            .into());
        }
        Ok(bytes)
    }
}

type Iter = Box<dyn Iterator<Item = Result<Value, Failure>> + Send>;

/// A document's records, in order. Blocking: read on a blocking thread.
pub struct Records {
    inner: Iter,
    index: u64,
    /// Read record by record, not whole.
    pub streamed: bool,
}

impl Records {
    /// How many records were taken so far (a checkpoint: [`Records::skip_to`]
    /// that many to resume).
    pub fn index(&self) -> u64 {
        self.index
    }

    /// Passes over records until `n` were taken (resuming after a
    /// checkpoint).
    pub fn skip_to(&mut self, n: u64) -> Result<(), Failure> {
        while self.index < n {
            match self.next() {
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e),
                None => break,
            }
        }
        Ok(())
    }
}

impl Iterator for Records {
    type Item = Result<Value, Failure>;

    fn next(&mut self) -> Option<Self::Item> {
        let item = self.inner.next()?;
        self.index += 1;
        Some(item)
    }
}

/// Keys only (no indexes): what streaming readers can follow.
fn keys(path: Option<&DotPath>) -> Option<Vec<String>> {
    match path {
        None => Some(vec![]),
        Some(p) => {
            p.0.iter()
                .map(|s| match s {
                    Segment::Key(k) => Some(k.clone()),
                    Segment::Index(_) => None,
                })
                .collect()
        }
    }
}

/// The records of a document in `codec`, at `path` (see the module docs).
/// Whether [`read`] streams this only from a file (seeking: Parquet);
/// from any other input it reads the document whole.
pub fn wants_file(codec: &Codec, path: Option<&DotPath>) -> bool {
    matches!(codec, Codec::Parquet(_)) && path.is_none()
}

pub fn read(
    codec: &Codec,
    path: Option<&DotPath>,
    input: Input,
    limits: &Limits,
) -> Result<Records, Failure> {
    let streamed = |inner: Iter| Records {
        inner,
        index: 0,
        streamed: true,
    };
    let no_path = path.is_none();
    match codec {
        Codec::Text(Format::Csv(options)) if no_path => {
            let rows =
                flwrs_types::codec::csv::Rows::new(BufReader::new(input.into_reader()), options)?;
            return Ok(streamed(Box::new(rows.map(|r| r.map_err(Failure::from)))));
        }
        Codec::Text(Format::Json) => {
            if let Some(keys) = keys(path) {
                let reader = json::JsonRecords::open(
                    BufReader::new(input.into_reader()),
                    &keys,
                    limits.max_record_bytes,
                )?;
                return Ok(streamed(Box::new(reader)));
            }
        }
        Codec::Text(Format::Msgpack) if no_path => {
            let mut reader = BufReader::new(input.into_reader());
            let mut done = false;
            return Ok(streamed(Box::new(std::iter::from_fn(move || {
                if done {
                    return None;
                }
                match flwrs_types::codec::msgpack::read_value(&mut reader) {
                    Ok(Some(v)) => Some(Ok(v)),
                    Ok(None) => None,
                    Err(e) => {
                        done = true;
                        Some(Err(e.into()))
                    }
                }
            }))));
        }
        Codec::Text(Format::Xml(options)) => {
            if let Some(keys) = keys(path).filter(|k| !k.is_empty()) {
                let reader = xml::XmlRecords::new(
                    BufReader::new(input.into_reader()),
                    keys,
                    options.clone(),
                    limits.max_record_bytes,
                );
                return Ok(streamed(Box::new(reader)));
            }
        }
        Codec::Avro(avro, AvroFraming::Container) if no_path => {
            let reader = avro.read_container(input.into_reader())?;
            return Ok(streamed(reader));
        }
        Codec::Parquet(_) if no_path => {
            if let Input::File(file) = input {
                let rows = crate::formats::parquet::read_file(file)?;
                return Ok(streamed(Box::new(rows.map(|r| r.map_err(Failure::from)))));
            }
            return whole(codec, path, input, limits);
        }
        _ => {}
    }
    whole(codec, path, input, limits)
}

fn whole(
    codec: &Codec,
    path: Option<&DotPath>,
    input: Input,
    limits: &Limits,
) -> Result<Records, Failure> {
    let bytes = input.read_whole(limits)?;
    let at_path = |value: Value| match path {
        None => value,
        Some(p) => p.get(&value).cloned().unwrap_or(Value::Null),
    };
    let items = if path.is_some() || codec.is_xml() {
        vec![at_path(codec.decode(&bytes)?)]
    } else {
        codec.decode_all(&bytes)?
    };
    let records = match <[Value; 1]>::try_from(items) {
        Ok([Value::Array(items)]) => items,
        Ok([Value::Packed(p)]) => p.to_values(),
        Ok([Value::Null]) => vec![],
        Ok([one]) => vec![one],
        Err(items) => items,
    };
    Ok(Records {
        inner: Box::new(records.into_iter().map(Ok)),
        index: 0,
        streamed: false,
    })
}

/// Records as one document (a batch file): JSON lines when asked, else the
/// format's document of a list (rows for CSV, spreadsheets, Parquet, Avro
/// containers). `fields`: the record's fields (columns).
pub fn encode_batch(
    format: &FileFormat,
    records: Vec<Value>,
    fields: &[FieldDefinition],
) -> Result<Vec<u8>, Failure> {
    if format.json_lines {
        let mut out = vec![];
        for r in &records {
            out.extend(flwrs_types::json::encode(r)?.into_bytes());
            out.push(b'\n');
        }
        return Ok(out);
    }
    format.codec.encode(&Value::Array(records), fields)
}

/// Whether records can be appended to a file of this format one at a time:
/// JSON lines, CSV, MessagePack, YAML documents.
pub fn appends(format: &FileFormat) -> bool {
    format.json_lines
        || matches!(
            format.codec,
            Codec::Text(Format::Csv(_) | Format::Msgpack | Format::Yaml)
        )
}

/// One record's bytes to append; `first`: the file is empty (CSV writes its
/// header then). `columns`: CSV's columns when its options name none.
pub fn append_chunk(
    format: &FileFormat,
    record: &Value,
    columns: &[String],
    first: bool,
) -> Result<Vec<u8>, Failure> {
    if format.json_lines {
        let mut out = flwrs_types::json::encode(record)?.into_bytes();
        out.push(b'\n');
        return Ok(out);
    }
    Ok(match &format.codec {
        Codec::Text(Format::Csv(options)) => {
            let mut options = options.clone();
            options.header = options.header && first;
            if options.columns.is_empty() {
                options.columns = columns.to_vec();
            }
            Format::Csv(options).encode(record)?
        }
        Codec::Text(Format::Msgpack) => Format::Msgpack.encode(record)?,
        Codec::Text(Format::Yaml) => {
            let mut out = b"---\n".to_vec();
            out.extend(Format::Yaml.encode(record)?);
            if out.last() != Some(&b'\n') {
                out.push(b'\n');
            }
            out
        }
        _ => {
            return Err(Failure::from(
                "this format can't be appended to record by record (use json_lines, CSV, MessagePack or YAML)",
            ));
        }
    })
}

/// The fields of the records in a sample file (the first `max` records),
/// inferred, with warnings: for configurators.
pub fn infer_fields(
    format: &FileFormat,
    path: Option<&DotPath>,
    sample: &Path,
    max: usize,
) -> Result<(Vec<FieldDefinition>, Vec<String>), String> {
    let file = std::fs::File::open(sample).map_err(|e| e.to_string())?;
    let records =
        read(&format.codec, path, Input::File(file), &Limits::default()).map_err(|e| e.message)?;
    let samples: Vec<Value> = records
        .take(max)
        .collect::<Result<_, _>>()
        .map_err(|e| e.message)?;
    if samples.is_empty() {
        return Err("no records in it".into());
    }
    Ok(flwrs_types::codec::infer::infer_fields(
        &samples,
        format.codec.guesses_text(),
    ))
}

/// JSON: an array's items, or values one after another, streamed by a small
/// tokenizer that finds each value's end; each value then goes through the
/// JSON codec.
mod json {
    use super::*;

    const MAX_DEPTH: usize = flwrs_types::json::MAX_DEPTH + 1;

    enum Mode {
        /// In an array: the first item comes next (or `]`).
        Items {
            first: bool,
        },
        /// Values one after another.
        Values,
        /// One value (at a path), then the end.
        One,
        Done,
    }

    pub struct JsonRecords<R> {
        r: R,
        mode: Mode,
        max: usize,
    }

    fn io(e: std::io::Error) -> Failure {
        Failure::retryable(format!("reading: {e}"))
    }

    impl<R: BufRead> JsonRecords<R> {
        pub fn open(r: R, path: &[String], max: usize) -> Result<Self, Failure> {
            let mut this = JsonRecords {
                r,
                mode: Mode::Done,
                max,
            };
            // Past a UTF-8 byte order mark.
            if this.r.fill_buf().map_err(io)?.starts_with(b"\xEF\xBB\xBF") {
                this.r.consume(3);
            }
            if !this.descend(path)? {
                return Ok(this);
            }
            this.mode = match this.ws()? {
                None => Mode::Done,
                Some(b'[') => {
                    this.r.consume(1);
                    Mode::Items { first: true }
                }
                Some(b'n') if !path.is_empty() => {
                    this.value(None)?;
                    Mode::Done
                }
                Some(_) if path.is_empty() => Mode::Values,
                Some(_) => Mode::One,
            };
            Ok(this)
        }

        fn ws(&mut self) -> Result<Option<u8>, Failure> {
            loop {
                let first = self.r.fill_buf().map_err(io)?.first().copied();
                match first {
                    Some(b) if b.is_ascii_whitespace() => self.r.consume(1),
                    other => return Ok(other),
                }
            }
        }

        fn expect(&mut self, b: u8) -> Result<(), Failure> {
            match self.ws()? {
                Some(c) if c == b => {
                    self.r.consume(1);
                    Ok(())
                }
                Some(c) => {
                    Err(format!("not JSON: `{}` where `{}` belongs", c as char, b as char).into())
                }
                None => Err("not JSON: the document ends early".into()),
            }
        }

        /// Moves to the value at `path` (keys of objects); false: it isn't
        /// there.
        fn descend(&mut self, path: &[String]) -> Result<bool, Failure> {
            for segment in path {
                if self.ws()? != Some(b'{') {
                    return Ok(false);
                }
                self.r.consume(1);
                loop {
                    match self.ws()? {
                        Some(b'}') => return Ok(false),
                        Some(b',') => {
                            self.r.consume(1);
                            continue;
                        }
                        Some(b'"') => {}
                        _ => return Err("not JSON: an object key expected".into()),
                    }
                    let mut key = vec![];
                    self.value(Some(&mut key))?;
                    let key: String = serde_json::from_slice(&key)
                        .map_err(|e| format!("not JSON: a key: {e}"))?;
                    self.expect(b':')?;
                    if key == *segment {
                        break;
                    }
                    self.value(None)?;
                }
            }
            Ok(true)
        }

        /// One whole value from here, copied into `out` (or skipped).
        fn value(&mut self, mut out: Option<&mut Vec<u8>>) -> Result<(), Failure> {
            self.ws()?;
            let (mut depth, mut in_string, mut escaped, mut started) =
                (0usize, false, false, false);
            loop {
                let buf = self.r.fill_buf().map_err(io)?;
                if buf.is_empty() {
                    return if started && depth == 0 && !in_string {
                        Ok(())
                    } else {
                        Err("not JSON: the document ends inside a value".into())
                    };
                }
                let mut used = 0;
                let mut done = false;
                for &b in buf {
                    if started
                        && depth == 0
                        && !in_string
                        && (b.is_ascii_whitespace() || matches!(b, b',' | b']' | b'}'))
                    {
                        done = true; // a number, `true`, … ends
                        break;
                    }
                    used += 1;
                    started = true;
                    if in_string {
                        if escaped {
                            escaped = false;
                        } else if b == b'\\' {
                            escaped = true;
                        } else if b == b'"' {
                            in_string = false;
                            if depth == 0 {
                                done = true;
                                break;
                            }
                        }
                        continue;
                    }
                    match b {
                        b'"' => in_string = true,
                        b'[' | b'{' => {
                            depth += 1;
                            if depth > MAX_DEPTH {
                                return Err(format!(
                                    "JSON nested deeper than {} levels",
                                    MAX_DEPTH - 1
                                )
                                .into());
                            }
                        }
                        b']' | b'}' => {
                            depth = depth
                                .checked_sub(1)
                                .ok_or("not JSON: a closing bracket without its opening one")?;
                            if depth == 0 {
                                done = true;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(out) = out.as_deref_mut() {
                    out.extend_from_slice(&buf[..used]);
                    if out.len() > self.max {
                        return Err(format!("a record is larger than {} bytes", self.max).into());
                    }
                }
                self.r.consume(used);
                if done {
                    return Ok(());
                }
            }
        }

        fn record(&mut self) -> Result<Value, Failure> {
            let mut bytes = vec![];
            self.value(Some(&mut bytes))?;
            Ok(flwrs_types::json::decode(&bytes, None)?)
        }

        fn step(&mut self) -> Result<Option<Value>, Failure> {
            match self.mode {
                Mode::Done => Ok(None),
                Mode::One => {
                    self.mode = Mode::Done;
                    self.record().map(Some)
                }
                Mode::Values => match self.ws()? {
                    None => {
                        self.mode = Mode::Done;
                        Ok(None)
                    }
                    Some(_) => self.record().map(Some),
                },
                Mode::Items { first } => {
                    match self.ws()? {
                        Some(b']') => {
                            self.r.consume(1);
                            self.mode = Mode::Done;
                            return Ok(None);
                        }
                        Some(b',') if !first => self.r.consume(1),
                        Some(_) if first => {}
                        Some(c) => {
                            return Err(format!("not JSON: `{}` between items", c as char).into());
                        }
                        None => return Err("not JSON: the array isn't closed".into()),
                    }
                    self.mode = Mode::Items { first: false };
                    self.record().map(Some)
                }
            }
        }
    }

    impl<R: BufRead> Iterator for JsonRecords<R> {
        type Item = Result<Value, Failure>;

        fn next(&mut self) -> Option<Self::Item> {
            match self.step() {
                Ok(v) => v.map(Ok),
                Err(e) => {
                    self.mode = Mode::Done;
                    Some(Err(e))
                }
            }
        }
    }
}

/// XML: each element at the path (below the root) re-written on its own and
/// decoded as a document, as the XML codec decodes a whole one.
mod xml {
    use super::*;
    use quick_xml::events::Event;

    pub struct XmlRecords<R> {
        reader: quick_xml::Reader<R>,
        path: Vec<String>,
        options: XmlOptions,
        max: usize,
        /// Open elements' names, the root first.
        stack: Vec<String>,
        buf: Vec<u8>,
        done: bool,
    }

    impl<R: BufRead> XmlRecords<R> {
        pub fn new(r: R, path: Vec<String>, options: XmlOptions, max: usize) -> Self {
            Self {
                reader: quick_xml::Reader::from_reader(r),
                path,
                options,
                max,
                stack: vec![],
                buf: vec![],
                done: false,
            }
        }

        fn name(&self, qname: quick_xml::name::QName) -> String {
            if self.options.keep_namespaces {
                qname.into_inner().to_string()
            } else {
                qname.local_name().into_inner().to_string()
            }
        }

        fn at_path(&self, name: &str) -> bool {
            self.stack.len() == self.path.len()
                && !self.stack.is_empty()
                && self.stack[1..] == self.path[..self.path.len() - 1]
                && self.path.last().is_some_and(|l| l == name)
        }

        fn error(&self, e: impl std::fmt::Display) -> Failure {
            format!("not XML: at byte {}: {e}", self.reader.buffer_position()).into()
        }

        /// The element that just started, re-written whole.
        fn capture(&mut self, start: Event<'static>) -> Result<Vec<u8>, Failure> {
            let mut writer = quick_xml::Writer::new(Vec::new());
            let empty = matches!(start, Event::Empty(_));
            writer.write_event(start).map_err(|e| self.error(e))?;
            if empty {
                return Ok(writer.into_inner());
            }
            let mut depth = 1usize;
            let mut buf = vec![];
            loop {
                buf.clear();
                let event = self
                    .reader
                    .read_event_into(&mut buf)
                    .map_err(|e| format!("not XML: {e}"))?;
                match &event {
                    Event::Start(_) => depth += 1,
                    Event::End(_) => depth -= 1,
                    Event::Eof => return Err("not XML: the document ends inside a record".into()),
                    _ => {}
                }
                writer
                    .write_event(event)
                    .map_err(|e| format!("not XML: {e}"))?;
                if writer.get_ref().len() > self.max {
                    return Err(format!("a record is larger than {} bytes", self.max).into());
                }
                if depth == 0 {
                    return Ok(writer.into_inner());
                }
            }
        }

        fn step(&mut self) -> Result<Option<Value>, Failure> {
            loop {
                self.buf.clear();
                let mut buf = std::mem::take(&mut self.buf);
                let event = self
                    .reader
                    .read_event_into(&mut buf)
                    .map_err(|e| self.error(e))?
                    .into_owned();
                self.buf = buf;
                match event {
                    Event::Start(ref s) | Event::Empty(ref s) => {
                        let name = self.name(s.name());
                        if self.at_path(&name) {
                            let fragment = self.capture(event)?;
                            return Ok(Some(flwrs_types::codec::xml::decode(
                                &fragment,
                                &self.options,
                            )?));
                        }
                        if matches!(event, Event::Start(_)) {
                            if self.stack.len() > flwrs_types::codec::MAX_DEPTH {
                                return Err(format!(
                                    "nested deeper than {} levels",
                                    flwrs_types::codec::MAX_DEPTH
                                )
                                .into());
                            }
                            self.stack.push(name);
                        }
                    }
                    Event::End(_) => {
                        self.stack.pop();
                    }
                    Event::Eof => return Ok(None),
                    _ => {}
                }
            }
        }
    }

    impl<R: BufRead> Iterator for XmlRecords<R> {
        type Item = Result<Value, Failure>;

        fn next(&mut self) -> Option<Self::Item> {
            if self.done {
                return None;
            }
            match self.step() {
                Ok(Some(v)) => Some(Ok(v)),
                Ok(None) => {
                    self.done = true;
                    None
                }
                Err(e) => {
                    self.done = true;
                    Some(Err(e))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn format(j: serde_json::Value) -> FileFormat {
        serde_json::from_value::<FormatForm>(j)
            .unwrap()
            .build(Path::new("."))
            .unwrap()
    }

    fn all(
        f: &FileFormat,
        path: Option<&str>,
        input: &[u8],
    ) -> Result<(Vec<serde_json::Value>, bool), String> {
        let path = path.map(|p| DotPath::parse(p).unwrap());
        // A tiny buffer, so values cross buffer boundaries.
        let reader = BufReader::with_capacity(3, std::io::Cursor::new(input.to_vec()));
        let records = read(
            &f.codec,
            path.as_ref(),
            Input::Reader(Box::new(reader)),
            &Limits::default(),
        )
        .map_err(|e| e.message)?;
        let streamed = records.streamed;
        let values = records
            .map(|r| r.map(|v| flwrs_types::json::to_json(&v).unwrap()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.message)?;
        Ok((values, streamed))
    }

    #[test]
    fn json_arrays_lines_and_paths() {
        let f = format(json!({"format": "json"}));
        let (v, s) = all(
            &f,
            None,
            br#" [ {"a": 1, "s": "x,]}\"y"}, [2, {"b": null}], 3 , "t" ] "#,
        )
        .unwrap();
        assert!(s);
        assert_eq!(
            v,
            [
                json!({"a": 1, "s": "x,]}\"y"}),
                json!([2, {"b": null}]),
                json!(3),
                json!("t")
            ]
        );
        let (v, _) = all(&f, None, b"{\"n\":1}\n{\"n\":2}\n\n12\n").unwrap();
        assert_eq!(v, [json!({"n": 1}), json!({"n": 2}), json!(12)]);
        let doc =
            br#"{"meta": {"x": [1, 2]}, "data": {"items": [{"id": 1}, {"id": 2}]}, "tail": 1}"#;
        let (v, _) = all(&f, Some("data.items"), doc).unwrap();
        assert_eq!(v, [json!({"id": 1}), json!({"id": 2})]);
        assert_eq!(
            all(&f, Some("data"), doc).unwrap().0,
            [json!({"items": [{"id": 1}, {"id": 2}]})]
        );
        assert!(all(&f, Some("missing"), doc).unwrap().0.is_empty());
        assert!(all(&f, Some("tail.x"), doc).unwrap().0.is_empty());
        assert!(all(&f, None, b"[]").unwrap().0.is_empty());
        assert!(all(&f, Some("a"), br#"{"a": null}"#).unwrap().0.is_empty());
        assert!(all(&f, None, b"[1, 2").is_err());
        assert!(all(&f, None, b"[1 2]").is_err());
        // An index in the path: read whole.
        let (v, s) = all(&f, Some("data.items[1]"), doc).unwrap();
        assert!(!s);
        assert_eq!(v, [json!({"id": 2})]);
    }

    #[test]
    fn csv_msgpack_and_xml_stream() {
        let f = format(json!({"format": "csv"}));
        let (v, s) = all(&f, None, b"\xEF\xBB\xBFa,b\n1,\n\n3,x\n").unwrap();
        assert!(s);
        assert_eq!(
            v,
            [json!({"a": "1", "b": null}), json!({"a": "3", "b": "x"})]
        );

        let f = format(json!({"format": "msgpack"}));
        let mut bytes = Format::Msgpack.encode(&Value::I64(1)).unwrap();
        bytes.extend(
            Format::Msgpack
                .encode(&Value::String("two".into()))
                .unwrap(),
        );
        assert_eq!(all(&f, None, &bytes).unwrap().0, [json!(1), json!("two")]);

        let f = format(json!({"format": "xml"}));
        let doc = br#"<?xml version="1.0"?><feed xmlns:g="urn:g"><title>t</title>
            <entry id="1"><g:price>2</g:price><name>a &amp; b</name></entry>
            <other><entry>no</entry></other>
            <entry id="2"/></feed>"#;
        let (v, s) = all(&f, Some("entry"), doc).unwrap();
        assert!(s);
        assert_eq!(
            v,
            [
                json!({"@id": "1", "price": "2", "name": "a & b"}),
                json!({"@id": "2"})
            ]
        );
        assert_eq!(all(&f, Some("other.entry"), doc).unwrap().0, [json!("no")]);
        // No path: the document, whole.
        let (v, s) = all(&f, None, doc).unwrap();
        assert!(!s);
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn whole_reads_and_limits() {
        let f = format(json!({"format": "yaml"}));
        let (v, s) = all(&f, None, b"a: 1\n---\na: 2\n").unwrap();
        assert!(!s);
        assert_eq!(v, [json!({"a": 1}), json!({"a": 2})]);
        let reader = Input::Reader(Box::new(std::io::Cursor::new(vec![b' '; 100])));
        let limits = Limits {
            max_document_bytes: 10,
            ..Limits::default()
        };
        assert!(read(&f.codec, None, reader, &limits).is_err());
        let f = format(json!({"format": "json"}));
        let big = format!("[\"{}\"]", "x".repeat(100));
        let limits = Limits {
            max_record_bytes: 50,
            ..Limits::default()
        };
        let mut r = read(
            &f.codec,
            None,
            Input::Reader(Box::new(std::io::Cursor::new(big.into_bytes()))),
            &limits,
        )
        .unwrap();
        assert!(r.next().unwrap().is_err());
    }

    #[test]
    fn checkpoints_skip() {
        let f = format(json!({"format": "json"}));
        let mut r = read(
            &f.codec,
            None,
            Input::Reader(Box::new(std::io::Cursor::new(b"[1,2,3,4]".to_vec()))),
            &Limits::default(),
        )
        .unwrap();
        r.skip_to(2).unwrap();
        assert_eq!(r.index(), 2);
        assert_eq!(r.next().unwrap().unwrap(), Value::I64(3));
    }

    #[test]
    fn writing_batches_and_appends() {
        let rows = vec![
            Value::Object(vec![
                ("a".into(), Value::I64(1)),
                ("b".into(), Value::String("x".into())),
            ]),
            Value::Object(vec![("a".into(), Value::I64(2))]),
        ];
        let lines = format(json!({"format": "json", "json_lines": true}));
        assert_eq!(
            encode_batch(&lines, rows.clone(), &[]).unwrap(),
            b"{\"a\":1,\"b\":\"x\"}\n{\"a\":2}\n"
        );
        assert!(appends(&lines));
        let csv = format(json!({"format": "csv"}));
        let cols = ["a".to_string(), "b".to_string()];
        let mut out = append_chunk(&csv, &rows[0], &cols, true).unwrap();
        out.extend(append_chunk(&csv, &rows[1], &cols, false).unwrap());
        assert_eq!(String::from_utf8(out).unwrap(), "a,b\n1,x\n2,\n");
        let yaml = format(json!({"format": "yaml"}));
        let mut out = append_chunk(&yaml, &rows[0], &[], true).unwrap();
        out.extend(append_chunk(&yaml, &rows[1], &[], false).unwrap());
        let (v, _) = all(&yaml, None, &out).unwrap();
        assert_eq!(v.len(), 2);
        let xml = format(json!({"format": "xml"}));
        assert!(!appends(&xml));
        assert!(append_chunk(&xml, &rows[0], &[], true).is_err());
        assert!(
            serde_json::from_value::<FormatForm>(json!({"format": "csv", "json_lines": true}))
                .unwrap()
                .build(Path::new("."))
                .is_err()
        );
    }

    #[cfg(feature = "parquet")]
    #[test]
    fn parquet_files_stream() {
        let f = format(json!({"format": "parquet"}));
        let fields = vec![FieldDefinition {
            key: "n".into(),
            r#type: flwrs_plugin::schema::payload::field_type::Enum::I64 as i32,
            ..Default::default()
        }];
        let rows: Vec<Value> = (0..5)
            .map(|n| Value::Object(vec![("n".into(), Value::I64(n))]))
            .collect();
        let bytes = encode_batch(&f, rows, &fields).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.parquet");
        std::fs::write(&path, bytes).unwrap();
        let r = read(
            &f.codec,
            None,
            Input::File(std::fs::File::open(&path).unwrap()),
            &Limits::default(),
        )
        .unwrap();
        assert!(r.streamed);
        assert_eq!(r.count(), 5);
        let (fields, _) = infer_fields(&f, None, &path, 10).unwrap();
        assert_eq!(fields[0].key, "n");
    }

    #[cfg(feature = "avro")]
    #[test]
    fn avro_containers_stream() {
        let schema =
            r#"{"type": "record", "name": "R", "fields": [{"name": "n", "type": "long"}]}"#;
        let f = format(json!({"format": "avro", "avro": {"schema": schema}}));
        let rows: Vec<Value> = (0..3)
            .map(|n| Value::Object(vec![("n".into(), Value::I64(n))]))
            .collect();
        let bytes = encode_batch(&f, rows, &[]).unwrap();
        // Read without a schema: as written.
        let plain = format(json!({"format": "avro"}));
        let (v, s) = all(&plain, None, &bytes).unwrap();
        assert!(s);
        assert_eq!(v, [json!({"n": 0}), json!({"n": 1}), json!({"n": 2})]);
        assert_eq!(all(&f, None, &bytes).unwrap().0.len(), 3);
    }
}

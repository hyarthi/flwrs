//! Writing events: one file per event ([`Mode::PerEvent`], written whole),
//! appended to ([`Mode::Append`], files kept open), or batches of records
//! ([`Mode::Batch`]). A batch's records are kept in a spool file in the
//! node's folder (an event is acknowledged once it's there, synced), and
//! the batch is written as one file once it holds `max_records` records or
//! `max_bytes` bytes, or `max_age` after its first record. Spooled batches
//! survive a restart; open ones are written when the node stops.

use crate::settings::{Mode, Settings, Write};
use flwrs_codec::formats::Codec;
use flwrs_codec::stream::{FileFormat, append_chunk, encode_batch};
use flwrs_plugin::plugin::blob::Blobs;
use flwrs_plugin::plugin::trace;
use flwrs_plugin::schema::payload::{FieldDefinition, field_type::Enum as FieldType};
use flwrs_plugin_kit::binary::BinaryError;
use flwrs_plugin_kit::storage::template::Context;
use flwrs_plugin_kit::storage::{Appender, Location, StorageError, Written, check_key};
use flwrs_types::value::Value;
use jiff::Timestamp;
use std::collections::BTreeMap;
use std::io::{BufRead, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The spool folder, in the node's folder.
pub const SPOOL: &str = ".flwrs-file-sink";

/// Why an event wasn't written; `retry`: it may be written later.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub message: String,
    pub retry: bool,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl Failure {
    pub fn final_(message: impl Into<String>) -> Self {
        Failure {
            message: message.into(),
            retry: false,
        }
    }
}

impl From<StorageError> for Failure {
    fn from(e: StorageError) -> Self {
        Failure {
            retry: e.retryable(),
            message: e.message,
        }
    }
}

impl From<BinaryError> for Failure {
    fn from(e: BinaryError) -> Self {
        Failure {
            retry: e.retryable,
            message: e.message,
        }
    }
}

/// What a path is made from besides the payload.
#[derive(Debug, Clone, Copy, Default)]
pub struct Meta<'a> {
    pub event_id: &'a str,
    pub trace_id: &'a str,
    pub create_time: Option<Timestamp>,
}

pub struct Engine {
    settings: Settings,
    location: Arc<dyn Location>,
    node_id: String,
    /// The records' fields (write record).
    fields: Vec<FieldDefinition>,
    /// The record as one OBJECT field (the spool's records are read by it).
    record: FieldDefinition,
    spool: PathBuf,
    inner: tokio::sync::Mutex<Inner>,
    /// The plugin's blobs: content given as a blob reference is read
    /// through them.
    blobs: parking_lot::Mutex<Blobs>,
}

#[derive(Default)]
struct Inner {
    /// Files open for appending, the most recently used last.
    open: Vec<(String, Box<dyn Appender>)>,
    /// Batches by the file they become.
    batches: BTreeMap<String, Batch>,
}

struct Batch {
    /// The file it becomes.
    path: String,
    spool: PathBuf,
    file: Option<std::fs::File>,
    records: u64,
    bytes: u64,
    /// When its first record came.
    start: Instant,
    /// A write that failed and may work later: not before then.
    retry_at: Option<Instant>,
}

/// The first line of a spool file.
#[derive(serde::Serialize, serde::Deserialize)]
struct Header {
    path: String,
    start_time: i64,
}

const RETRY_DELAY: Duration = Duration::from_secs(5);

impl Engine {
    /// The engine; `fields`: the records' fields (write record); `spool`:
    /// where batches are kept (their files are picked up again).
    pub fn new(
        settings: Settings,
        location: Arc<dyn Location>,
        node_id: String,
        fields: Vec<FieldDefinition>,
        spool: PathBuf,
    ) -> Result<Engine, String> {
        let record = FieldDefinition {
            r#type: FieldType::Object as i32,
            object_fields: fields.clone(),
            ..Default::default()
        };
        let mut inner = Inner::default();
        if settings.mode == Mode::Batch {
            std::fs::create_dir_all(&spool).map_err(|e| format!("{}: {e}", spool.display()))?;
            inner.batches = recover(&spool)?;
        }
        Ok(Engine {
            settings,
            location,
            node_id,
            fields,
            record,
            spool,
            inner: tokio::sync::Mutex::new(inner),
            blobs: parking_lot::Mutex::new(Blobs::default()),
        })
    }

    /// The plugin's blobs (from its `InitializeRequest`).
    pub fn set_blobs(&self, blobs: Blobs) {
        *self.blobs.lock() = blobs;
    }

    /// A content field's bytes, a blob reference read through the hub.
    async fn content(&self, value: &Value, field: &str) -> Result<Vec<u8>, Failure> {
        match content(value, field)? {
            Content::Data(data) => Ok(data),
            Content::Blob(r) => {
                let blobs = self.blobs.lock().clone();
                Ok(blobs.read(&r).await.map_err(BinaryError::from)?)
            }
        }
    }

    /// Writes (or spools) one event.
    pub async fn consume(&self, value: &Value, meta: Meta<'_>) -> Result<(), Failure> {
        let key = self
            .settings
            .path
            .render(&Context {
                payload: value,
                event_id: meta.event_id,
                trace_id: meta.trace_id,
                node_id: &self.node_id,
                create_time: meta.create_time,
                tz: &self.settings.tz,
            })
            .map_err(|e| Failure::final_(format!("path: {e}")))?;
        check_key(&key).map_err(|e| Failure::final_(format!("path {key:?}: {}", e.message)))?;
        if key.is_empty() {
            return Err(Failure::final_("path: the root isn't a file"));
        }
        let name = match self.settings.mode {
            Mode::PerEvent => "write",
            Mode::Append => "append",
            Mode::Batch => "spool",
        };
        trace::client(name)
            .with("file.path", &key)
            .run(self.write(key, value))
            .await
    }

    async fn write(&self, key: String, value: &Value) -> Result<(), Failure> {
        match self.settings.mode {
            Mode::PerEvent => {
                let data = match &self.settings.write {
                    Write::Content { field, .. } => self.content(value, field).await?,
                    Write::Record { format } => self.one(format, value)?,
                };
                match self
                    .location
                    .put(&key, data, self.settings.if_exists)
                    .await?
                {
                    Written::At(at) => log::debug!("wrote {at}"),
                    Written::Skipped => log::debug!("{key} is there: skipped"),
                }
                Ok(())
            }
            Mode::Append => self.append(&key, value).await,
            Mode::Batch => self.spool(&key, value).await,
        }
    }

    /// One record's bytes, as a whole file.
    fn one(&self, format: &FileFormat, value: &Value) -> Result<Vec<u8>, Failure> {
        let value = &ordered(value.clone(), &self.fields);
        let encoded = match &format.codec {
            // Row formats: a file of one row.
            Codec::Sheet(_) | Codec::Parquet(_) => {
                encode_batch(format, vec![value.clone()], &self.fields)
            }
            _ if format.json_lines => encode_batch(format, vec![value.clone()], &self.fields),
            codec => codec.encode(value, &self.fields),
        };
        encoded.map_err(|e| Failure::final_(e.message))
    }

    async fn append(&self, key: &str, value: &Value) -> Result<(), Failure> {
        // Content read first: a blob isn't read while the files are locked.
        let content = match &self.settings.write {
            Write::Content { field, .. } => {
                let mut data = self.content(value, field).await?;
                data.extend_from_slice(&self.settings.separator);
                Some(data)
            }
            Write::Record { .. } => None,
        };
        let mut inner = self.inner.lock().await;
        let at = match inner.open.iter().position(|(k, _)| k == key) {
            Some(i) => {
                let entry = inner.open.remove(i);
                inner.open.push(entry);
                inner.open.len() - 1
            }
            None => {
                if inner.open.len() >= self.settings.max_open_files {
                    inner.open.remove(0);
                }
                let appender = self.location.appender(key).await?;
                inner.open.push((key.to_string(), appender));
                inner.open.len() - 1
            }
        };
        let appender = &mut inner.open[at].1;
        let data = match (&self.settings.write, content) {
            (_, Some(data)) => data,
            (Write::Content { .. }, None) => unreachable!("read above"),
            (Write::Record { format }, None) => {
                let columns: Vec<String> = self.fields.iter().map(|f| f.key.clone()).collect();
                let value = ordered(value.clone(), &self.fields);
                append_chunk(format, &value, &columns, appender.is_empty())
                    .map_err(|e| Failure::final_(e.message))?
            }
        };
        let written = match appender.write(&data).await {
            Ok(()) => appender.sync().await,
            Err(e) => Err(e),
        };
        if let Err(e) = written {
            // Opened again for the next event (it may have been moved away).
            inner.open.remove(at);
            return Err(e.into());
        }
        Ok(())
    }

    async fn spool(&self, key: &str, value: &Value) -> Result<(), Failure> {
        let mut line = flwrs_types::json::encode(value)
            .map_err(|e| Failure::final_(format!("the record: {e}")))?
            .into_bytes();
        line.push(b'\n');
        let mut inner = self.inner.lock().await;
        if !inner.batches.contains_key(key) {
            let batch = self.new_batch(key).map_err(|e| Failure {
                message: e,
                retry: true,
            })?;
            inner.batches.insert(key.to_string(), batch);
        }
        let batch = inner.batches.get_mut(key).expect("just inserted");
        let file = match &mut batch.file {
            Some(f) => f,
            None => batch.file.insert(
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&batch.spool)
                    .map_err(|e| spool_error(&batch.spool, e))?,
            ),
        };
        file.write_all(&line)
            .and_then(|()| file.sync_data())
            .map_err(|e| spool_error(&batch.spool, e))?;
        batch.records += 1;
        batch.bytes += line.len() as u64;
        let roll = &self.settings.roll;
        if batch.records >= roll.max_records || batch.bytes >= roll.max_bytes {
            self.roll(&mut inner, key).await;
        }
        Ok(())
    }

    fn new_batch(&self, key: &str) -> Result<Batch, String> {
        let spool = self.spool.join(format!("{}.jsonl", ulid::Ulid::generate()));
        let header = Header {
            path: key.into(),
            start_time: Timestamp::now().as_millisecond(),
        };
        let mut file =
            std::fs::File::create(&spool).map_err(|e| format!("{}: {e}", spool.display()))?;
        let mut text = serde_json::to_vec(&header).map_err(|e| e.to_string())?;
        text.push(b'\n');
        file.write_all(&text)
            .and_then(|()| file.sync_data())
            .map_err(|e| format!("{}: {e}", spool.display()))?;
        Ok(Batch {
            path: key.into(),
            spool,
            file: Some(file),
            records: 0,
            bytes: 0,
            start: Instant::now(),
            retry_at: None,
        })
    }

    /// Writes the batches that are due (`max_age`, or a retry); every
    /// second or so.
    pub async fn tick(&self) {
        self.tick_at(Instant::now()).await
    }

    /// [`Engine::tick`] as if it were `now`.
    pub(crate) async fn tick_at(&self, now: Instant) {
        let mut inner = self.inner.lock().await;
        let due: Vec<String> = inner
            .batches
            .iter()
            .filter(|(_, b)| match b.retry_at {
                Some(at) => at <= now,
                None => now.duration_since(b.start) >= self.settings.roll.max_age,
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in due {
            self.roll(&mut inner, &key).await;
        }
    }

    /// Writes every batch (the node stops), and closes appended files.
    pub async fn flush(&self) {
        let mut inner = self.inner.lock().await;
        let keys: Vec<String> = inner.batches.keys().cloned().collect();
        for key in keys {
            self.roll(&mut inner, &key).await;
        }
        inner.open.clear();
    }

    /// Batches waiting (spooled): for tests and stats.
    pub async fn pending(&self) -> Vec<(String, u64)> {
        let inner = self.inner.lock().await;
        inner
            .batches
            .iter()
            .map(|(k, b)| (k.clone(), b.records))
            .collect()
    }

    /// Writes one batch's file. Failures are logged: one that may pass
    /// keeps the batch (tried again after a while, more records joining
    /// it), one that won't moves its spool file to `failed/`.
    async fn roll(&self, inner: &mut Inner, key: &str) {
        let Some(mut batch) = inner.batches.remove(key) else {
            return;
        };
        batch.file = None;
        if batch.records == 0 {
            let _ = std::fs::remove_file(&batch.spool);
            return;
        }
        let key = batch.path.clone();
        match self.write_batch(&key, &batch.spool).await {
            Ok(Written::At(at)) => {
                log::debug!("wrote {at} ({} records)", batch.records);
                let _ = std::fs::remove_file(&batch.spool);
            }
            Ok(Written::Skipped) => {
                log::warn!(
                    "{key} is there: a batch of {} records wasn't written (if_exists skip)",
                    batch.records
                );
                let _ = std::fs::remove_file(&batch.spool);
            }
            Err(e) if e.retry => {
                log::warn!(
                    "{key}: a batch of {} records wasn't written, tried again later: {}",
                    batch.records,
                    e.message
                );
                batch.retry_at = Some(Instant::now() + RETRY_DELAY);
                inner.batches.insert(map_key(&inner.batches, &batch), batch);
            }
            Err(e) => {
                let failed = self.spool.join("failed");
                let to = failed.join(batch.spool.file_name().expect("a spool file"));
                let kept = std::fs::create_dir_all(&failed)
                    .and_then(|()| std::fs::rename(&batch.spool, &to));
                log::error!(
                    "{key}: a batch of {} records can't be written: {} (its records: {})",
                    batch.records,
                    e.message,
                    match kept {
                        Ok(()) => to.display().to_string(),
                        Err(k) => format!("not kept: {k}"),
                    }
                );
            }
        }
    }

    async fn write_batch(&self, key: &str, spool: &Path) -> Result<Written, Failure> {
        let Write::Record { format } = &self.settings.write else {
            unreachable!("batches are records")
        };
        // The encoded file is kept while its upload may resume (a large one,
        // in parts, to an object store), and used again as long as no record
        // joined the batch since (encoding again needn't give the same bytes).
        let tmp = spool.with_extension("out");
        let made_from = spool.with_extension("outof");
        let state = spool.with_extension("upload");
        let spool_len = std::fs::metadata(spool)
            .map_err(|e| spool_error(spool, e))?
            .len()
            .to_string();
        let current =
            tmp.exists() && std::fs::read_to_string(&made_from).is_ok_and(|n| n == spool_len);
        if !current {
            let records = read_spool(spool, &self.record)?
                .into_iter()
                .map(|r| ordered(r, &self.fields))
                .collect();
            let data = encode_batch(format, records, &self.fields)
                .map_err(|e| Failure::final_(e.message))?;
            std::fs::write(&tmp, data).map_err(|e| spool_error(&tmp, e))?;
            std::fs::write(&made_from, &spool_len).map_err(|e| spool_error(&made_from, e))?;
        }
        let written = self
            .location
            .put_file_resumable(key, &tmp, self.settings.if_exists, &state)
            .await;
        if !matches!(&written, Err(e) if e.retryable()) {
            for file in [&tmp, &made_from, &state] {
                let _ = std::fs::remove_file(file);
            }
        }
        Ok(written?)
    }
}

/// A record with its fields in the schema's order, nested objects too
/// (values decoded from JSON, and nested objects, come with sorted keys);
/// fields the schema doesn't name go last.
fn ordered(value: Value, fields: &[FieldDefinition]) -> Value {
    match value {
        Value::Object(mut items) if !fields.is_empty() => {
            let place = |key: &str| {
                fields
                    .iter()
                    .position(|f| f.key == key)
                    .unwrap_or(usize::MAX)
            };
            items.sort_by_key(|(k, _)| place(k));
            Value::Object(
                items
                    .into_iter()
                    .map(|(k, v)| {
                        let def = fields.iter().find(|f| f.key == k);
                        let v = match def {
                            Some(d) => ordered_field(v, d),
                            None => v,
                        };
                        (k, v)
                    })
                    .collect(),
            )
        }
        other => other,
    }
}

fn ordered_field(value: Value, def: &FieldDefinition) -> Value {
    match value {
        Value::Object(_) => ordered(value, &def.object_fields),
        Value::Array(items) => match def.nested_type_definition.as_deref() {
            Some(element) => Value::Array(
                items
                    .into_iter()
                    .map(|v| ordered_field(v, element))
                    .collect(),
            ),
            None => Value::Array(items),
        },
        other => other,
    }
}

/// A content field's value: bytes, or a blob to read.
enum Content {
    Data(Vec<u8>),
    Blob(flwrs_plugin::schema::payload::BlobRef),
}

/// A content field's bytes (BYTES or STRING), or its blob reference.
fn content(value: &Value, field: &str) -> Result<Content, Failure> {
    let Value::Object(fields) = value else {
        return Err(Failure::final_("the payload isn't an object"));
    };
    match fields.iter().find(|(k, _)| k == field).map(|(_, v)| v) {
        Some(Value::Bytes(b)) => Ok(Content::Data(b.clone())),
        Some(Value::String(s)) => Ok(Content::Data(s.clone().into_bytes())),
        Some(Value::Blob(r)) => Ok(Content::Blob(r.clone())),
        None | Some(Value::Null) => Err(Failure::final_(format!("the event has no {field}"))),
        Some(other) => Err(Failure::final_(format!(
            "{field} is a {}, not bytes, text or a blob",
            other.type_name()
        ))),
    }
}

fn spool_error(path: &Path, e: std::io::Error) -> Failure {
    Failure {
        message: format!("the spool file {}: {e}", path.display()),
        retry: true,
    }
}

/// A spool file's records.
fn read_spool(path: &Path, record: &FieldDefinition) -> Result<Vec<Value>, Failure> {
    let file = std::fs::File::open(path).map_err(|e| spool_error(path, e))?;
    let mut records = vec![];
    for (n, line) in std::io::BufReader::new(file)
        .split(b'\n')
        .enumerate()
        .skip(1)
    {
        let line = line.map_err(|e| spool_error(path, e))?;
        if line.is_empty() {
            continue;
        }
        records.push(
            flwrs_types::json::decode(&line, Some(record))
                .map_err(|e| Failure::final_(format!("{} line {}: {e}", path.display(), n + 1)))?,
        );
    }
    Ok(records)
}

/// The batches a spool folder holds (after a restart). A record cut short
/// by a crash (no line end) is dropped: it wasn't acknowledged.
fn recover(spool: &Path) -> Result<BTreeMap<String, Batch>, String> {
    let mut batches = BTreeMap::new();
    let entries = std::fs::read_dir(spool).map_err(|e| format!("{}: {e}", spool.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        match path.extension().and_then(|e| e.to_str()) {
            // A batch's encoded file and its upload's state: kept for its
            // upload to resume, unless the batch is gone.
            Some("out" | "outof" | "upload") => {
                if !path.with_extension("jsonl").exists() {
                    let _ = std::fs::remove_file(&path);
                }
                continue;
            }
            Some("jsonl") => {}
            _ => continue,
        }
        let text = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let Some(end) = text.iter().position(|&b| b == b'\n') else {
            let _ = std::fs::remove_file(&path);
            continue;
        };
        let Ok(header) = serde_json::from_slice::<Header>(&text[..end]) else {
            log::warn!("{}: not a spool file, left alone", path.display());
            continue;
        };
        let complete = text
            .iter()
            .rposition(|&b| b == b'\n')
            .expect("a header line")
            + 1;
        if complete < text.len() {
            let f = std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .and_then(|f| f.set_len(complete as u64).map(|()| f));
            if let Err(e) = f {
                return Err(format!("{}: {e}", path.display()));
            }
        }
        let body = &text[end + 1..complete];
        let records = body.iter().filter(|&&b| b == b'\n').count() as u64;
        let age = Timestamp::now()
            .as_millisecond()
            .saturating_sub(header.start_time)
            .max(0);
        let start = Instant::now()
            .checked_sub(Duration::from_millis(age as u64))
            .unwrap_or_else(Instant::now);
        let batch = Batch {
            path: header.path.clone(),
            spool: path.clone(),
            file: None,
            records,
            bytes: body.len() as u64,
            start,
            retry_at: None,
        };
        batches.insert(map_key(&batches, &batch), batch);
    }
    Ok(batches)
}

/// A batch's key among the batches: its path, or (a batch for that path is
/// there already: a write that failed, then new records) its path and spool
/// file, so new records don't join it.
fn map_key(batches: &BTreeMap<String, Batch>, batch: &Batch) -> String {
    if batches.contains_key(&batch.path) {
        format!("{}\u{0}{}", batch.path, batch.spool.display())
    } else {
        batch.path.clone()
    }
}

#[cfg(test)]
mod tests;

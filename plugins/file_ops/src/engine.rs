//! Per event: the steps run in order on the location, each at paths made
//! from the event, their results added to the payload as the out schema
//! says. A step that fails stops the rest (those before it stay done): a
//! failure that may pass (the network, a busy store) is a retryable NACK, so
//! the hub sends the event again; any other goes by `on_error`.

use crate::settings::{OnError, Settings, StepOp, StepSpec};
use flwrs_plugin::plugin::blob::Blobs;
use flwrs_plugin::plugin::trace;
use flwrs_plugin::schema::payload::{PluginPayload, SchemaDefinition};
use flwrs_plugin_kit::binary::{self, BinaryError};
use flwrs_plugin_kit::storage::template::Context;
use flwrs_plugin_kit::storage::{Entry, ErrorKind, Location, StorageError, Written};
use flwrs_types::value::{Value, coerce_payload};
use jiff::Timestamp;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;

/// Where copies are staged (in the node's folder).
pub const STAGING: &str = ".flwrs-file-ops";

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Out(PluginPayload),
    /// Left out (`on_error: drop`): why.
    Dropped(String),
    /// Refused: why, and whether a redelivery may work.
    Refused {
        message: String,
        retry: bool,
    },
}

/// The event's ids and time, for the path templates.
#[derive(Debug, Clone, Copy, Default)]
pub struct Meta<'a> {
    pub event_id: &'a str,
    pub trace_id: &'a str,
    pub create_time: Option<Timestamp>,
}

/// Why a step failed.
struct Failure {
    message: String,
    retry: bool,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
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

fn final_(message: impl Into<String>) -> Failure {
    Failure {
        message: message.into(),
        retry: false,
    }
}

pub struct Engine {
    location: Arc<dyn Location>,
    settings: Settings,
    output: SchemaDefinition,
    node_id: String,
    staging: PathBuf,
    drops: Drops,
    /// Blobs read (`write` from a `BLOB_REF`) and made (`binary_as: blob`).
    blobs: Blobs,
}

/// Drops are logged at most once a minute.
struct Drops {
    last: Option<Instant>,
    since: u64,
}

fn datetime(ms: i64) -> Value {
    Value::DateTime(pbjson_types::Timestamp {
        seconds: ms.div_euclid(1000),
        nanos: (ms.rem_euclid(1000) * 1_000_000) as i32,
    })
}

/// A file's entry as `stat` and `list` give it.
fn entry_value(e: &Entry) -> Value {
    Value::Object(vec![
        ("path".into(), Value::String(e.key.clone())),
        ("name".into(), Value::String(e.name().to_string())),
        ("size".into(), Value::U64(e.size)),
        (
            "modify_time".into(),
            e.modify_time.map_or(Value::Null, datetime),
        ),
        (
            "etag".into(),
            e.etag.clone().map_or(Value::Null, Value::String),
        ),
    ])
}

fn written(w: Written) -> Value {
    match w {
        Written::At(key) => Value::String(key),
        Written::Skipped => Value::Null,
    }
}

impl Engine {
    pub fn new(
        location: Arc<dyn Location>,
        settings: Settings,
        output: SchemaDefinition,
        node_id: String,
    ) -> Engine {
        Engine {
            location,
            settings,
            output,
            node_id,
            staging: PathBuf::from(STAGING),
            drops: Drops {
                last: None,
                since: 0,
            },
            blobs: Blobs::default(),
        }
    }

    /// The plugin's blobs (from its `InitializeRequest`).
    pub fn set_blobs(&mut self, blobs: Blobs) {
        self.blobs = blobs;
    }

    /// Copies are staged in `dir` (default [`STAGING`], in the working
    /// directory: the node's folder).
    pub fn with_staging(mut self, dir: PathBuf) -> Self {
        self.staging = dir;
        self
    }

    pub fn describe(&self) -> String {
        self.location.describe()
    }

    pub async fn process(&mut self, payload: Value, meta: Meta<'_>) -> Outcome {
        let mut fields: Vec<(String, Value)> = vec![];
        let mut failed = None;
        for (i, step) in self.settings.steps.iter().enumerate() {
            match self.step(step, &payload, meta).await {
                Ok(value) => {
                    if let Some(output) = &step.output {
                        fields.push((output.clone(), value));
                    }
                }
                Err(f) => {
                    failed = Some(Failure {
                        message: format!("steps[{i}] ({}): {}", op_name(&step.op), f.message),
                        retry: f.retry,
                    });
                    break;
                }
            }
        }
        if let Some(f) = failed {
            if f.retry {
                return Outcome::Refused {
                    message: f.message,
                    retry: true,
                };
            }
            match self.settings.on_error {
                OnError::Nack => {
                    return Outcome::Refused {
                        message: f.message,
                        retry: false,
                    };
                }
                OnError::Drop => {
                    self.drops.since += 1;
                    if self
                        .drops
                        .last
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
                    {
                        log::warn!(
                            "{} event(s) dropped; the last: {}",
                            self.drops.since,
                            f.message
                        );
                        self.drops = Drops {
                            last: Some(Instant::now()),
                            since: 0,
                        };
                    }
                    return Outcome::Dropped(f.message);
                }
                OnError::Emit => {
                    fields.push((self.settings.error_field.clone(), Value::String(f.message)));
                }
            }
        }
        let Value::Object(mut out) = payload else {
            return Outcome::Refused {
                message: "the payload isn't an object".into(),
                retry: false,
            };
        };
        for (key, value) in fields {
            match out.iter_mut().find(|(k, _)| *k == key) {
                Some(slot) => slot.1 = value,
                None => out.push((key, value)),
            }
        }
        match coerce_payload(Value::Object(out), &self.output).and_then(Value::into_payload) {
            Ok(p) => Outcome::Out(p),
            Err(e) => Outcome::Refused {
                message: format!("the output doesn't fit the out schema: {e}"),
                retry: false,
            },
        }
    }

    fn render(
        &self,
        template: &flwrs_plugin_kit::storage::template::Template,
        payload: &Value,
        meta: Meta<'_>,
    ) -> Result<String, Failure> {
        template
            .render(&Context {
                payload,
                event_id: meta.event_id,
                trace_id: meta.trace_id,
                node_id: &self.node_id,
                create_time: meta.create_time,
                tz: &self.settings.tz,
            })
            .map_err(final_)
    }

    async fn step(
        &self,
        step: &StepSpec,
        payload: &Value,
        meta: Meta<'_>,
    ) -> Result<Value, Failure> {
        let key = match &step.path {
            Some(path) => self.render(path, payload, meta)?,
            None => String::new(),
        };
        trace::client(op_name(&step.op))
            .with("file.path", &key)
            .run(self.run_step(step, payload, meta, &key))
            .await
    }

    async fn run_step(
        &self,
        step: &StepSpec,
        payload: &Value,
        meta: Meta<'_>,
        key: &str,
    ) -> Result<Value, Failure> {
        let key = key.to_string();
        let loc = self.location.as_ref();
        match &step.op {
            StepOp::Read {
                as_text,
                max_bytes,
                required,
            } => {
                let reader = match loc.read(&key, 0).await {
                    Err(e) if e.kind == ErrorKind::NotFound && !required => {
                        return Ok(Value::Null);
                    }
                    other => other?,
                };
                let mut data = vec![];
                reader
                    .take(max_bytes + 1)
                    .read_to_end(&mut data)
                    .await
                    .map_err(|e| flwrs_plugin_kit::storage::transfer::reader_error(&key, e))?;
                if data.len() as u64 > *max_bytes {
                    return Err(final_(format!("{key}: over max_bytes ({max_bytes})")));
                }
                if *as_text {
                    String::from_utf8(data)
                        .map(Value::String)
                        .map_err(|_| final_(format!("{key}: not UTF-8 text (as_text)")))
                } else {
                    let made = binary::make(data, self.settings.binary_as, "", &self.blobs).await?;
                    Ok(flwrs_types::value::from_field_value(Some(&made)))
                }
            }
            StepOp::Stat => Ok(loc
                .stat(&key)
                .await?
                .as_ref()
                .map_or(Value::Null, entry_value)),
            StepOp::List {
                recursive,
                filter,
                max_entries,
            } => {
                let prefix = key.trim_end_matches('/');
                let mut entries: Vec<Entry> = loc
                    .list(prefix, *recursive)
                    .await?
                    .into_iter()
                    .filter(|e| {
                        let rel = e
                            .key
                            .strip_prefix(prefix)
                            .unwrap_or(&e.key)
                            .trim_start_matches('/');
                        filter.matches(rel)
                    })
                    .collect();
                entries.sort_by(|a, b| a.key.cmp(&b.key));
                if entries.len() as u64 > *max_entries {
                    return Err(final_(format!(
                        "{}: more than max_entries ({max_entries}) files",
                        if prefix.is_empty() {
                            "the root"
                        } else {
                            prefix
                        }
                    )));
                }
                Ok(Value::Array(entries.iter().map(entry_value).collect()))
            }
            StepOp::Write { from, if_exists } => {
                let data = match from.get(payload) {
                    Some(Value::Bytes(b)) => b.clone(),
                    Some(Value::String(s)) => s.clone().into_bytes(),
                    Some(Value::Blob(r)) => self
                        .blobs
                        .read(r)
                        .await
                        .map_err(|e| Failure::from(BinaryError::from(e)))?,
                    None | Some(Value::Null) => {
                        return Err(final_(format!("the event has no {from}")));
                    }
                    Some(v) => {
                        return Err(final_(format!(
                            "{from}: a {}, not bytes, text or a blob",
                            v.type_name()
                        )));
                    }
                };
                Ok(written(loc.put(&key, data, *if_exists).await?))
            }
            StepOp::Delete => {
                let there = loc.stat(&key).await?.is_some();
                loc.delete(&key).await?;
                Ok(Value::Bool(there))
            }
            StepOp::Copy { to, if_exists } => {
                let to = self.render(to, payload, meta)?;
                Ok(written(self.copy(&key, &to, *if_exists).await?))
            }
            StepOp::Move { to, if_exists } => {
                let to = self.render(to, payload, meta)?;
                Ok(written(loc.rename(&key, &to, *if_exists).await?))
            }
        }
    }

    /// A copy: read into a file in the staging folder, then written (an
    /// object store's large files in parts).
    async fn copy(
        &self,
        from: &str,
        to: &str,
        if_exists: flwrs_plugin_kit::storage::IfExists,
    ) -> Result<Written, Failure> {
        let io = |e: std::io::Error| Failure {
            message: format!("{}: {e}", self.staging.display()),
            retry: true,
        };
        tokio::fs::create_dir_all(&self.staging).await.map_err(io)?;
        let tmp = self.staging.join(ulid::Ulid::generate().to_string());
        let result = async {
            let mut reader = self.location.read(from, 0).await?;
            let mut file = tokio::fs::File::create(&tmp).await.map_err(io)?;
            tokio::io::copy(&mut reader, &mut file)
                .await
                .map_err(|e| flwrs_plugin_kit::storage::transfer::reader_error(from, e))?;
            file.sync_data().await.map_err(io)?;
            drop(file);
            Ok::<_, Failure>(self.location.put_file(to, &tmp, if_exists).await?)
        }
        .await;
        let _ = tokio::fs::remove_file(&tmp).await;
        result
    }
}

fn op_name(op: &StepOp) -> &'static str {
    match op {
        StepOp::Read { .. } => "read",
        StepOp::Stat => "stat",
        StepOp::List { .. } => "list",
        StepOp::Write { .. } => "write",
        StepOp::Delete => "delete",
        StepOp::Copy { .. } => "copy",
        StepOp::Move { .. } => "move",
    }
}

/// Removes what an interrupted copy left in the staging folder.
pub fn clean_staging(dir: &std::path::Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[cfg(test)]
mod tests;

//! The source's work: runs (on a trigger) that list the location, pick the
//! files to read (by `emit` and the state), read each (metadata, content,
//! lines or records), send its events, and once they're confirmed record
//! how far it got and keep, delete or move the file.
//!
//! Delivery is at least once: events go out with [`Output::send`] (several
//! in flight), and the position recorded is the one before the oldest
//! event not yet confirmed, so a restart resumes there.

use crate::schema::out_schema;
use crate::settings::{After, Emit, OnError, Read, Settings, StartAt, Trigger};
use crate::state::{FileState, PREFIX_BYTES, State, Status};
use flwrs_codec::stream::{self, Input};
use flwrs_plugin::plugin::blob::Blobs;
use flwrs_plugin::plugin::core::Unconfirmed;
use flwrs_plugin::plugin::error::SourceError;
use flwrs_plugin::schema::payload::{FieldDefinition, PluginPayload, SchemaDefinition};
use flwrs_plugin_kit::binary::{self, BinaryAs, BinaryError};
use flwrs_plugin_kit::storage::{Entry, IfExists, Location, StorageError, join, transfer};
use flwrs_types::value::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncReadExt};

/// Waits for the hub's answer to one event.
pub type Ticket = Pin<Box<dyn Future<Output = Result<(), Unconfirmed>> + Send>>;

/// Where events go (the hub, through the SDK's `LocalSink`; tests: a list).
pub trait Output: Sync {
    /// Sends the event (waiting for credit); the ticket resolves with the
    /// hub's answer. `since`: when reading what it's about began.
    fn send(
        &self,
        payload: PluginPayload,
        since: SystemTime,
    ) -> impl Future<Output = Result<Ticket, SourceError>> + Send;
}

/// The longest line read (longer ones are cut there).
const MAX_LINE_BYTES: u64 = 1 << 20;
/// Checkpoints are written at most this often while a file is read.
const CHECKPOINT_EVERY: Duration = Duration::from_secs(1);

/// Where remote files a format seeks in (Parquet) are copied to be read.
pub const DOWNLOADS: &str = ".flwrs-file-source/downloads";

/// The fields every event has from its file alone: a key of only these
/// splits files by it; any other key splits them by path.
pub const FILE_FIELDS: [&str; 4] = ["path", "name", "size", "modify_time"];

pub struct Engine {
    settings: Settings,
    location: Arc<dyn Location>,
    state: State,
    out: SchemaDefinition,
    record_def: Option<FieldDefinition>,
    /// Trigger once: the run is done (not again after a reconnect).
    once_done: AtomicBool,
    /// Where remote files a format seeks in are copied (the node's folder).
    download_dir: std::path::PathBuf,
    /// The node's slots, when its plugin offers `SLOTS`: on several hosts
    /// at once, each reads the files whose key falls in its slots.
    slots: Option<flwrs_plugin::plugin::slots::Slots>,
    /// The plugin's blobs: content made as blobs (`binary_as: blob`).
    blobs: Blobs,
}

/// One run's identity, in every event.
struct Run {
    id: String,
    time_ms: i64,
    count: usize,
}

/// What to do with a listed file.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    Skip,
    /// Not old enough yet; ready in this long.
    Young(Duration),
    /// Read it, from this position (bytes or records) and line.
    Take {
        from: u64,
        line: u64,
    },
    /// Lines, `start_at: end`: noted at its end, nothing read.
    AtEnd,
}

enum Outcome {
    Done,
    Failed(String),
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn datetime(ms: i64) -> Value {
    Value::DateTime(pbjson_types::Timestamp {
        seconds: ms.div_euclid(1000),
        nanos: (ms.rem_euclid(1000) * 1_000_000) as i32,
    })
}

fn storage(e: StorageError) -> SourceError {
    SourceError::new(e.message)
}

fn state_error(e: String) -> SourceError {
    SourceError::new(e)
}

/// Events in flight for one file, and the position confirmed so far.
struct InFlight<'a> {
    engine: &'a Engine,
    key: &'a str,
    entry: &'a Entry,
    prefix: Vec<u8>,
    queue: VecDeque<(u64, u64, Ticket)>,
    /// Position and line every event up to here was confirmed for.
    confirmed: (u64, u64),
    saved: Instant,
    /// The file's final state is written: nothing left to note when dropped.
    settled: bool,
}

/// Cancelled (the hub's `Shutdown`, a lost connection) or failed: the
/// answers that already came are counted and the position noted, so a
/// restart resumes after them rather than at the last checkpoint.
impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        while let Some((position, line, ticket)) = self.queue.front_mut() {
            match ticket.as_mut().poll(&mut cx) {
                std::task::Poll::Ready(Ok(()) | Err(Unconfirmed::Refused { retry: false, .. })) => {
                    self.confirmed = (*position, *line);
                    self.queue.pop_front();
                }
                _ => break,
            }
        }
        if let Err(e) = self.checkpoint(Status::Partial) {
            log::warn!("{e}");
        }
    }
}

impl<'a> InFlight<'a> {
    async fn push(&mut self, ticket: Ticket, position: u64, line: u64) -> Result<(), SourceError> {
        self.queue.push_back((position, line, ticket));
        while self.queue.len() > self.engine.settings.max_in_flight {
            self.pop().await?;
        }
        if self.saved.elapsed() >= CHECKPOINT_EVERY {
            self.checkpoint(Status::Partial)?;
        }
        Ok(())
    }

    async fn pop(&mut self) -> Result<(), SourceError> {
        let Some((position, line, ticket)) = self.queue.pop_front() else {
            return Ok(());
        };
        match ticket.await {
            Ok(()) => {}
            Err(Unconfirmed::Refused {
                reason,
                retry: false,
            }) => log::warn!("{}: the hub refused an event for good: {reason}", self.key),
            Err(e) => {
                // What's confirmed so far is kept; the rest is sent again.
                let _ = self.checkpoint(Status::Partial);
                return Err(SourceError::new(format!(
                    "{}: an event wasn't confirmed: {e}",
                    self.key
                )));
            }
        }
        self.confirmed = (position, line);
        Ok(())
    }

    async fn finish(&mut self) -> Result<(), SourceError> {
        while !self.queue.is_empty() {
            self.pop().await?;
        }
        Ok(())
    }

    fn checkpoint(&mut self, status: Status) -> Result<(), SourceError> {
        self.saved = Instant::now();
        self.engine
            .state
            .put(
                self.key,
                &FileState {
                    size: self.entry.size,
                    modify_time: self.entry.modify_time,
                    prefix: self.prefix.clone(),
                    status,
                    position: self.confirmed.0,
                    line: self.confirmed.1,
                },
            )
            .map_err(state_error)
    }
}

impl Engine {
    pub fn new(
        settings: Settings,
        location: Arc<dyn Location>,
        state: State,
        record: Option<Vec<FieldDefinition>>,
    ) -> Engine {
        let out = out_schema(&settings, record);
        let record_def = out.fields.iter().find(|f| f.key == "record").cloned();
        Engine {
            settings,
            location,
            state,
            out,
            record_def,
            once_done: AtomicBool::new(false),
            download_dir: DOWNLOADS.into(),
            slots: None,
            blobs: Blobs::default(),
        }
    }

    /// The plugin's blobs (from its `InitializeRequest`).
    pub fn set_blobs(&mut self, blobs: Blobs) {
        self.blobs = blobs;
    }

    /// Splits its files by slot when the server says so (capability
    /// `SLOTS`): a file's slot is its key's when the key reads only the
    /// file's own fields ([`FILE_FIELDS`]), else its path's (the hub sends
    /// each event on to its key's slot).
    pub fn with_slots(mut self, slots: flwrs_plugin::plugin::slots::Slots) -> Engine {
        self.slots = Some(slots);
        self
    }

    /// What's held now (none: not split), once there's something to go
    /// by: with `SLOTS` on, the claims come right after the handshake.
    async fn held(&self) -> flwrs_plugin::plugin::slots::Held {
        let Some(slots) = &self.slots else {
            return Default::default();
        };
        let mut held = slots.held();
        while held.enabled && held.slots == 0 {
            held = slots.changed(&held).await;
        }
        held
    }

    /// Remote files a format seeks in are copied into `dir` (default:
    /// [`DOWNLOADS`] in the node's folder).
    pub fn with_download_dir(mut self, dir: std::path::PathBuf) -> Engine {
        self.download_dir = dir;
        self
    }

    pub fn out_schema(&self) -> &SchemaDefinition {
        &self.out
    }

    /// Runs on the trigger until cancelled (or, trigger once, runs once and
    /// then waits).
    pub async fn run(&self, out: &impl Output) -> Result<(), SourceError> {
        match &self.settings.trigger {
            Trigger::Once => {
                if !self.once_done.load(Ordering::Relaxed) {
                    self.pass(out).await?;
                    self.once_done.store(true, Ordering::Relaxed);
                    log::info!("the run is done (trigger once)");
                }
                std::future::pending().await
            }
            Trigger::Every(schedule) => {
                let mut first =
                    matches!(schedule, flwrs_plugin_kit::schedule::Schedule::Every { .. });
                loop {
                    if !first {
                        let now = jiff::Timestamp::now();
                        let Some(next) = schedule.next(now, false) else {
                            log::info!("the schedule has no more runs");
                            return std::future::pending().await;
                        };
                        wait_until(next).await;
                    }
                    first = false;
                    self.pass(out).await?;
                }
            }
            Trigger::Watch { rescan } => {
                let dir = self
                    .location
                    .local_path("")
                    .ok_or_else(|| SourceError::new("watching needs local files"))?;
                let watch =
                    flwrs_plugin_kit::storage::watch::Watch::new(&dir, self.settings.recursive)
                        .map_err(SourceError::new)?;
                loop {
                    let young = self.pass(out).await?;
                    let wait = young.map_or(*rescan, |y| y.min(*rescan));
                    tokio::select! {
                        _ = watch.changed() => {
                            // Let a burst of changes settle.
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
            }
        }
    }

    /// One run; answers how soon a file that was too young is ready.
    pub async fn pass(&self, out: &impl Output) -> Result<Option<Duration>, SourceError> {
        let held = self.held().await;
        let listed = self
            .location
            .list("", self.settings.recursive)
            .await
            .map_err(storage)?;
        let moved_to = match &self.settings.after {
            After::Move(to) => Some(format!("{to}/")),
            _ => None,
        };
        let mut entries: Vec<Entry> = listed
            .into_iter()
            .filter(|e| !e.name().starts_with(".flwrs-"))
            .filter(|e| !moved_to.as_ref().is_some_and(|to| e.key.starts_with(to)))
            .filter(|e| self.settings.filter.matches(&e.key))
            .collect();
        entries.sort_by(|a, b| a.key.cmp(&b.key));
        let listed_keys: Vec<String> = entries.iter().map(|e| e.key.clone()).collect();
        let present: HashSet<&str> = listed_keys.iter().map(String::as_str).collect();
        // Split by slot: the files of slots held here, each file's state
        // asked for in its slot.
        let mut slot_of: HashMap<String, u32> = HashMap::new();
        self.state.at(None);
        if held.filters() {
            let run = Run {
                id: String::new(),
                time_ms: 0,
                count: 0,
            };
            let by_file = held.key_template.is_none()
                && held.key.iter().all(|p| FILE_FIELDS.contains(&p.root()));
            entries.retain(|entry| {
                let slot = if by_file {
                    let Ok(payload) = self.event(&run, Some((entry, 0)), "file", vec![]) else {
                        return true;
                    };
                    held.slot_for(&payload)
                } else {
                    Some(flwrs_plugin::plugin::partition::slot_of(
                        flwrs_plugin::plugin::partition::text_hash(&entry.key),
                        held.slots,
                    ))
                };
                match slot {
                    Some(slot) if held.holds(slot) => {
                        slot_of.insert(entry.key.clone(), slot);
                        true
                    }
                    Some(_) => false,
                    None => true,
                }
            });
            self.state.at(held.iter().next());
        }
        let at = |key: &str| self.state.at(slot_of.get(key).copied());
        self.state.retain(&present).map_err(state_error)?;
        let states = self.state.all().map_err(state_error)?;
        let now = now_ms();
        let mut young: Option<Duration> = None;
        let mut take = vec![];
        for entry in &entries {
            at(&entry.key);
            match self.plan(entry, states.get(&entry.key), now).await? {
                Plan::Skip => {}
                Plan::Young(d) => young = Some(young.map_or(d, |y| y.min(d))),
                Plan::AtEnd => {
                    let prefix = self.prefix(&entry.key, entry.size).await?;
                    self.state
                        .put(
                            &entry.key,
                            &FileState {
                                size: entry.size,
                                modify_time: entry.modify_time,
                                prefix,
                                status: Status::Done,
                                position: entry.size,
                                line: 0,
                            },
                        )
                        .map_err(state_error)?;
                }
                Plan::Take { from, line } => take.push((entry, from, line)),
            }
        }
        if take.is_empty() && !self.settings.run_end {
            return Ok(young);
        }
        let run = Run {
            id: ulid::Ulid::generate().to_string(),
            time_ms: now,
            count: take.len(),
        };
        for (index, (entry, from, line)) in take.into_iter().enumerate() {
            at(&entry.key);
            let outcome = self.file(out, &run, index, entry, from, line).await;
            if outcome.is_ok() {
                // Read (or failed for good): a copy isn't needed any more.
                transfer::discard(&self.download_path(&entry.key));
            }
            let outcome = outcome?;
            if let Outcome::Failed(why) = outcome {
                log::warn!("{}: {why}", entry.key);
                if self.settings.on_error == OnError::Emit {
                    let payload = self.event(
                        &run,
                        Some((entry, index)),
                        "error",
                        vec![("error".into(), Value::String(why))],
                    );
                    confirm(self.send(out, payload, SystemTime::now()).await?).await?;
                }
                self.state
                    .put(
                        &entry.key,
                        &FileState {
                            size: entry.size,
                            modify_time: entry.modify_time,
                            prefix: vec![],
                            status: Status::Failed,
                            position: 0,
                            line: 0,
                        },
                    )
                    .map_err(state_error)?;
            }
        }
        if self.settings.run_end {
            let payload = self.event(&run, None, "run_end", vec![]);
            confirm(self.send(out, payload, SystemTime::now()).await?).await?;
        }
        Ok(young)
    }

    async fn plan(
        &self,
        entry: &Entry,
        state: Option<&FileState>,
        now: i64,
    ) -> Result<Plan, SourceError> {
        let unchanged = |s: &FileState| s.size == entry.size && s.modify_time == entry.modify_time;
        let lines = matches!(self.settings.read, Read::Lines { .. });
        if lines {
            if self.settings.emit == Emit::All {
                return Ok(Plan::Take { from: 0, line: 0 });
            }
            let Some(s) = state else {
                return Ok(match self.settings.read {
                    Read::Lines {
                        start_at: StartAt::End,
                    } => Plan::AtEnd,
                    _ => Plan::Take { from: 0, line: 0 },
                });
            };
            if unchanged(s) && s.position >= entry.size {
                return Ok(Plan::Skip);
            }
            // Grown (or still partial): go on where it was, unless the file
            // was replaced (other first bytes) or cut short.
            if entry.size >= s.position {
                let prefix = self.prefix(&entry.key, entry.size).await?;
                if prefix.starts_with(&s.prefix) {
                    return Ok(Plan::Take {
                        from: s.position,
                        line: s.line,
                    });
                }
            }
            return Ok(Plan::Take { from: 0, line: 0 });
        }
        if let Some(modified) = entry.modify_time {
            let age = now.saturating_sub(modified).max(0) as u64;
            let min_age = self.settings.min_age.as_millis() as u64;
            if age < min_age {
                return Ok(Plan::Young(Duration::from_millis(min_age - age)));
            }
        }
        Ok(match (self.settings.emit, state) {
            (Emit::All, _) | (_, None) => Plan::Take { from: 0, line: 0 },
            (_, Some(s)) if s.status == Status::Partial && unchanged(s) => Plan::Take {
                from: s.position,
                line: s.line,
            },
            (_, Some(s)) if s.status == Status::Partial => Plan::Take { from: 0, line: 0 },
            (Emit::New, Some(_)) => Plan::Skip,
            (_, Some(s)) if unchanged(s) => Plan::Skip,
            _ => Plan::Take { from: 0, line: 0 },
        })
    }

    /// The file's first bytes (for lines: telling growth from replacement).
    /// Where a remote file a format seeks in is copied (by its key).
    fn download_path(&self, key: &str) -> std::path::PathBuf {
        use std::hash::{Hash, Hasher};
        let mut h = std::hash::DefaultHasher::new();
        key.hash(&mut h);
        self.download_dir.join(format!("{:016x}", h.finish()))
    }

    /// A remote file copied into the node's folder, for a format that
    /// seeks. An interrupted copy goes on where it stopped (the kit's
    /// `transfer::download`); the copy stays until the file was read
    /// ([`Engine::pass`] discards it).
    async fn download(&self, key: &str) -> Result<std::fs::File, StorageError> {
        std::fs::create_dir_all(&self.download_dir)
            .map_err(|e| StorageError::io(&self.download_dir.display().to_string(), &e))?;
        transfer::download(self.location.as_ref(), key, &self.download_path(key)).await
    }

    async fn prefix(&self, key: &str, size: u64) -> Result<Vec<u8>, SourceError> {
        let n = (size as usize).min(PREFIX_BYTES);
        let mut out = vec![0; n];
        let mut reader = self.location.read(key, 0).await.map_err(storage)?;
        reader
            .read_exact(&mut out)
            .await
            .map_err(|e| SourceError::new(format!("{key}: {e}")))?;
        Ok(out)
    }

    fn event(
        &self,
        run: &Run,
        file: Option<(&Entry, usize)>,
        event_type: &str,
        extra: Vec<(String, Value)>,
    ) -> Result<PluginPayload, String> {
        let mut fields: Vec<(String, Value)> = vec![
            ("event_type".into(), Value::String(event_type.into())),
            ("run_id".into(), Value::String(run.id.clone())),
            ("run_time".into(), datetime(run.time_ms)),
            ("count".into(), Value::U64(run.count as u64)),
        ];
        if let Some((entry, index)) = file {
            fields.push(("path".into(), Value::String(entry.key.clone())));
            fields.push(("name".into(), Value::String(entry.name().to_string())));
            fields.push(("size".into(), Value::U64(entry.size)));
            if let Some(ms) = entry.modify_time {
                fields.push(("modify_time".into(), datetime(ms)));
            }
            fields.push(("index".into(), Value::U64(index as u64)));
        }
        fields.extend(extra);
        flwrs_types::value::coerce_payload(Value::Object(fields), &self.out)?.into_payload()
    }

    async fn send(
        &self,
        out: &impl Output,
        payload: Result<PluginPayload, String>,
        since: SystemTime,
    ) -> Result<Ticket, SourceError> {
        let payload = payload
            .map_err(|e| SourceError::new(format!("an event doesn't fit the out schema: {e}")))?;
        out.send(payload, since).await
    }

    /// Reads one file and sends its events.
    async fn file(
        &self,
        out: &impl Output,
        run: &Run,
        index: usize,
        entry: &Entry,
        from: u64,
        line: u64,
    ) -> Result<Outcome, SourceError> {
        let key = entry.key.as_str();
        let mut flight = InFlight {
            engine: self,
            key,
            entry,
            prefix: vec![],
            queue: VecDeque::new(),
            confirmed: (from, line),
            saved: Instant::now(),
            settled: false,
        };
        let file = Some((entry, index));
        // When reading the next event's part of the file began.
        let mut since = SystemTime::now();
        match &self.settings.read {
            Read::Metadata => {
                let ticket = self
                    .send(out, self.event(run, file, "file", vec![]), since)
                    .await?;
                flight.push(ticket, 0, 0).await?;
            }
            Read::Content {
                as_text,
                max_bytes,
                binary_as,
            } => {
                if entry.size > *max_bytes {
                    return Ok(Outcome::Failed(format!(
                        "{} bytes, more than max_content_bytes ({max_bytes})",
                        entry.size
                    )));
                }
                let content = match self.content(key, *as_text, *max_bytes, *binary_as).await? {
                    Ok(content) => content,
                    Err(why) => return Ok(Outcome::Failed(why)),
                };
                let ticket = self
                    .send(
                        out,
                        self.event(run, file, "file", vec![("content".into(), content)]),
                        since,
                    )
                    .await?;
                flight.push(ticket, 0, 0).await?;
            }
            Read::Lines { .. } => {
                flight.prefix = self.prefix(key, entry.size).await?;
                let reader = match self.location.read(key, from).await {
                    Ok(r) => r,
                    Err(e) if e.retryable() => return Err(storage(e)),
                    Err(e) => return Ok(Outcome::Failed(e.message)),
                };
                let mut reader = tokio::io::BufReader::new(reader);
                let still = entry.modify_time.is_none_or(|m| {
                    now_ms().saturating_sub(m) >= self.settings.min_age.as_millis() as i64
                });
                let (mut position, mut number) = (from, line);
                let mut buf = vec![];
                loop {
                    buf.clear();
                    let n = (&mut reader)
                        .take(MAX_LINE_BYTES)
                        .read_until(b'\n', &mut buf)
                        .await
                        .map_err(|e| SourceError::new(format!("{key}: {e}")))?;
                    if n == 0 {
                        break;
                    }
                    let complete = buf.ends_with(b"\n") || n as u64 == MAX_LINE_BYTES;
                    // A last line still being written waits for its end.
                    if !complete && !still {
                        break;
                    }
                    position += n as u64;
                    number += 1;
                    let mut text = &buf[..];
                    text = text.strip_suffix(b"\n").unwrap_or(text);
                    text = text.strip_suffix(b"\r").unwrap_or(text);
                    let ticket = self
                        .send(
                            out,
                            self.event(
                                run,
                                file,
                                "line",
                                vec![
                                    (
                                        "line".into(),
                                        Value::String(String::from_utf8_lossy(text).into_owned()),
                                    ),
                                    ("line_number".into(), Value::U64(number)),
                                ],
                            ),
                            since,
                        )
                        .await?;
                    flight.push(ticket, position, number).await?;
                    since = SystemTime::now();
                }
                flight.finish().await?;
                // Lines go on as the file grows: noted where they stopped.
                flight.checkpoint(if flight.confirmed.0 >= entry.size {
                    Status::Done
                } else {
                    Status::Partial
                })?;
                flight.settled = true;
                return Ok(Outcome::Done);
            }
            Read::Records {
                format,
                path,
                limits,
            } => {
                let input = match self.location.local_path(key) {
                    Some(p) => match std::fs::File::open(&p) {
                        Ok(f) => Input::File(f),
                        Err(e) => {
                            let e = StorageError::io(key, &e);
                            if e.retryable() {
                                return Err(storage(e));
                            }
                            return Ok(Outcome::Failed(e.message));
                        }
                    },
                    // A format that seeks gets a copy in the node's folder.
                    None if stream::wants_file(&format.codec, path.as_ref()) => {
                        match self.download(key).await {
                            Ok(f) => Input::File(f),
                            Err(e) if e.retryable() => return Err(storage(e)),
                            Err(e) => return Ok(Outcome::Failed(e.message)),
                        }
                    }
                    None => match self.location.read(key, 0).await {
                        Ok(r) => Input::Reader(Box::new(tokio_util::io::SyncIoBridge::new(r))),
                        Err(e) if e.retryable() => return Err(storage(e)),
                        Err(e) => return Ok(Outcome::Failed(e.message)),
                    },
                };
                let (tx, mut rx) = tokio::sync::mpsc::channel(64);
                let (codec, path, limits) = (format.codec.clone(), path.clone(), *limits);
                let reader = tokio::task::spawn_blocking(move || {
                    let mut records = match stream::read(&codec, path.as_ref(), input, &limits) {
                        Ok(r) => r,
                        Err(e) => {
                            let _ = tx.blocking_send(Err(e));
                            return;
                        }
                    };
                    if let Err(e) = records.skip_to(from) {
                        let _ = tx.blocking_send(Err(e));
                        return;
                    }
                    loop {
                        let index = records.index();
                        let Some(record) = records.next() else { break };
                        let stop = record.is_err();
                        if tx.blocking_send(record.map(|r| (index, r))).is_err() || stop {
                            break;
                        }
                    }
                });
                let shaping = format.codec.shaping();
                let def = self
                    .record_def
                    .as_ref()
                    .expect("records have a record field");
                let mut failed = None;
                while let Some(item) = rx.recv().await {
                    let (record_index, record) = match item {
                        Ok(r) => r,
                        Err(e) if e.retry => {
                            let _ = flight.finish().await;
                            let _ = flight.checkpoint(Status::Partial);
                            return Err(SourceError::new(format!("{key}: {e}")));
                        }
                        Err(e) => {
                            failed = Some(e.message);
                            break;
                        }
                    };
                    let shaped = flwrs_types::codec::shape::shape(record, def, &shaping);
                    let payload = match shaped {
                        Ok(record) => self.event(
                            run,
                            file,
                            "record",
                            vec![
                                ("record".into(), record),
                                ("record_index".into(), Value::U64(record_index)),
                            ],
                        ),
                        Err(e) => {
                            let why = format!("record {record_index}: {e}");
                            if self.settings.on_error == OnError::Emit {
                                self.event(
                                    run,
                                    file,
                                    "error",
                                    vec![
                                        ("error".into(), Value::String(why)),
                                        ("record_index".into(), Value::U64(record_index)),
                                    ],
                                )
                            } else {
                                log::warn!("{key}: {why}");
                                continue;
                            }
                        }
                    };
                    let ticket = self.send(out, payload, since).await?;
                    flight.push(ticket, record_index + 1, 0).await?;
                    since = SystemTime::now();
                }
                drop(rx);
                let _ = reader.await;
                flight.finish().await?;
                if let Some(why) = failed {
                    // The caller notes the file as failed.
                    flight.settled = true;
                    return Ok(Outcome::Failed(why));
                }
            }
        }
        flight.finish().await?;
        self.after(entry, flight).await?;
        Ok(Outcome::Done)
    }

    /// A file's content as the `content` field: text, bytes or a blob (a
    /// local file goes into the hub's store from the file, never whole in
    /// memory). `Ok(Err(why))`: the file failed (by `on_error`); `Err`: try
    /// again later (the store, the hub's connection).
    async fn content(
        &self,
        key: &str,
        as_text: bool,
        max_bytes: u64,
        binary_as: BinaryAs,
    ) -> Result<Result<Value, String>, SourceError> {
        let blob_failure = |e: BinaryError| {
            if e.retryable {
                Err(SourceError::new(format!("{key}: {e}")))
            } else {
                Ok(Err(e.message))
            }
        };
        if !as_text
            && binary_as == BinaryAs::Blob
            && let Some(path) = self.location.local_path(key)
        {
            match tokio::fs::metadata(&path).await {
                Ok(m) if m.len() > max_bytes => {
                    return Ok(Err(format!("more than max_content_bytes ({max_bytes})")));
                }
                Ok(_) => {}
                Err(e) => {
                    let e = StorageError::io(key, &e);
                    if e.retryable() {
                        return Err(storage(e));
                    }
                    return Ok(Err(e.message));
                }
            }
            return match binary::make_from_file(&path, binary_as, "", &self.blobs).await {
                Ok(v) => Ok(Ok(flwrs_types::value::from_field_value(Some(&v)))),
                Err(e) => blob_failure(e),
            };
        }
        let mut bytes = vec![];
        let read = match self.location.read(key, 0).await {
            Ok(r) => r,
            Err(e) if e.retryable() => return Err(storage(e)),
            Err(e) => return Ok(Err(e.message)),
        };
        read.take(max_bytes + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|e| SourceError::new(format!("{key}: {e}")))?;
        if bytes.len() as u64 > max_bytes {
            return Ok(Err(format!("more than max_content_bytes ({max_bytes})")));
        }
        if as_text {
            return Ok(String::from_utf8(bytes)
                .map(Value::String)
                .map_err(|_| "not UTF-8 text (as_text)".to_string()));
        }
        match binary::make(bytes, binary_as, "", &self.blobs).await {
            Ok(v) => Ok(Ok(flwrs_types::value::from_field_value(Some(&v)))),
            Err(e) => blob_failure(e),
        }
    }

    /// The file is read: noted, then kept, deleted or moved.
    async fn after(&self, entry: &Entry, mut flight: InFlight<'_>) -> Result<(), SourceError> {
        let key = entry.key.as_str();
        let gone = match &self.settings.after {
            After::Keep => false,
            After::Delete => match self.location.delete(key).await {
                Ok(()) => true,
                Err(e) => {
                    log::warn!("{key}: not deleted: {e}");
                    false
                }
            },
            After::Move(to) => match self
                .location
                .rename(key, &join(to, key), IfExists::Unique)
                .await
            {
                Ok(_) => true,
                Err(e) => {
                    log::warn!("{key}: not moved: {e}");
                    false
                }
            },
        };
        flight.settled = true;
        if gone {
            self.state.remove(key).map_err(state_error)
        } else {
            flight.checkpoint(Status::Done)
        }
    }
}

async fn confirm(ticket: Ticket) -> Result<(), SourceError> {
    match ticket.await {
        Ok(()) => Ok(()),
        Err(Unconfirmed::Refused {
            reason,
            retry: false,
        }) => {
            log::warn!("the hub refused an event for good: {reason}");
            Ok(())
        }
        Err(e) => Err(SourceError::new(format!("an event wasn't confirmed: {e}"))),
    }
}

/// Sleeps until `t` by the wall clock (checked every few seconds, so a
/// clock change is noticed).
async fn wait_until(t: jiff::Timestamp) {
    loop {
        let left = t.as_millisecond() - jiff::Timestamp::now().as_millisecond();
        if left <= 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(left.min(5_000) as u64)).await;
    }
}

#[cfg(test)]
mod tests;

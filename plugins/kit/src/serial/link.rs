//! The link to the device: a reader thread that owns the port (opening it
//! again after it goes away, with a backoff), cuts what it reads into
//! messages and decodes them; and exchanges: a command written, then its
//! reply waited for. A message an exchange is waiting for goes to it; any
//! other message is unsolicited and becomes an event in the queue (after the
//! filter, `min_interval` and `only_changes`), which the plugin sends.
//!
//! Exchanges block (the SDK's transform calls are synchronous): the sink
//! runs them on a blocking thread, the transform in place.

use super::decode::{Decoded, Values, decode};
use super::encode::Encoded;
use super::event::{OnDecodeError, Shape, payload};
use super::framer::{Framer, Item};
use super::packet::{Framing, Packet, Reply, ReplyRule, hex};
use super::port::{self, LineSettings, Port};
use flwrs_plugin::schema::payload::PluginPayload;
use flwrs_plugin::schema::payload::field_value::Value;
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

const MAX_BACKOFF: Duration = Duration::from_secs(30);
const SUMMARY_EVERY: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct Settings {
    pub line: LineSettings,
    pub packet: Arc<Packet>,
    pub shape: Shape,
    /// At most one unsolicited event per message type in this long (0 = no limit).
    pub min_interval: Duration,
    /// Only unsolicited messages whose values changed since the type's last event.
    pub only_changes: bool,
    pub max_buffered: usize,
    /// Unsolicited messages become events (the source, the transform); the
    /// sink only counts them.
    pub unsolicited_events: bool,
}

/// What the link does with messages: decoding and the filter, which a script
/// may do instead of the schema.
pub trait Hooks: Send {
    /// A message decoded (`None`: nothing to decode, it's raw; `Some(Err)`:
    /// it didn't decode; a script may also drop it: `Ok(None)` below).
    fn decode(&mut self, packet: &Packet, message: &[u8]) -> Hooked {
        Hooked::Decoded(decode(packet, message))
    }

    /// Whether an unsolicited event goes on (a script's filter).
    fn keep(&mut self, _event: &PluginPayload) -> Result<bool, String> {
        Ok(true)
    }
}

/// What decoding gave.
pub enum Hooked {
    Decoded(Option<Result<Decoded, String>>),
    /// The script dropped it.
    Dropped,
}

/// The packet schema alone.
pub struct SchemaHooks;

impl Hooks for SchemaHooks {}

/// A message from the device.
#[derive(Debug, Clone)]
pub struct Incoming {
    pub bytes: Vec<u8>,
    pub time: SystemTime,
    pub decoded: Option<Result<Decoded, String>>,
}

impl Incoming {
    fn type_name(&self) -> Option<&str> {
        match &self.decoded {
            Some(Ok(d)) => d.message.as_deref(),
            _ => None,
        }
    }

    /// Its event (decoding errors included as the shape says).
    pub fn payload(&self, packet: &Packet, shape: Shape, reply_to: Option<&str>) -> PluginPayload {
        let decoded = self
            .decoded
            .as_ref()
            .map(|r| r.as_ref().map_err(String::as_str));
        payload(packet, shape, &self.bytes, decoded, self.time, reply_to)
    }
}

/// Events waiting for the hub, oldest first; full, the oldest goes.
pub struct Queue {
    items: Mutex<VecDeque<(u64, PluginPayload)>>,
    next_seq: AtomicU64,
    notify: tokio::sync::Notify,
    max: usize,
    pub dropped: AtomicU64,
}

impl Queue {
    pub fn new(max: usize) -> Self {
        Self {
            items: Mutex::new(VecDeque::new()),
            next_seq: AtomicU64::new(0),
            notify: tokio::sync::Notify::new(),
            max: max.max(1),
            dropped: AtomicU64::new(0),
        }
    }

    pub fn push(&self, p: PluginPayload) {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        {
            let mut items = self.items.lock();
            if items.len() >= self.max {
                items.pop_front();
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            items.push_back((seq, p));
        }
        self.notify.notify_one();
    }

    /// The oldest event, once there is one (it stays queued: `done` removes it).
    pub async fn front(&self) -> (u64, PluginPayload) {
        loop {
            let notified = self.notify.notified();
            if let Some(front) = self.items.lock().front().cloned() {
                return front;
            }
            notified.await;
        }
    }

    /// The event `seq` was sent (unless it was dropped meanwhile).
    pub fn done(&self, seq: u64) {
        let mut items = self.items.lock();
        if items.front().is_some_and(|(s, _)| *s == seq) {
            items.pop_front();
        }
    }

    pub fn len(&self) -> usize {
        self.items.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// How a message relates to the exchange waiting for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// It comes first and doesn't end it (an acknowledgement).
    Interim,
    /// It ends the exchange.
    Final,
    /// It ends it as a failure.
    Error,
}

/// An exchange waiting for its reply.
struct Pending {
    rule: ReplyRule,
    values: Values,
    /// The device's echo of the command, not yet seen.
    echo: Option<Vec<u8>>,
    tx: mpsc::Sender<(Incoming, Class)>,
}

struct Shared {
    stop: AtomicBool,
    /// The open port's write handle.
    writer: Mutex<Option<Box<dyn Port>>>,
    pending: Mutex<Option<Pending>>,
}

/// The exchange's outcome.
#[derive(Debug)]
pub struct Exchanged {
    /// Every message of the reply, the final one last (none without a reply).
    pub replies: Vec<Incoming>,
}

#[derive(Debug)]
pub enum ExchangeError {
    /// The port isn't open: nothing was written.
    NotOpen(String),
    /// Writing failed part-way: some of it may have reached the device.
    Write(String),
    /// No reply in time (after the retries): the device may have acted on it.
    Timeout { attempts: u32 },
    /// The device answered with an error reply.
    Refused { reply: Box<Incoming> },
}

impl ExchangeError {
    /// Whether any of the command may have reached the device.
    pub fn written(&self) -> bool {
        !matches!(self, Self::NotOpen(_))
    }
}

impl std::fmt::Display for ExchangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotOpen(why) => write!(f, "the port isn't open ({why})"),
            Self::Write(e) => write!(f, "writing the command failed: {e}"),
            Self::Timeout { attempts } => write!(
                f,
                "no reply in time ({attempts} attempt{})",
                if *attempts == 1 { "" } else { "s" }
            ),
            Self::Refused { reply } => {
                write!(f, "the device refused it")?;
                match &reply.decoded {
                    Some(Ok(d)) => {
                        if let Some(name) = &d.message {
                            write!(f, ": {name}")?;
                        }
                        let parts: Vec<String> = d
                            .values
                            .iter()
                            .map(|(k, v)| format!("{k}={}", value_text(v.as_ref())))
                            .collect();
                        if !parts.is_empty() {
                            write!(f, " ({})", parts.join(", "))?;
                        }
                        Ok(())
                    }
                    _ => write!(f, " ({})", hex(&reply.bytes)),
                }
            }
        }
    }
}

fn value_text(v: Option<&Value>) -> String {
    match v {
        None => "null".into(),
        Some(Value::String(s)) => format!("{s:?}"),
        Some(Value::Bytes(b)) => hex(b),
        Some(other) => number(other).map_or_else(|| format!("{other:?}"), |x| x.to_string()),
    }
}

fn number(v: &Value) -> Option<f64> {
    Some(match v {
        Value::I32(n) => f64::from(*n),
        Value::U32(n) => f64::from(*n),
        Value::I64(n) => *n as f64,
        Value::U64(n) => *n as f64,
        Value::F32(x) => f64::from(*x),
        Value::F64(x) => *x,
        _ => return None,
    })
}

/// Whether a reply's value is the command's: numbers by value, the rest equal.
fn same(a: &Value, b: &Value) -> bool {
    match (number(a), number(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

fn classify(p: &Pending, m: &Incoming) -> Option<Class> {
    for name in &p.rule.matching {
        let got = match &m.decoded {
            Some(Ok(d)) => d
                .values
                .iter()
                .find(|(k, _)| k == name)
                .and_then(|(_, v)| v.as_ref()),
            _ => None,
        };
        let want = p
            .values
            .iter()
            .find(|(k, _)| k == name)
            .and_then(|(_, v)| v.as_ref());
        match (got, want) {
            (Some(g), Some(w)) if same(g, w) => {}
            _ => return None,
        }
    }
    let name = m.type_name();
    let listed = |list: &[String]| name.is_some_and(|n| list.iter().any(|l| l == n));
    if listed(&p.rule.error) {
        return Some(Class::Error);
    }
    if listed(&p.rule.interim) {
        return Some(Class::Interim);
    }
    match &p.rule.expect {
        None => Some(Class::Final),
        Some(list) => listed(list).then_some(Class::Final),
    }
}

/// The bytes the device's echo of a command arrives as, once framed.
fn echo_of(framing: &Framing, written: &[u8]) -> Vec<u8> {
    match framing {
        Framing::Lines {
            delimiter,
            strip_cr,
            ..
        } => {
            let mut line = &written[..written.len().saturating_sub(delimiter.len())];
            if *strip_cr && line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            line.to_vec()
        }
        _ => written.to_vec(),
    }
}

pub struct Link {
    path: String,
    shared: Arc<Shared>,
    packet: Arc<Packet>,
    queue: Arc<Queue>,
    /// One exchange at a time; when the last one ended (`min_gap`).
    turn: Mutex<Option<Instant>>,
    reader: Mutex<Option<JoinHandle<()>>>,
}

impl Link {
    pub fn spawn(settings: Settings, hooks: Box<dyn Hooks>) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            writer: Mutex::new(None),
            pending: Mutex::new(None),
        });
        let queue = Arc::new(Queue::new(settings.max_buffered));
        let packet = settings.packet.clone();
        let path = settings.line.path.clone();
        let worker = Worker::new(settings, hooks, queue.clone(), shared.clone());
        let reader = std::thread::Builder::new()
            .name("serial-reader".into())
            .spawn(move || worker.run())?;
        Ok(Self {
            path,
            shared,
            packet,
            queue,
            turn: Mutex::new(None),
            reader: Mutex::new(Some(reader)),
        })
    }

    /// Unsolicited events, for the plugin to send.
    pub fn queue(&self) -> &Arc<Queue> {
        &self.queue
    }

    pub fn is_open(&self) -> bool {
        self.shared.writer.lock().is_some()
    }

    /// Writes a command and waits for its reply, as its rule says. Blocks.
    pub fn exchange(&self, command: &Encoded) -> Result<Exchanged, ExchangeError> {
        let mut turn = self.turn.lock();
        if let Some(last) = *turn {
            let gap = self.packet.min_gap.saturating_sub(last.elapsed());
            if !gap.is_zero() {
                std::thread::sleep(gap);
            }
        }
        let result = self.exchange_now(command);
        *turn = Some(Instant::now());
        result
    }

    fn exchange_now(&self, command: &Encoded) -> Result<Exchanged, ExchangeError> {
        let rule = match &command.reply {
            Reply::None => {
                self.write(&command.bytes, false)?;
                return Ok(Exchanged {
                    replies: Vec::new(),
                });
            }
            Reply::Wait(rule) => rule,
        };
        let mut attempts = 0;
        loop {
            attempts += 1;
            let (tx, rx) = mpsc::channel();
            *self.shared.pending.lock() = Some(Pending {
                rule: rule.clone(),
                values: command.event.values.clone(),
                echo: self
                    .packet
                    .echo
                    .then(|| echo_of(&self.packet.framing, &command.bytes)),
                tx,
            });
            if let Err(e) = self.write(&command.bytes, attempts > 1) {
                *self.shared.pending.lock() = None;
                return Err(e);
            }
            let deadline = Instant::now() + rule.timeout;
            let mut replies = Vec::new();
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(left) {
                    Ok((m, Class::Interim)) => replies.push(m),
                    Ok((m, Class::Final)) => {
                        replies.push(m);
                        return Ok(Exchanged { replies });
                    }
                    Ok((m, Class::Error)) => {
                        return Err(ExchangeError::Refused { reply: Box::new(m) });
                    }
                    Err(_) => break,
                }
            }
            *self.shared.pending.lock() = None;
            if attempts > rule.retries {
                return Err(ExchangeError::Timeout { attempts });
            }
            log::debug!(
                "{}: no reply in {:?}; writing the command again",
                self.path,
                rule.timeout
            );
        }
    }

    /// `again`: a retry (the first write went out).
    fn write(&self, bytes: &[u8], again: bool) -> Result<(), ExchangeError> {
        let mut writer = self.shared.writer.lock();
        let Some(port) = writer.as_mut() else {
            return Err(if again {
                ExchangeError::Write("the port closed".into())
            } else {
                ExchangeError::NotOpen("waiting to open it".into())
            });
        };
        port.write_all(bytes)
            .map_err(|e| ExchangeError::Write(e.to_string()))
    }

    /// Stops the reader and waits for it (it notices within a read timeout).
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        let reader = self.reader.lock().take();
        if let Some(t) = reader {
            let _ = t.join();
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.stop();
    }
}

/// What the last unsolicited event of a message type was.
struct Last {
    time: Instant,
    values: Option<Values>,
    bytes: Vec<u8>,
}

/// A count logged at most once per `SUMMARY_EVERY`.
#[derive(Default)]
struct Tally {
    since: Option<Instant>,
    count: u64,
    bytes: u64,
    reasons: Vec<&'static str>,
    last_detail: String,
}

impl Tally {
    fn add(&mut self, bytes: usize, reason: &'static str, detail: String, now: Instant) {
        self.since.get_or_insert(now);
        self.count += 1;
        self.bytes += bytes as u64;
        if !self.reasons.contains(&reason) && self.reasons.len() < 4 {
            self.reasons.push(reason);
        }
        self.last_detail = detail;
    }

    /// The summary, when it's due.
    fn due(&mut self, now: Instant) -> Option<(u64, u64, String, String)> {
        let since = self.since?;
        if now.duration_since(since) < SUMMARY_EVERY {
            return None;
        }
        let out = (
            self.count,
            self.bytes,
            self.reasons.join(", "),
            std::mem::take(&mut self.last_detail),
        );
        *self = Self::default();
        Some(out)
    }
}

struct Worker {
    s: Settings,
    hooks: Box<dyn Hooks>,
    queue: Arc<Queue>,
    shared: Arc<Shared>,
    framer: Framer,
    last: HashMap<String, Last>,
    corrupt: Tally,
    undecoded: Tally,
    ignored: Tally,
    reported_drops: u64,
    drops_reported: Option<Instant>,
}

impl Worker {
    fn new(s: Settings, hooks: Box<dyn Hooks>, queue: Arc<Queue>, shared: Arc<Shared>) -> Self {
        Self {
            framer: Framer::new(s.packet.framing.clone()),
            s,
            hooks,
            queue,
            shared,
            last: HashMap::new(),
            corrupt: Tally::default(),
            undecoded: Tally::default(),
            ignored: Tally::default(),
            reported_drops: 0,
            drops_reported: None,
        }
    }

    fn stopped(&self) -> bool {
        self.shared.stop.load(Ordering::Relaxed)
    }

    /// Sleeps up to `d`, waking early when asked to stop.
    fn sleep(&self, d: Duration) {
        let until = Instant::now() + d;
        while !self.stopped() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50).min(until - Instant::now()));
        }
    }

    fn run(mut self) {
        let path = self.s.line.path.clone();
        let mut backoff = Duration::from_secs(1);
        let mut last_error = String::new();
        while !self.stopped() {
            let opened = port::open(&self.s.line, self.framer.tick())
                .and_then(|p| p.try_clone().map(|w| (p, w)));
            let (mut port, writer) = match opened {
                Ok(p) => p,
                Err(e) => {
                    let text = e.to_string();
                    if text != last_error {
                        log::warn!("{path}: {text}; trying again (every {MAX_BACKOFF:?} at most)");
                        last_error = text;
                    } else {
                        log::debug!("{path}: {text}");
                    }
                    self.sleep(backoff);
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
            };
            log::info!(
                "{path}: open ({} baud, {}{}{})",
                self.s.line.baud,
                self.s.line.data_bits,
                match self.s.line.parity {
                    port::Parity::None => "N",
                    port::Parity::Even => "E",
                    port::Parity::Odd => "O",
                },
                self.s.line.stop_bits
            );
            backoff = Duration::from_secs(1);
            last_error.clear();
            *self.shared.writer.lock() = Some(writer);
            if let Err(e) = self.serve(port.as_mut()) {
                log::warn!("{path}: {e}; opening it again");
            }
            *self.shared.writer.lock() = None;
            self.framer.reset();
        }
    }

    fn write(&self, bytes: &[u8]) -> std::io::Result<()> {
        match self.shared.writer.lock().as_mut() {
            Some(w) => w.write_all(bytes),
            None => Ok(()),
        }
    }

    /// Reads the open port until it fails or the link stops.
    fn serve(&mut self, port: &mut dyn port::Port) -> std::io::Result<()> {
        if !self.s.packet.init.is_empty() {
            self.write(&self.s.packet.init.clone())?;
        }
        let mut next_poll = Instant::now();
        let mut buf = vec![0u8; 4096];
        while !self.stopped() {
            if let Some((data, every)) = &self.s.packet.poll {
                let now = Instant::now();
                if now >= next_poll {
                    let (data, every) = (data.clone(), *every);
                    self.write(&data)?;
                    next_poll = (next_poll + every).max(now);
                }
            }
            let n = port.read(&mut buf)?;
            let now = Instant::now();
            let items = if n == 0 {
                self.framer.idle(now)
            } else {
                self.framer.push(&buf[..n], now)
            };
            for item in items {
                self.handle(item, now);
            }
            self.report(now);
        }
        Ok(())
    }

    fn handle(&mut self, item: Item, now: Instant) {
        let message = match item {
            Item::Message(m) => m,
            Item::Corrupt { bytes, reason } => {
                self.corrupt.add(bytes, reason, String::new(), now);
                return;
            }
        };
        let decoded = match self.hooks.decode(&self.s.packet, &message) {
            Hooked::Decoded(d) => d,
            Hooked::Dropped => return,
        };
        let incoming = Incoming {
            bytes: message,
            time: SystemTime::now(),
            decoded,
        };
        // An exchange waiting for it?
        let incoming = {
            let mut pending = self.shared.pending.lock();
            match pending.as_mut() {
                None => incoming,
                Some(p) => {
                    if p.echo.as_deref() == Some(incoming.bytes.as_slice()) {
                        p.echo = None;
                        return;
                    }
                    match classify(p, &incoming) {
                        None => incoming,
                        Some(class) => {
                            let _ = p.tx.send((incoming, class));
                            if class != Class::Interim {
                                *pending = None;
                            }
                            return;
                        }
                    }
                }
            }
        };
        self.unsolicited(incoming, now);
    }

    fn unsolicited(&mut self, m: Incoming, now: Instant) {
        if !self.s.unsolicited_events {
            self.ignored.add(m.bytes.len(), "", hex(&m.bytes), now);
            return;
        }
        match &m.decoded {
            None => {
                if !self.wanted("", None, &m.bytes, now) {
                    return;
                }
            }
            Some(Ok(d)) => {
                let key = d.message.clone().unwrap_or_default();
                if !self.wanted(&key, Some(&d.values), &m.bytes, now) {
                    return;
                }
            }
            Some(Err(e)) => match self.s.shape.on_decode_error {
                OnDecodeError::Raw => {}
                OnDecodeError::Drop => {
                    self.undecoded.add(
                        m.bytes.len(),
                        "didn't decode",
                        format!("{e} ({})", hex(&m.bytes)),
                        now,
                    );
                    return;
                }
                OnDecodeError::Error => {
                    log::error!(
                        "{}: a message didn't decode: {e} ({})",
                        self.s.line.path,
                        hex(&m.bytes)
                    );
                    return;
                }
            },
        }
        let event = m.payload(&self.s.packet, self.s.shape, None);
        match self.hooks.keep(&event) {
            Ok(true) => self.queue.push(event),
            Ok(false) => {}
            Err(e) => log::error!("{}: the filter failed: {e}", self.s.line.path),
        }
    }

    /// Whether a message of this type gets an event (`min_interval`, `only_changes`).
    fn wanted(&mut self, key: &str, values: Option<&Values>, bytes: &[u8], now: Instant) -> bool {
        if self.s.min_interval.is_zero() && !self.s.only_changes {
            return true;
        }
        if let Some(last) = self.last.get(key) {
            if now.duration_since(last.time) < self.s.min_interval {
                return false;
            }
            if self.s.only_changes
                && match values {
                    Some(v) => last.values.as_ref() == Some(v),
                    None => last.bytes == bytes,
                }
            {
                return false;
            }
        }
        self.last.insert(
            key.to_string(),
            Last {
                time: now,
                values: values.cloned(),
                bytes: if values.is_none() {
                    bytes.to_vec()
                } else {
                    Vec::new()
                },
            },
        );
        true
    }

    fn report(&mut self, now: Instant) {
        let path = &self.s.line.path;
        if let Some((count, bytes, reasons, _)) = self.corrupt.due(now) {
            log::warn!(
                "{path}: dropped {bytes} bytes in {count} pieces in the last minute ({reasons}); check the line settings and the framing"
            );
        }
        if let Some((count, _, _, detail)) = self.undecoded.due(now) {
            log::warn!(
                "{path}: {count} messages didn't decode in the last minute and were dropped; the last: {detail}"
            );
        }
        if let Some((count, _, _, detail)) = self.ignored.due(now) {
            log::info!(
                "{path}: {count} messages in the last minute weren't replies to a command and were dropped; the last: {detail}"
            );
        }
        let dropped = self.queue.dropped.load(Ordering::Relaxed);
        if dropped > self.reported_drops
            && self
                .drops_reported
                .is_none_or(|t| now.duration_since(t) >= SUMMARY_EVERY)
        {
            self.drops_reported = Some(now);
            log::warn!(
                "{path}: {} events dropped: the hub took them slower than they came (max_buffered {})",
                dropped - self.reported_drops,
                self.s.max_buffered
            );
            self.reported_drops = dropped;
        }
    }
}

/// Whether a command delivered again may be written again
/// (`retry_on_restart`). The hub delivers an event again after a retryable
/// refusal, and after the plugin restarted or lost its connection; only in
/// the first case does the plugin know the command never reached the device.
#[derive(Default)]
pub struct Redeliveries {
    /// Event ids refused before anything was written, in this run.
    unwritten: Mutex<VecDeque<String>>,
}

const REMEMBERED: usize = 4096;

impl Redeliveries {
    /// Whether to write it: first deliveries always; a redelivery when it
    /// was never written (as far as this run knows), or when the command may
    /// be written again.
    pub fn may_write(&self, event_id: Option<&str>, attempt: u32, retry_on_restart: bool) -> bool {
        if attempt <= 1 || retry_on_restart {
            return true;
        }
        let Some(id) = event_id else {
            return false;
        };
        let mut unwritten = self.unwritten.lock();
        match unwritten.iter().position(|u| u == id) {
            Some(i) => {
                unwritten.remove(i);
                true
            }
            None => false,
        }
    }

    /// The event was refused before anything was written: its redelivery
    /// may be written.
    pub fn not_written(&self, event_id: Option<&str>) {
        if let Some(id) = event_id {
            let mut unwritten = self.unwritten.lock();
            if unwritten.len() >= REMEMBERED {
                unwritten.pop_front();
            }
            unwritten.push_back(id.to_string());
        }
    }
}

#[cfg(test)]
mod tests;

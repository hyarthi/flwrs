//! Distributed tracing (capability `TRACING`): a plugin's part in the traces
//! the hub records.
//!
//! The hub says which events belong to a recorded trace, and exports the
//! spans plugins send it with its own, so a plugin needs no exporter and no
//! settings. Nothing here does any work for an event that isn't recorded.
//!
//! **Sinks and transforms** get this for free: the runners make a `handle`
//! span around each event of a recorded trace. While that runs, [`span`],
//! [`client`] and the others start spans under it, anywhere below, with
//! nothing to pass along:
//!
//! ```rust,ignore
//! let mut span = trace::client("POST").with("server.address", host);
//! if let Some(traceparent) = span.traceparent() {
//!     request = request.header("traceparent", traceparent);
//! }
//! let response = span.run(request.send()).await?;
//! ```
//!
//! What's current belongs to the task it was set in. Work handed to another
//! task (`tokio::spawn`, a batch, a thread) takes [`current`] along and
//! starts its spans from that ([`TraceContext::start`]) or runs in it
//! ([`TraceContext::scope`], [`TraceContext::sync_scope`]).
//!
//! **Sources** start traces: `LocalSink::begin` opens a trace's first span,
//! going on from a caller's `traceparent` if there's one, and
//! `LocalSink::under` gives a sink whose events come from it.
//!
//! Spans wait in a bounded queue and are sent in batches; what doesn't fit
//! is dropped and counted, so tracing never holds up events.

use crate::plugin::frame::encode_message;
use crate::plugin::msg_client::{HubClient, Stage};
use crate::schema::payload::{Field, FieldValue, field_value::Value};
use crate::schema::protocol::{
    Span as PbSpan, SpanContext, Spans, TraceControl, span_kind::Enum as PbKind,
};
use parking_lot::Mutex;
use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt::Display;
use std::future::Future;
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;

/// Finished spans waiting to be sent, at most.
const QUEUE: usize = 4096;
/// Spans per message, at most.
pub const MAX_BATCH: usize = 256;
/// How long spans are collected before they go.
const LINGER: Duration = Duration::from_millis(100);
/// Attributes per span, at most; more are left out.
pub const MAX_ATTRIBUTES: usize = 32;
/// The most characters of a name, and of an attribute's or an error's text.
pub const MAX_NAME: usize = 128;
pub const MAX_TEXT: usize = 1024;
/// The longest `traceparent` passed on (version 00 has 55 characters).
const MAX_TRACEPARENT: usize = 256;

tokio::task_local! {
    static CURRENT: TraceContext;
}

/// What a span stands for (OpenTelemetry's span kinds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanKind {
    /// Work inside the plugin.
    Internal,
    /// Handling a request from outside.
    Server,
    /// A request to another system, answered.
    Client,
    /// A message handed to a broker.
    Producer,
    /// A message taken from a broker.
    Consumer,
}

impl From<SpanKind> for PbKind {
    fn from(kind: SpanKind) -> Self {
        match kind {
            SpanKind::Internal => PbKind::Internal,
            SpanKind::Server => PbKind::Server,
            SpanKind::Client => PbKind::Client,
            SpanKind::Producer => PbKind::Producer,
            SpanKind::Consumer => PbKind::Consumer,
        }
    }
}

/// An attribute's value.
#[derive(Debug, Clone, PartialEq)]
pub struct AttrValue(Value);

macro_rules! attr_values {
    ($($from:ty => |$v:ident| $value:expr),+ $(,)?) => {
        $(impl From<$from> for AttrValue {
            fn from($v: $from) -> Self { AttrValue($value) }
        })+
    };
}

attr_values! {
    &str => |v| Value::String(cut(v, MAX_TEXT)),
    &String => |v| Value::String(cut(v, MAX_TEXT)),
    String => |v| Value::String(cut(&v, MAX_TEXT)),
    bool => |v| Value::Bool(v),
    f64 => |v| Value::F64(v),
    i64 => |v| Value::I64(v),
    i32 => |v| Value::I64(v.into()),
    u16 => |v| Value::I64(v.into()),
    u32 => |v| Value::I64(v.into()),
    u64 => |v| Value::I64(i64::try_from(v).unwrap_or(i64::MAX)),
    usize => |v| Value::I64(i64::try_from(v).unwrap_or(i64::MAX)),
}

fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => text[..end].to_string(),
        None => text.to_string(),
    }
}

/// Random bits for ids: a keyed hash (the key from the system) of a counter.
fn random() -> u64 {
    static KEY: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    static NEXT: AtomicU64 = AtomicU64::new(0);
    KEY.hash_one(NEXT.fetch_add(1, Ordering::Relaxed))
}

/// A new trace id, a ULID's bits: 48 of time, 80 random.
fn new_trace() -> u128 {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
        & 0xffff_ffff_ffff;
    ms << 80 | u128::from(random() & 0xffff) << 64 | u128::from(random())
}

/// A span of a recorded trace: where the spans under it, and a
/// `traceparent` for another system, come from. Cheap to clone.
#[derive(Clone)]
pub struct TraceContext {
    trace: u128,
    span: u64,
    tracing: Arc<Tracing>,
}

impl PartialEq for TraceContext {
    fn eq(&self, other: &Self) -> bool {
        (self.trace, self.span) == (other.trace, other.span)
    }
}

impl std::fmt::Debug for TraceContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.traceparent())
    }
}

impl TraceContext {
    /// The W3C Trace Context header that has another system's spans go on
    /// from this one.
    pub fn traceparent(&self) -> String {
        format!("00-{:032x}-{:016x}-01", self.trace, self.span)
    }

    /// The `traceparent` to send in place of what the event carries
    /// ([`Span::traceparent_over`]).
    pub fn traceparent_over(&self, carried: Option<&str>) -> Option<String> {
        carried
            .and_then(|c| parse_traceparent(c.trim()))
            .is_none_or(|(trace, ..)| trace == self.trace)
            .then(|| self.traceparent())
    }

    /// Starts a span under this one.
    pub fn start(&self, kind: SpanKind, name: impl Into<Cow<'static, str>>) -> Span {
        Span::recorded(self.clone(), self.trace, self.span, kind, name.into())
    }

    /// Runs `future` with this as [`current`].
    pub async fn scope<F: Future>(self, future: F) -> F::Output {
        CURRENT.scope(self, future).await
    }

    /// Runs `f` with this as [`current`].
    pub fn sync_scope<R>(self, f: impl FnOnce() -> R) -> R {
        CURRENT.sync_scope(self, f)
    }

    /// The event's context, from the hub.
    pub(crate) fn from_wire(tracing: &Arc<Tracing>, span: Option<&SpanContext>) -> Option<Self> {
        let span = span.filter(|s| s.span_id != 0 && tracing.enabled())?;
        Some(Self {
            trace: u128::from_be_bytes(span.trace_id.as_slice().try_into().ok()?),
            span: span.span_id,
            tracing: tracing.clone(),
        })
    }

    fn to_wire(&self) -> SpanContext {
        SpanContext {
            trace_id: self.trace.to_be_bytes().to_vec(),
            span_id: self.span,
        }
    }
}

/// The span this task works in, if its event's trace is recorded.
pub fn current() -> Option<TraceContext> {
    CURRENT.try_with(Clone::clone).ok()
}

/// [`TraceContext::traceparent`] of the current span, to send on to another
/// system. `None` when the event isn't recorded: send nothing then, and the
/// other system decides for itself.
pub fn traceparent() -> Option<String> {
    CURRENT.try_with(TraceContext::traceparent).ok()
}

/// Starts a span of `kind` under the current one. Nothing, at no cost, when
/// the event isn't recorded.
pub fn start(kind: SpanKind, name: impl Into<Cow<'static, str>>) -> Span {
    CURRENT
        .try_with(Clone::clone)
        .map_or_else(|_| Span::none(), |c| c.start(kind, name))
}

/// Starts a span of work inside the plugin ([`start`]).
pub fn span(name: impl Into<Cow<'static, str>>) -> Span {
    start(SpanKind::Internal, name)
}

/// Starts a span of a request to another system ([`start`]).
pub fn client(name: impl Into<Cow<'static, str>>) -> Span {
    start(SpanKind::Client, name)
}

/// Starts a span of a message handed to a broker ([`start`]).
pub fn producer(name: impl Into<Cow<'static, str>>) -> Span {
    start(SpanKind::Producer, name)
}

/// Starts spans under `context`, if there is one: for work done in another
/// task than its event's.
pub fn start_in(
    context: Option<&TraceContext>,
    kind: SpanKind,
    name: impl Into<Cow<'static, str>>,
) -> Span {
    context.map_or_else(Span::none, |c| c.start(kind, name))
}

/// A step being timed. It ends when it's dropped (or [`Span::end`]ed). One
/// for an event that isn't recorded does nothing.
#[must_use = "a span times what happens until it's dropped"]
pub struct Span {
    recording: Option<Box<Recording>>,
    /// How events emitted under it name it (a source's).
    origin: Origin,
}

struct Recording {
    context: TraceContext,
    parent: u64,
    kind: SpanKind,
    name: Cow<'static, str>,
    start: SystemTime,
    finish: Option<SystemTime>,
    /// When it was made: durations are measured on the monotonic clock.
    made: (SystemTime, Instant),
    attributes: Vec<Field>,
    error: Option<String>,
    /// Inside [`Span::run`]: ending now means it was cancelled.
    running: bool,
}

impl Span {
    fn none() -> Self {
        Self {
            recording: None,
            origin: Origin::default(),
        }
    }

    fn recorded(
        mut context: TraceContext,
        trace: u128,
        parent: u64,
        kind: SpanKind,
        name: Cow<'static, str>,
    ) -> Self {
        context.trace = trace;
        context.span = random().max(1);
        let now = SystemTime::now();
        Self {
            origin: Origin {
                traceparent: "".into(),
                span: Some(context.to_wire()),
            },
            recording: Some(Box::new(Recording {
                context,
                parent,
                kind,
                name,
                start: now,
                finish: None,
                made: (now, Instant::now()),
                attributes: vec![],
                error: None,
                running: false,
            })),
        }
    }

    /// Whether it's recorded: check it before working out a costly attribute.
    pub fn is_recorded(&self) -> bool {
        self.recording.is_some()
    }

    /// Adds an attribute; see OpenTelemetry's semantic conventions for names.
    /// Never put payloads or secrets in one.
    pub fn set(&mut self, key: &str, value: impl Into<AttrValue>) {
        if let Some(r) = self
            .recording
            .as_mut()
            .filter(|r| r.attributes.len() < MAX_ATTRIBUTES)
        {
            r.attributes.push(Field {
                key: cut(key, MAX_NAME),
                value: Some(FieldValue {
                    value: Some(value.into().0),
                }),
            });
        }
    }

    /// [`Span::set`], for a chain.
    pub fn with(mut self, key: &str, value: impl Into<AttrValue>) -> Self {
        self.set(key, value);
        self
    }

    /// Says when it started, for work that began before the span could.
    pub fn since(mut self, start: SystemTime) -> Self {
        if let Some(r) = &mut self.recording {
            r.start = start;
        }
        self
    }

    /// Says when it finished, for work that was done before the span could be
    /// made (a query whose rows become events one by one).
    pub fn until(mut self, finish: SystemTime) -> Self {
        if let Some(r) = &mut self.recording {
            r.finish = Some(finish);
        }
        self
    }

    /// Marks it failed, and why.
    pub fn fail(&mut self, error: impl Display) {
        if let Some(r) = &mut self.recording {
            r.error = Some(cut(&error.to_string(), MAX_TEXT));
        }
    }

    /// Its context, for spans under it in other tasks.
    pub fn context(&self) -> Option<TraceContext> {
        self.recording.as_ref().map(|r| r.context.clone())
    }

    /// The W3C `traceparent` that has another system's spans go on from it.
    pub fn traceparent(&self) -> Option<String> {
        self.recording.as_ref().map(|r| r.context.traceparent())
    }

    /// The `traceparent` to send in place of what the event carries
    /// (`carried`), if it should be replaced. One of the same trace came along
    /// from the event's source (its headers, passed on): this span is nearer.
    /// One of another trace was set on purpose, and stays.
    pub fn traceparent_over(&self, carried: Option<&str>) -> Option<String> {
        self.recording.as_ref()?.context.traceparent_over(carried)
    }

    /// Runs `future` as this span: what it starts goes under it, an `Err`
    /// marks it failed, and so does its being cancelled.
    pub async fn run<T, E: Display>(
        &mut self,
        future: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        let Some(context) = self.context() else {
            return future.await;
        };
        self.running(true);
        let result = context.scope(future).await;
        self.running(false);
        if let Err(e) = &result {
            self.fail(e);
        }
        result
    }

    /// [`Span::run`] for a function.
    pub fn run_sync<T, E: Display>(&mut self, f: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let Some(context) = self.context() else {
            return f();
        };
        let result = context.sync_scope(f);
        if let Err(e) = &result {
            self.fail(e);
        }
        result
    }

    /// Ends it now, rather than when it goes out of scope.
    pub fn end(self) {}

    fn running(&mut self, running: bool) {
        if let Some(r) = &mut self.recording {
            r.running = running;
        }
    }

    pub(crate) fn origin(&self) -> Origin {
        self.origin.clone()
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        let Some(mut r) = self.recording.take() else {
            return;
        };
        if r.running {
            r.error = Some("cancelled".into());
        }
        let finish = r.finish.unwrap_or_else(|| r.made.0 + r.made.1.elapsed());
        r.context.tracing.record(PbSpan {
            trace_id: r.context.trace.to_be_bytes().to_vec(),
            span_id: r.context.span,
            parent_span_id: r.parent,
            name: cut(&r.name, MAX_NAME),
            kind: PbKind::from(r.kind) as i32,
            start_time: timestamp(r.start.min(finish)),
            finish_time: timestamp(finish),
            attributes: std::mem::take(&mut r.attributes),
            error: r.error.take(),
        });
    }
}

fn timestamp(time: SystemTime) -> Option<pbjson_types::Timestamp> {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    Some(pbjson_types::Timestamp {
        seconds: i64::try_from(since.as_secs()).unwrap_or(i64::MAX),
        nanos: since.subsec_nanos() as i32,
    })
}

/// What an event that starts a trace says about where it comes from.
#[derive(Clone, Default)]
pub(crate) struct Origin {
    /// A caller's trace context, as it came (empty: none).
    pub(crate) traceparent: Arc<str>,
    /// The plugin's span, or its decision not to record.
    pub(crate) span: Option<SpanContext>,
}

impl Origin {
    pub(crate) fn caller(traceparent: Option<&str>) -> Self {
        Self {
            traceparent: traceparent
                .map(str::trim)
                .filter(|t| t.len() <= MAX_TRACEPARENT)
                .unwrap_or_default()
                .into(),
            span: None,
        }
    }
}

/// A caller's trace id, parent id and sampled flag, from a `traceparent`.
fn parse_traceparent(text: &str) -> Option<(u128, u64, bool)> {
    let hex = |s: &str, len: usize| {
        (s.len() == len
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .then(|| u128::from_str_radix(s, 16).ok())
        .flatten()
    };
    let mut parts = text.split('-');
    let version = hex(parts.next()?, 2)?;
    let trace = hex(parts.next()?, 32)?;
    let parent = hex(parts.next()?, 16)?;
    let flags = hex(parts.next()?, 2)?;
    if version == 0xff || (version == 0 && parts.next().is_some()) || trace == 0 || parent == 0 {
        return None;
    }
    Some((trace, parent as u64, flags & 1 == 1))
}

/// Starts a trace's first span, or decides that it isn't recorded.
pub(crate) fn begin(
    tracing: &Arc<Tracing>,
    kind: SpanKind,
    name: Cow<'static, str>,
    caller: Option<&str>,
) -> Span {
    let origin = Origin::caller(caller);
    let passed_on = Span {
        recording: None,
        origin: origin.clone(),
    };
    // Not tracing (or not told yet how): the hub decides.
    let Some(control) = tracing.control().filter(|_| tracing.enabled()) else {
        return passed_on;
    };
    let caller = parse_traceparent(&origin.traceparent).filter(|_| control.continue_traces);
    let (trace, parent, recorded) = match caller {
        Some((trace, parent, sampled)) => (trace, parent, sampled && control.sample_rate > 0.0),
        None => {
            // By its random bits, as the hub decides.
            let trace = new_trace();
            let rate = control.sample_rate;
            let recorded =
                rate > 0.0 && (rate >= 1.0 || (trace as u64 as f64) < rate * (u64::MAX as f64));
            (trace, 0, recorded)
        }
    };
    if recorded {
        let context = TraceContext {
            trace,
            span: 0,
            tracing: tracing.clone(),
        };
        return Span::recorded(context, trace, parent, kind, name);
    }
    if caller.is_some() {
        return passed_on; // the caller's trace goes on, unrecorded
    }
    Span {
        recording: None,
        origin: Origin {
            traceparent: "".into(),
            span: Some(SpanContext::default()),
        },
    }
}

/// The finished spans of a plugin on their way to the hub, and what the hub
/// said about tracing.
#[derive(Default)]
pub(crate) struct Tracing {
    /// The hub enabled TRACING on the last connection.
    enabled: AtomicBool,
    control: Mutex<Option<TraceControl>>,
    queue: Mutex<Queue>,
    queued: Notify,
    /// Held from taking a batch until it's sent.
    sending: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Queue {
    spans: VecDeque<PbSpan>,
    dropped: u64,
}

impl Tracing {
    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// A connection was accepted, with or without TRACING.
    pub(crate) fn accepted(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
        if !enabled {
            *self.control.lock() = None;
            *self.queue.lock() = Queue::default();
        }
    }

    pub(crate) fn set_control(&self, control: TraceControl) {
        *self.control.lock() = Some(control);
    }

    fn control(&self) -> Option<TraceControl> {
        *self.control.lock()
    }

    fn record(&self, span: PbSpan) {
        if !self.enabled() {
            return;
        }
        {
            let mut queue = self.queue.lock();
            if queue.spans.len() >= QUEUE {
                queue.dropped += 1;
                return;
            }
            queue.spans.push_back(span);
        }
        self.queued.notify_one();
    }

    fn take(&self) -> Option<Spans> {
        let mut queue = self.queue.lock();
        if queue.spans.is_empty() {
            return None;
        }
        let n = queue.spans.len().min(MAX_BATCH);
        Some(Spans {
            spans: queue.spans.drain(..n).collect(),
            dropped: std::mem::take(&mut queue.dropped),
        })
    }

    /// Sends what's queued. A batch cut off by the connection's end is lost.
    async fn send(&self, client: &HubClient) {
        let _sending = self.sending.lock().await;
        while client.stage() >= Stage::Ready
            && let Some(batch) = self.take()
        {
            if client.send_spans(&encode_message(&batch)).await.is_err() {
                return;
            }
        }
    }

    /// The last spans, before the plugin's `Exit`.
    pub(crate) async fn flush(&self, client: &HubClient, timeout: Duration) {
        let _ = tokio::time::timeout(timeout, self.send(client)).await;
    }
}

/// Sends finished spans for as long as the plugin runs.
pub(crate) async fn run(client: Arc<HubClient>) {
    let tracing = client.tracing().clone();
    loop {
        tracing.queued.notified().await;
        tokio::time::sleep(LINGER).await;
        client.wait_for(Stage::Ready).await;
        tracing.send(&client).await;
    }
}

/// For a plugin's own tests: a recorded trace, and the spans made in it.
#[doc(hidden)]
#[derive(Clone)]
pub struct Recorder(Arc<Tracing>);

impl Default for Recorder {
    fn default() -> Self {
        let tracing = Tracing::default();
        tracing.accepted(true);
        Self(Arc::new(tracing))
    }
}

impl Recorder {
    /// A recorded event's context.
    pub fn context(&self) -> TraceContext {
        TraceContext {
            trace: new_trace(),
            span: random().max(1),
            tracing: self.0.clone(),
        }
    }

    /// The spans finished since the last call.
    pub fn spans(&self) -> Vec<PbSpan> {
        self.0.queue.lock().spans.drain(..).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn spans_nest_and_say_what_failed() {
        let recorder = Recorder::default();
        let event = recorder.context();
        let result: Result<(), String> = event
            .clone()
            .scope(async {
                let mut outer = span("outer").with("n", 3u32);
                outer
                    .run(async {
                        let inner = client("inner");
                        assert_eq!(
                            inner.traceparent().unwrap()[..35],
                            event.traceparent()[..35],
                            "the same trace"
                        );
                        assert_ne!(inner.traceparent(), traceparent());
                        drop(inner);
                        Err("no luck".to_string())
                    })
                    .await
            })
            .await;
        assert!(result.is_err());
        assert!(current().is_none());
        let spans = recorder.spans();
        let [inner, outer] = &spans[..] else {
            panic!("{spans:?}")
        };
        assert_eq!((&*inner.name, &*outer.name), ("inner", "outer"));
        assert_eq!(outer.parent_span_id, event.span);
        assert_eq!(inner.parent_span_id, outer.span_id);
        assert_eq!(outer.error.as_deref(), Some("no luck"));
        assert_eq!(inner.error, None);
        assert_eq!(outer.attributes[0].key, "n");
        assert_eq!(outer.trace_id, event.trace.to_be_bytes());
    }

    #[test]
    fn a_carried_traceparent_stays_only_if_its_another_trace() {
        let context = Recorder::default().context();
        let span = context.start(SpanKind::Client, "send");
        let ours = span.traceparent();
        let passed_along = context.traceparent();
        for replaced in [None, Some(&*passed_along), Some("nonsense")] {
            assert_eq!(span.traceparent_over(replaced), ours);
        }
        let other = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        assert_eq!(span.traceparent_over(Some(other)), None);
    }

    #[tokio::test]
    async fn nothing_happens_outside_a_recorded_trace() {
        let mut span = client("x").with("k", "v");
        assert!(!span.is_recorded() && span.traceparent().is_none());
        let done: Result<u8, String> = span.run(async { Ok(1) }).await;
        assert_eq!((done, traceparent()), (Ok(1), None));
    }

    #[tokio::test]
    async fn a_cancelled_span_says_so() {
        let recorder = Recorder::default();
        let mut span = recorder.context().start(SpanKind::Client, "slow");
        let waiting = span.run(std::future::pending::<Result<(), String>>());
        assert!(
            tokio::time::timeout(Duration::from_millis(5), waiting)
                .await
                .is_err()
        );
        drop(span);
        assert_eq!(recorder.spans()[0].error.as_deref(), Some("cancelled"));
    }

    #[test]
    fn a_trace_starts_as_the_hub_says() {
        let tracing = Arc::new(Tracing::default());
        let open = |caller| begin(&tracing, SpanKind::Server, "in".into(), caller);
        let caller = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        let quiet = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00";
        // Not enabled, or not told how: left to the hub.
        let span = open(Some(caller));
        assert!(!span.is_recorded());
        assert_eq!(&*span.origin().traceparent, caller);
        assert_eq!(span.origin().span, None);

        tracing.accepted(true);
        let rate = |sample_rate, continue_traces| {
            tracing.set_control(TraceControl {
                sample_rate,
                continue_traces,
            });
        };
        rate(1e-12, true);
        let span = open(Some(caller));
        assert_eq!(span.traceparent().unwrap()[..35], caller[..35]);
        let context = span.origin().span.unwrap();
        assert_eq!(context.trace_id[..2], [0x0a, 0xf7]);
        drop(span);
        assert_eq!(
            tracing.queue.lock().spans[0].parent_span_id,
            0xb7ad6b7169203331
        );
        // The caller doesn't record: its trace goes on all the same.
        let span = open(Some(quiet));
        assert!(!span.is_recorded());
        assert_eq!(
            (&*span.origin().traceparent, span.origin().span),
            (quiet, None)
        );
        // No caller: decided here, and said so.
        assert_eq!(open(None).origin().span, Some(SpanContext::default()));
        rate(1.0, false);
        let span = open(Some(caller));
        assert_ne!(span.traceparent().unwrap()[..35], caller[..35]);
        rate(0.0, true);
        assert!(!open(Some(caller)).is_recorded());
    }

    #[test]
    fn a_full_queue_drops_and_counts() {
        let recorder = Recorder::default();
        let context = recorder.context();
        for _ in 0..QUEUE + 3 {
            context.start(SpanKind::Internal, "s").end();
        }
        let batch = recorder.0.take().unwrap();
        assert_eq!((batch.spans.len(), batch.dropped), (MAX_BATCH, 3));
    }
}

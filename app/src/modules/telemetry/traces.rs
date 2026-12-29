//! Distributed tracing (`[telemetry.traces]`, opt-in): the hub records a
//! span for each step an event takes, plugins add theirs (capability
//! `TRACING`), and all are exported over OTLP (`otlp_traces.rs`).
//!
//! - A trace that starts (a source's event, an inject) is recorded or not,
//!   decided once from its rate (`sample_rate`, a scene's
//!   `defaults.trace_sample_rate`), by the hub or by a source that opens
//!   the trace itself, and carried in the event's metadata (`sampled`), so
//!   every hop and every instance agrees.
//! - Its first span is the source's: from the event's arrival at the hub
//!   until it's routed (and stored where a target's queue is durable).
//! - Each hop's span runs from the event's queueing until its node is done
//!   with it, under the span of the node that produced the event. In it:
//!   writing it to its queue's store, its wait in the queue, and each
//!   delivery to the plugin, whose own spans go under that.
//! - Mapping, forwarding to another instance, and what went wrong on the way
//!   to a target are spans under the producer's.
//!
//! A flwrs trace id is a ULID: its 128 bits are the W3C trace id as they
//! are. A hop's span id is a hash of its event id and node, so nothing more
//! has to travel with the event, and a hop finished on another instance
//! keeps its id.
//!
//! Recording never waits: finished spans go to a bounded channel, and are
//! dropped (and counted) when the exporter can't keep up.

use flwrs_plugin::schema::protocol::{EventMetadata, SpanContext};
use parking_lot::{Mutex, RwLock};
use std::borrow::Cow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};
use ulid::Ulid;

/// Finished spans waiting for the exporter, at most.
const BUFFER: usize = 32_768;

pub(crate) struct Tracer {
    /// `[telemetry.traces] sample_rate`: scenes' default.
    pub rate: f64,
    /// Whether callers' `traceparent`s are honoured.
    pub continue_traces: bool,
    spans: mpsc::Sender<Span>,
    dropped: AtomicU64,
}

static TRACER: OnceLock<Tracer> = OnceLock::new();
/// The exporter's end, until it takes it.
static FINISHED: Mutex<Option<mpsc::Receiver<Span>>> = Mutex::new(None);

/// Turns tracing on (once, before any scene runs).
pub(crate) fn init(rate: f64, continue_traces: bool) {
    let (spans, finished) = mpsc::channel(BUFFER);
    let tracer = Tracer {
        rate,
        continue_traces,
        spans,
        dropped: AtomicU64::new(0),
    };
    if TRACER.set(tracer).is_ok() {
        *FINISHED.lock() = Some(finished);
    }
}

/// The tracer, when tracing is on.
pub(crate) fn tracer() -> Option<&'static Tracer> {
    TRACER.get()
}

/// The finished spans, for the exporter (once).
#[cfg_attr(not(feature = "otel"), allow(dead_code, reason = "the exporter"))]
pub(crate) fn finished() -> Option<mpsc::Receiver<Span>> {
    FINISHED.lock().take()
}

/// The rate a scene's traces are recorded at (0: none).
pub(crate) fn rate_of(scene: Option<f64>) -> f64 {
    tracer().map_or(0.0, |t| scene.unwrap_or(t.rate).clamp(0.0, 1.0))
}

/// Whether a trace that starts now is recorded: by its id's random bits, so
/// no other randomness is needed.
pub(crate) fn sample(rate: f64, trace: Ulid) -> bool {
    rate > 0.0 && (rate >= 1.0 || (trace.0 as u64 as f64) < rate * (u64::MAX as f64))
}

/// Counts spans that were lost before they got here.
pub(crate) fn plugin_dropped(n: u64) {
    if let Some(tracer) = tracer() {
        tracer.dropped.fetch_add(n, Ordering::Relaxed);
    }
}

impl Tracer {
    fn record(&self, span: Span) {
        if self.spans.try_send(span).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Spans dropped since the last call.
    #[cfg_attr(not(feature = "otel"), allow(dead_code, reason = "the exporter"))]
    pub(crate) fn take_dropped(&self) -> u64 {
        self.dropped.swap(0, Ordering::Relaxed)
    }
}

/// A caller's trace context, from a W3C `traceparent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Caller {
    pub trace: Ulid,
    pub parent: u64,
    pub sampled: bool,
}

/// Reads a `traceparent` (`00-<32 hex>-<16 hex>-<2 hex>`; a later version
/// may have more after it). `None` for anything else.
pub(crate) fn parse_traceparent(text: &str) -> Option<Caller> {
    let hex = |s: &str, len: usize| {
        (s.len() == len
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .then(|| u128::from_str_radix(s, 16).ok())
        .flatten()
    };
    let mut parts = text.trim().split('-');
    let version = hex(parts.next()?, 2)?;
    let trace = hex(parts.next()?, 32)?;
    let parent = hex(parts.next()?, 16)?;
    let flags = hex(parts.next()?, 2)?;
    if version == 0xff || (version == 0 && parts.next().is_some()) || trace == 0 || parent == 0 {
        return None;
    }
    Some(Caller {
        trace: Ulid(trace),
        parent: parent as u64,
        sampled: flags & 1 == 1,
    })
}

/// The metadata a plugin's new trace starts with when its event names a
/// caller's (`FrameHeader.traceparent`), if tracing is on and honours it.
/// Its hop count is 0: the router takes it for a new trace.
pub(crate) fn caller_metadata(traceparent: &str) -> Option<EventMetadata> {
    if traceparent.is_empty() || !tracer()?.continue_traces {
        return None;
    }
    let caller = parse_traceparent(traceparent)?;
    Some(EventMetadata {
        trace_id: caller.trace.to_string(),
        sampled: caller.sampled,
        parent_span_id: caller.parent,
        ..Default::default()
    })
}

/// The metadata a plugin's new trace starts with when the plugin (with
/// `TRACING`) named its own span, or decided not to record the trace.
pub(crate) fn plugins_metadata(span: &SpanContext) -> EventMetadata {
    let given = <[u8; 16]>::try_from(span.trace_id.as_slice())
        .map(u128::from_be_bytes)
        .ok()
        .filter(|t| *t != 0);
    EventMetadata {
        trace_id: given.map_or_else(Ulid::generate, Ulid).to_string(),
        sampled: given.is_some() && span.span_id != 0,
        parent_span_id: span.span_id,
        ..Default::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpanKind {
    /// A source's event, handed to the hub.
    Producer,
    /// An event's stay with a node: queued, delivered, done with.
    Consumer,
    Internal,
    /// A request to a store or another instance.
    Client,
    /// A plugin's: a request it served.
    Server,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Attr {
    Text(String),
    Int(i64),
    Float(f64),
    Bool(bool),
}

pub(crate) type Attrs = Vec<(Cow<'static, str>, Attr)>;

/// A finished span. Times in nanoseconds since the epoch.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(not(feature = "otel"), allow(dead_code, reason = "the exporter"))]
pub(crate) struct Span {
    pub trace: u128,
    pub id: u64,
    /// 0: none.
    pub parent: u64,
    pub kind: SpanKind,
    pub name: String,
    pub start: u64,
    pub end: u64,
    pub attrs: Attrs,
    /// Failed, and why.
    pub error: Option<String>,
}

/// Where a recorded event is in its stay with a node.
#[derive(Debug, Default)]
pub(crate) struct Hop {
    /// Back in the queue since then (0: it's been there since it came).
    waiting: u64,
    /// With the plugin since then (0: it isn't).
    delivered: u64,
    /// Why its last delivery failed.
    why: Option<String>,
}

impl Hop {
    /// It can't be delivered: why.
    pub(crate) fn failed(&mut self, why: String) {
        self.why = Some(why);
    }

    /// Why it's given up on.
    pub(crate) fn why(&self) -> &str {
        self.why.as_deref().unwrap_or("out of attempts")
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

fn nanos(time: &pbjson_types::Timestamp) -> u64 {
    u64::try_from(time.seconds)
        .unwrap_or(0)
        .saturating_mul(1_000_000_000)
        .saturating_add(u64::try_from(time.nanos).unwrap_or(0))
}

/// A span id from `parts`; never 0 (which means none).
fn hash(seed: u64, parts: &[&str]) -> u64 {
    let mut bytes = Vec::with_capacity(64);
    for part in parts {
        bytes.extend_from_slice(part.as_bytes());
        bytes.push(0);
    }
    twox_hash::XxHash3_64::oneshot_with_seed(seed, &bytes).max(1)
}

/// What a node's spans say about it, and how their ids are made. Shared by
/// its router, its queue and its plugin's connection.
#[derive(Debug)]
pub(crate) struct NodeTracer {
    scene_id: String,
    node_id: String,
    plugin_id: String,
    /// The node's name (a rename doesn't restart it).
    name: RwLock<Arc<str>>,
    /// Told apart by instance: a broadcast node's replicas each handle the
    /// same event.
    seed: u64,
    /// What it does with its events: "process".
    does: &'static str,
    /// The share of the scene's new traces to record: what its plugin is
    /// told (`TRACE_CONTROL`).
    rate: watch::Sender<f64>,
}

impl NodeTracer {
    /// `per_instance`: the instance's id, for a node whose replicas all get
    /// every event.
    pub(crate) fn new(
        scene_id: &str,
        node_id: &str,
        plugin_id: &str,
        name: &str,
        per_instance: Option<&str>,
    ) -> Arc<Self> {
        Arc::new(Self {
            scene_id: scene_id.into(),
            node_id: node_id.into(),
            plugin_id: plugin_id.into(),
            name: RwLock::new(name.into()),
            seed: per_instance.map_or(0, |i| hash(0, &[i])),
            does: "process",
            rate: watch::Sender::new(0.0),
        })
    }

    /// A tunnel sink's events on their way to a subscriber elsewhere:
    /// spans of their own, told apart by the subscriber.
    #[cfg(feature = "cluster")]
    pub(crate) fn forwarding(&self, to: &str) -> Arc<Self> {
        Arc::new(Self {
            scene_id: self.scene_id.clone(),
            node_id: self.node_id.clone(),
            plugin_id: self.plugin_id.clone(),
            name: RwLock::new(self.name.read().clone()),
            seed: hash(self.seed, &[to]),
            does: "forward",
            rate: watch::Sender::new(0.0),
        })
    }

    pub(crate) fn rename(&self, name: &str) {
        if **self.name.read() != *name {
            *self.name.write() = name.into();
        }
    }

    pub(crate) fn set_rate(&self, rate: f64) {
        self.rate.send_if_modified(|r| {
            let changed = *r != rate;
            *r = rate;
            changed
        });
    }

    /// The share of new traces its plugin is to record, as it changes.
    pub(crate) fn rate(&self) -> watch::Receiver<f64> {
        self.rate.subscribe()
    }

    /// The span of this node's handling of an event.
    fn span_of(&self, event_id: &str) -> u64 {
        hash(self.seed, &[event_id, &self.node_id])
    }

    /// The span of one delivery of an event to its plugin.
    fn delivery_of(&self, event_id: &str, attempt: u32) -> u64 {
        let attempt = attempt.max(1).to_string();
        hash(self.seed, &[event_id, &self.node_id, "deliver", &attempt])
    }

    /// What the plugin is told of a recorded event's delivery
    /// (`FrameHeader.span`): its spans go under it.
    pub(crate) fn delivery(&self, meta: &EventMetadata, attempt: u32) -> Option<SpanContext> {
        tracer()?;
        Some(SpanContext {
            trace_id: trace_of(meta)?.to_be_bytes().to_vec(),
            span_id: self.delivery_of(&meta.event_id, attempt),
        })
    }

    fn attrs(&self) -> Attrs {
        vec![
            ("scene.id".into(), Attr::Text(self.scene_id.clone())),
            ("node.id".into(), Attr::Text(self.node_id.clone())),
            ("plugin.id".into(), Attr::Text(self.plugin_id.clone())),
        ]
    }

    /// Makes `meta` (an event this node handled) the metadata of an event it
    /// hands on: under this node's span, handed over now.
    pub(crate) fn hand_on(&self, meta: &mut EventMetadata) {
        if meta.sampled {
            meta.parent_span_id = self.span_of(&meta.event_id);
            meta.enqueue_time = Some(crate::modules::director::running::now());
        }
    }

    /// Records a span of this node's: `what` it did.
    #[allow(clippy::too_many_arguments)]
    fn record(
        &self,
        meta: &EventMetadata,
        id: u64,
        parent: u64,
        kind: SpanKind,
        what: &str,
        start: u64,
        more: Attrs,
        error: Option<String>,
    ) {
        let (Some(tracer), Some(trace)) = (tracer(), trace_of(meta)) else {
            return;
        };
        let end = now();
        let mut attrs = self.attrs();
        attrs.extend(more);
        tracer.record(Span {
            trace,
            id,
            parent,
            kind,
            name: format!("{} {what}", self.name.read()),
            // Another instance's clock may be ahead of this one's.
            start: start.min(end),
            end,
            attrs,
            error,
        });
    }

    /// A recorded event leaves its queue for the plugin: its wait, in a
    /// queue of `kind`.
    pub(crate) fn sent(&self, meta: &EventMetadata, hop: &mut Hop, kind: &str) {
        let since = match hop.waiting {
            0 => meta.enqueue_time.as_ref().map_or_else(now, nanos),
            since => since,
        };
        self.record(
            meta,
            random_id(),
            self.span_of(&meta.event_id),
            SpanKind::Internal,
            "queue",
            since,
            vec![("queue.type".into(), Attr::Text(kind.into()))],
            None,
        );
        hop.delivered = now();
    }

    /// The plugin is done with a delivery of it, or it failed: why.
    pub(crate) fn answered(
        &self,
        meta: &EventMetadata,
        attempt: u32,
        hop: &mut Hop,
        error: Option<&str>,
    ) {
        if hop.delivered == 0 {
            return;
        }
        self.record(
            meta,
            self.delivery_of(&meta.event_id, attempt),
            self.span_of(&meta.event_id),
            SpanKind::Client,
            "deliver",
            hop.delivered,
            vec![("event.attempt".into(), Attr::Int(i64::from(attempt.max(1))))],
            error.map(str::to_string),
        );
        *hop = Hop {
            waiting: now(),
            delivered: 0,
            why: error.map(str::to_string),
        };
    }

    /// The node is done with a sampled event: its hop's span.
    pub(crate) fn finish(
        &self,
        meta: &EventMetadata,
        attempt: u32,
        size: usize,
        error: Option<String>,
    ) {
        self.record(
            meta,
            self.span_of(&meta.event_id),
            meta.parent_span_id,
            SpanKind::Consumer,
            self.does,
            meta.enqueue_time.as_ref().map_or_else(now, nanos),
            vec![
                ("event.id".into(), Attr::Text(meta.event_id.clone())),
                ("event.size".into(), Attr::Int(size as i64)),
                (
                    "event.attempts".into(),
                    Attr::Int(i64::from(attempt.max(1))),
                ),
                ("event.hops".into(), Attr::Int(i64::from(meta.hops))),
            ],
            error,
        );
    }

    /// The first span of a trace that starts with this node's event; it ends
    /// when it's dropped. `meta` gets it as its parent.
    pub(crate) fn start(self: &Arc<Self>, meta: &mut EventMetadata, size: usize) -> Option<Step> {
        if !meta.sampled {
            return None;
        }
        let mut root = self.step(meta, SpanKind::Producer, "emit")?;
        meta.parent_span_id = root.id;
        meta.enqueue_time = Some(crate::modules::director::running::now());
        root.set("event.size", Attr::Int(size as i64));
        Some(root)
    }

    /// Starts timing a step of this node's work on a recorded event, under
    /// its parent (what this node did to make it).
    pub(crate) fn step(
        self: &Arc<Self>,
        meta: &EventMetadata,
        kind: SpanKind,
        what: &'static str,
    ) -> Option<Step> {
        if !meta.sampled {
            return None;
        }
        tracer()?;
        Some(Step {
            node: self.clone(),
            meta: EventMetadata {
                trace_id: meta.trace_id.clone(),
                ..Default::default()
            },
            id: random_id(),
            parent: meta.parent_span_id,
            kind,
            what,
            start: now(),
            attrs: vec![],
            error: None,
            discarded: false,
        })
    }

    /// The same, under this node's handling of the event (one in its queue).
    pub(crate) fn step_within(
        self: &Arc<Self>,
        meta: &EventMetadata,
        kind: SpanKind,
        what: &'static str,
    ) -> Option<Step> {
        let mut step = self.step(meta, kind, what)?;
        step.parent = self.span_of(&meta.event_id);
        Some(step)
    }

    /// An event of this node's that didn't reach a target: why, as a failed
    /// span under its parent (this node's own).
    pub(crate) fn failed(
        self: &Arc<Self>,
        meta: &EventMetadata,
        what: &'static str,
        target: &str,
        error: &str,
    ) {
        if let Some(mut step) = self.step(meta, SpanKind::Internal, what) {
            if !target.is_empty() {
                step.set("target.node.id", Attr::Text(target.into()));
            }
            step.error = Some(error.into());
        }
    }

    /// A span the node's plugin sent (`SPANS`), cut to the protocol's
    /// limits. `false`: it isn't one.
    pub(crate) fn plugins(&self, span: flwrs_plugin::schema::protocol::Span) -> bool {
        use flwrs_plugin::plugin::trace::{MAX_ATTRIBUTES, MAX_NAME, MAX_TEXT};
        use flwrs_plugin::schema::payload::field_value::Value;
        use flwrs_plugin::schema::protocol::span_kind::Enum as Kind;
        let kind = match span.kind() {
            Kind::Undefined => return false,
            Kind::Internal => SpanKind::Internal,
            Kind::Server => SpanKind::Server,
            Kind::Client => SpanKind::Client,
            Kind::Producer => SpanKind::Producer,
            Kind::Consumer => SpanKind::Consumer,
        };
        let trace = match <[u8; 16]>::try_from(span.trace_id.as_slice()) {
            Ok(bytes) => u128::from_be_bytes(bytes),
            Err(_) => return false,
        };
        let (Some(start), Some(end)) = (&span.start_time, &span.finish_time) else {
            return false;
        };
        if trace == 0 || span.span_id == 0 || span.name.is_empty() {
            return false;
        }
        let Some(tracer) = tracer() else {
            return true;
        };
        let cut = |text: String, max: usize| match text.char_indices().nth(max) {
            Some((end, _)) => text[..end].to_string(),
            None => text,
        };
        let mut attrs = self.attrs();
        let given = span.attributes.into_iter().take(MAX_ATTRIBUTES);
        attrs.extend(given.filter_map(|f| {
            let value = match f.value?.value? {
                Value::String(v) => Attr::Text(cut(v, MAX_TEXT)),
                Value::Bool(v) => Attr::Bool(v),
                Value::I32(v) => Attr::Int(v.into()),
                Value::U32(v) => Attr::Int(v.into()),
                Value::I64(v) => Attr::Int(v),
                Value::U64(v) => Attr::Int(i64::try_from(v).unwrap_or(i64::MAX)),
                Value::F32(v) => Attr::Float(v.into()),
                Value::F64(v) => Attr::Float(v),
                _ => return None,
            };
            // The node's own ids are the hub's to say.
            let key = cut(f.key, MAX_NAME);
            (!matches!(&*key, "scene.id" | "node.id" | "plugin.id")).then_some((key.into(), value))
        }));
        let (start, end) = (nanos(start), nanos(end));
        tracer.record(Span {
            trace,
            id: span.span_id,
            parent: span.parent_span_id,
            kind,
            name: format!("{} {}", self.name.read(), cut(span.name, MAX_NAME)),
            start: start.min(end),
            end,
            attrs,
            error: span.error.map(|e| cut(e, MAX_TEXT)),
        });
        true
    }
}

fn trace_of(meta: &EventMetadata) -> Option<u128> {
    Ulid::from_string(&meta.trace_id).ok().map(|t| t.0)
}

fn random_id() -> u64 {
    hash(0, &[&Ulid::generate().to_string()])
}

/// A step being timed: its span is recorded when it's dropped.
pub(crate) struct Step {
    node: Arc<NodeTracer>,
    /// Only the trace id.
    meta: EventMetadata,
    id: u64,
    parent: u64,
    kind: SpanKind,
    what: &'static str,
    start: u64,
    attrs: Attrs,
    /// Why it failed.
    pub error: Option<String>,
    discarded: bool,
}

impl Step {
    pub(crate) fn set(&mut self, key: &'static str, value: Attr) {
        self.attrs.push((key.into(), value));
    }

    /// It didn't happen after all.
    pub(crate) fn discard(mut self) {
        self.discarded = true;
    }
}

impl Drop for Step {
    fn drop(&mut self) {
        if !self.discarded {
            self.node.record(
                &self.meta,
                self.id,
                self.parent,
                self.kind,
                self.what,
                self.start,
                std::mem::take(&mut self.attrs),
                self.error.take(),
            );
        }
    }
}

/// Tests: the process' spans, collected by scene (tests share the process
/// under `cargo test`). Nothing is recorded unless a scene sets its rate.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    static SPANS: Mutex<Vec<Span>> = Mutex::new(Vec::new());

    pub(crate) fn install() {
        init(0.0, true);
    }

    fn collect() {
        if let Some(rx) = FINISHED.lock().as_mut() {
            while let Ok(span) = rx.try_recv() {
                SPANS.lock().push(span);
            }
        }
    }

    /// The scene's spans so far.
    pub(crate) fn of_scene(id: &str) -> Vec<Span> {
        collect();
        let scene = Attr::Text(id.into());
        SPANS
            .lock()
            .iter()
            .filter(|s| s.attrs.iter().any(|(k, v)| k == "scene.id" && *v == scene))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traceparents() {
        let ok = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        let c = parse_traceparent(ok).unwrap();
        assert_eq!(c.trace.0, 0x0af7651916cd43dd8448eb211c80319c);
        assert_eq!((c.parent, c.sampled), (0xb7ad6b7169203331, true));
        // The trace id survives as a ULID's text, whatever its bits.
        let high = "00-ffffffffffffffffffffffffffffffff-b7ad6b7169203331-00";
        let c = parse_traceparent(high).unwrap();
        assert_eq!(Ulid::from_string(&c.trace.to_string()).unwrap(), c.trace);
        assert!(!c.sampled);
        // A later version, with more.
        assert!(parse_traceparent(&format!("cc{}-more", &ok[2..])).is_some());
        for bad in [
            "",
            "00",
            &ok[..54],
            &format!("{ok}-more"),
            &format!("ff{}", &ok[2..]),
            &ok.to_uppercase(),
            "00-00000000000000000000000000000000-b7ad6b7169203331-01",
            "00-0af7651916cd43dd8448eb211c80319c-0000000000000000-01",
            "00-+af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        ] {
            assert_eq!(parse_traceparent(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn sampling_follows_the_rate() {
        let ids: Vec<Ulid> = (0..20_000).map(|_| Ulid::generate()).collect();
        let share = |rate| ids.iter().filter(|i| sample(rate, **i)).count() as f64 / 20_000.0;
        assert_eq!((share(0.0), share(1.0)), (0.0, 1.0));
        assert!((share(0.1) - 0.1).abs() < 0.02, "{}", share(0.1));
        // The same trace: the same answer, and a higher rate keeps it.
        assert!(ids.iter().all(|i| !sample(0.1, *i) || sample(0.5, *i)));
    }

    #[test]
    fn a_hops_span_id_is_its_events_and_nodes() {
        let node = |id, instance| NodeTracer::new("s", id, "p", "n", instance);
        let a = node("a", None).span_of("e");
        assert_eq!(a, node("a", None).span_of("e"));
        assert_ne!(a, node("b", None).span_of("e"));
        assert_ne!(a, node("a", None).span_of("f"));
        assert_ne!(
            node("a", Some("i1")).span_of("e"),
            node("a", Some("i2")).span_of("e")
        );
    }
}

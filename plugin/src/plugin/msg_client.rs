//! Reconnectable connection from a plugin to the hub (protocol v2).
//!
//! The writer half is shared (runner, `LocalSink`, logger); the reader half
//! belongs to the runner's current [`Session`]. Every connection goes through
//! three stages, and each kind of message needs a minimum stage:
//!
//! - `Down`: no connection, or one on which `Initialize` hasn't been sent.
//!   Nothing else may be sent (`Initialize` must be the first frame).
//! - `Initializing`: `Initialize` sent. Logs, errors and `Exit` may be sent.
//! - `Ready`: the hub answered with `InitializeResponse`. Data events, acks
//!   and pings may be sent.
//!
//! Sends below their required stage fail fast with `NotConnected`.
//!
//! The reader task handles the protocol's own traffic itself: it answers
//! `PING`, adds `CREDIT`, resolves the hub's `ACK` / `NACK` of emitted events,
//! checks the hub's sequence numbers and the liveness timeout. The runner only
//! sees acceptance, `Shutdown` and incoming data events.
//!
//! Redirects (capability `REDIRECT`): a `Shutdown` naming other hubs before
//! acceptance ends the connection like a disconnect, and [`Redirected`]
//! keeps the hubs it named. Each connection goes to the first of them that
//! answers (one that doesn't is dropped from the list); a lost connection
//! puts its hub last, so the next one tries the others first; once none is
//! left, or one of them refuses the plugin, connections go to the configured
//! hub again.

use crate::plugin::blob::Blobs;
use crate::plugin::core::{InboundEvent, InputRef};
use crate::plugin::credits::{Acquire, Credits, Grant};
use crate::plugin::event_log::EventLog;
use crate::plugin::frame::{
    Frame, FrameError, READ_BUFFER, SeqCounter, WRITE_BATCH, WireMessage, encode_frame,
    encode_message, read_frame,
};
use crate::plugin::live::LiveFeedPublisher;
use crate::plugin::reservations::Reservations;
use crate::plugin::slots::{Claim, SlotRange, Slots};
use crate::plugin::state::State;
use crate::plugin::trace::{Origin, TraceContext, Tracing};
use crate::schema::payload::PluginPayload;
use crate::schema::protocol::{
    Ack, Credit, Event, EventLogCancel, EventLogQuery, FrameHeader, InitializeResponse,
    LiveFeedControl, Nack, Ping, Pong, Redirect, Shutdown, capability::Enum as Capability,
    msg_code::Enum as MsgCode, plugin_type::Enum as PluginType,
};
use bytes::BytesMut;
use prost::Message;
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, Notify, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

pub(crate) type BoxedReader = Box<dyn AsyncRead + Send + Unpin>;
pub(crate) type BoxedWriter = Box<dyn AsyncWrite + Send + Unpin>;

/// A silent hub is given up on after this many heartbeat intervals.
const MISSED_HEARTBEATS: u32 = 3;

/// Frames sent this soon after a write wait for others to go with them, until
/// the sending task gives way: under load that's many per write.
const WRITE_GAP: Duration = Duration::from_micros(50);
/// How long a connection being closed may take over its last messages.
const LAST_WRITE: Duration = Duration::from_secs(1);

/// Redirects followed in a row without being accepted; past this, the next
/// connection goes to the configured hub after a backoff delay.
pub(crate) const MAX_REDIRECTS: u32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Stage {
    Down,
    Initializing,
    Ready,
}

/// What the runner gets from a session.
#[derive(Debug)]
pub(crate) enum Incoming {
    Accepted(InitializeResponse),
    Shutdown(Shutdown),
    Event(InboundEvent),
    /// `SLOTS`: the hub claimed slots for the plugin (already in its
    /// `Slots`); the runner calls the plugin's hook.
    SlotClaim(Claim),
    /// `SLOTS`: the hub asks the plugin to let slots go; the runner calls the
    /// plugin's hook once earlier events are done, then answers.
    SlotRelease {
        conn_id: u64,
        request_id: u64,
        ranges: Vec<SlotRange>,
    },
}

/// The hub's answer to an emitted event.
pub(crate) type Confirmation = Result<(), crate::plugin::core::Unconfirmed>;

struct Conn {
    id: u64,
    writer: BoxedWriter,
    /// Frames not written yet (see [`Conn::write`]).
    unwritten: BytesMut,
    /// When something was last written.
    write_time: Option<Instant>,
    /// Told when something was left in `unwritten`; its task writes it.
    dirty: Arc<Notify>,
    /// Seqs for outgoing EVENTs.
    seqs: SeqCounter,
    /// The hub enabled ACKS on this connection.
    acks: bool,
    /// The hub enabled LIVE_FEED on this connection.
    live_feed: bool,
    /// The hub enabled EVENT_LOG on this connection.
    event_log: bool,
    /// The hub enabled RESERVATIONS on this connection.
    reservations: bool,
    /// The hub enabled STATE on this connection.
    state: bool,
    /// The hub enabled SLOTS on this connection.
    slots: bool,
    /// The hub enabled BLOB_REF on this connection.
    blobs: bool,
    /// The hub enabled TRACING on this connection.
    tracing: bool,
    /// The largest event body the hub takes (0: not said).
    max_event_bytes: u64,
    /// Larger events may go as blobs (with `blobs`).
    blob_fallback: bool,
    /// Emitted events waiting for the hub's ACK / NACK.
    confirms: HashMap<u64, oneshot::Sender<Confirmation>>,
}

impl Conn {
    /// Writes `frame`: at once if the last write was a while ago, else
    /// together with others right after it. Under load, many small frames
    /// then take one write; an event on its own never waits.
    async fn write(&mut self, frame: &[u8]) -> io::Result<()> {
        let now = Instant::now();
        let busy = self.write_time.is_some_and(|t| now - t < WRITE_GAP);
        if self.unwritten.is_empty() && !busy {
            self.write_time = Some(now);
            self.writer.write_all(frame).await?;
            return self.writer.flush().await;
        }
        self.unwritten.extend_from_slice(frame);
        if !busy || self.unwritten.len() >= WRITE_BATCH {
            return self.write_out().await;
        }
        self.dirty.notify_one();
        Ok(())
    }

    /// Adds `frame` to what the next [`Conn::write`] writes, for a frame
    /// another one follows at once.
    async fn hold(&mut self, frame: &[u8]) -> io::Result<()> {
        if frame.len() >= WRITE_BATCH {
            return self.write(frame).await;
        }
        self.unwritten.extend_from_slice(frame);
        if self.unwritten.len() >= WRITE_BATCH {
            return self.write_out().await;
        }
        Ok(())
    }

    /// Writes what's left. Cut off, it goes on where it stopped.
    async fn write_out(&mut self) -> io::Result<()> {
        if self.unwritten.is_empty() {
            return Ok(());
        }
        self.write_time = Some(Instant::now());
        while !self.unwritten.is_empty() {
            if self.writer.write_buf(&mut self.unwritten).await? == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
        }
        self.writer.flush().await
    }
}

pub(crate) struct HubClient {
    /// The configured hubs, in order (`--host` may list several).
    hubs: Vec<(String, u16)>,
    /// The configured hub tried first: the one that answered last.
    first: std::sync::atomic::AtomicUsize,
    plugin_type: PluginType,
    connector: Connector,
    // Stage changes happen only while this lock is held, so a send that
    // checks the stage under the lock can't write to a newer connection
    // before its `Initialize`.
    conn: Mutex<Option<Conn>>,
    dirty: Arc<Notify>,
    stage: watch::Sender<Stage>,
    /// Credit for sending events, handed out in order (see `credits`).
    credits: Credits,
    next_id: AtomicU64,
    next_nonce: AtomicU64,
    /// The plugin's live feed, if it offers the capability.
    live_feed: OnceLock<LiveFeedPublisher>,
    /// The connection the live feed may use now.
    live_conn: watch::Sender<Option<u64>>,
    /// The plugin's event log, if it offers the capability.
    event_log: OnceLock<EventLog>,
    /// The plugin's reservations, if it offers the capability.
    reservations: OnceLock<Reservations>,
    /// The plugin's state, if it offers the capability.
    state: OnceLock<State>,
    /// The plugin's slots, if it offers the capability.
    slots: OnceLock<Slots>,
    /// The plugin's blobs (always offered).
    blobs: OnceLock<Blobs>,
    /// The plugin's spans (always offered).
    tracing: Arc<Tracing>,
    fence: OnceLock<crate::plugin::fence::Fence>,
    /// The plugin offered REDIRECT in its `Initialize`.
    follows_redirects: AtomicBool,
    /// The hubs a redirect named, still to try.
    redirect: parking_lot::Mutex<Redirected>,
    /// Redirects followed since the last acceptance.
    redirects: AtomicU32,
    /// Too many redirects: wait a backoff delay before the next connection.
    pause: AtomicBool,
}

/// How to open the byte stream to the hub.
#[derive(Clone)]
pub(crate) enum Connector {
    Plain,
    #[cfg(feature = "tls")]
    Tls(Arc<crate::plugin::tls::ClientTls>),
}

impl HubClient {
    pub(crate) fn new(
        hubs: Vec<(String, u16)>,
        plugin_type: PluginType,
        connector: Connector,
    ) -> Arc<Self> {
        assert!(!hubs.is_empty(), "at least one hub");
        Arc::new(Self {
            hubs,
            first: std::sync::atomic::AtomicUsize::new(0),
            plugin_type,
            connector,
            conn: Mutex::new(None),
            dirty: Arc::default(),
            stage: watch::Sender::new(Stage::Down),
            credits: Credits::default(),
            next_id: AtomicU64::new(1),
            next_nonce: AtomicU64::new(1),
            live_feed: OnceLock::new(),
            live_conn: watch::Sender::new(None),
            event_log: OnceLock::new(),
            reservations: OnceLock::new(),
            state: OnceLock::new(),
            slots: OnceLock::new(),
            blobs: OnceLock::new(),
            tracing: Arc::default(),
            fence: OnceLock::new(),
            follows_redirects: AtomicBool::new(false),
            redirect: parking_lot::Mutex::new(Redirected::default()),
            redirects: AtomicU32::new(0),
            pause: AtomicBool::new(false),
        })
    }

    /// The configured hubs, for messages.
    pub(crate) fn addr(&self) -> String {
        self.hubs
            .iter()
            .map(|(host, port)| show(host, *port))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Whether the plugin follows redirects (it offered REDIRECT).
    pub(crate) fn set_follows_redirects(&self, follows: bool) {
        self.follows_redirects.store(follows, Ordering::Relaxed);
    }

    /// A redirect to follow from the next connection on: `false` (and none
    /// kept) past [`MAX_REDIRECTS`] in a row, when the next connection waits
    /// a backoff delay instead and goes to the configured hub.
    fn redirect_to(&self, hubs: Vec<(String, u16)>) -> bool {
        let mut redirect = self.redirect.lock();
        *redirect = Redirected::default();
        if self.redirects.fetch_add(1, Ordering::Relaxed) >= MAX_REDIRECTS {
            self.redirects.store(0, Ordering::Relaxed);
            self.pause.store(true, Ordering::Relaxed);
            return false;
        }
        redirect.hubs = hubs.into();
        true
    }

    /// Whether the current connection went to a hub a redirect named.
    fn is_redirected(&self) -> bool {
        self.redirect.lock().current.is_some()
    }

    /// Forgets the redirect: connections go to the configured hub again.
    fn end_redirect(&self) {
        *self.redirect.lock() = Redirected::default();
    }

    /// Whether to wait a backoff delay before the next connection (after
    /// too many redirects); clears the flag.
    pub(crate) fn take_pause(&self) -> bool {
        self.pause.swap(false, Ordering::Relaxed)
    }

    pub(crate) fn stage(&self) -> Stage {
        *self.stage.borrow()
    }

    /// Opens a new connection (replacing any old one). Its stage is `Down`
    /// until [`HubClient::send_initialize`] succeeds.
    pub(crate) async fn connect(&self) -> io::Result<(u64, BoxedReader)> {
        // The hubs a redirect named, in turn; the last connection's hub (if
        // it was one of them) after the others.
        loop {
            let next = {
                let mut redirect = self.redirect.lock();
                if let Some(last) = redirect.current.take() {
                    redirect.hubs.push_back(last);
                }
                redirect.hubs.pop_front()
            };
            let Some((host, port)) = next else { break };
            match self.open(&host, port).await {
                Ok(opened) => {
                    self.redirect.lock().current = Some((host, port));
                    return Ok(opened);
                }
                Err(err) => log::warn!(
                    "Can't connect to the hub at {} this plugin was redirected to: {err}",
                    show(&host, port)
                ),
            }
        }
        // The configured hubs, from the one that answered last, each once.
        let first = self.first.load(Ordering::Relaxed);
        let mut last_error = None;
        for i in (0..self.hubs.len()).map(|k| (first + k) % self.hubs.len()) {
            let (host, port) = &self.hubs[i];
            match self.open(host, *port).await {
                Ok(opened) => {
                    self.first.store(i, Ordering::Relaxed);
                    return Ok(opened);
                }
                Err(err) => {
                    if self.hubs.len() > 1 {
                        log::warn!("Can't connect to the hub at {}: {err}", show(host, *port));
                    }
                    last_error = Some(err);
                }
            }
        }
        Err(last_error.expect("at least one hub"))
    }

    /// Opens a connection to the hub at `to`.
    async fn open(&self, host: &str, port: u16) -> io::Result<(u64, BoxedReader)> {
        let stream = TcpStream::connect((host, port)).await?;
        stream.set_nodelay(true)?;
        let (reader, writer): (BoxedReader, BoxedWriter) = match &self.connector {
            Connector::Plain => {
                let (r, w) = stream.into_split();
                (buffered(r), Box::new(w))
            }
            #[cfg(feature = "tls")]
            Connector::Tls(tls) => {
                let stream = tls.connect(stream, Some(host)).await?;
                let (r, w) = tokio::io::split(stream);
                (buffered(r), Box::new(w))
            }
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut conn = self.conn.lock().await;
        if let Some(old) = conn.take() {
            fail_confirms(old.confirms);
        }
        self.live_feed_ended();
        *conn = Some(Conn {
            id,
            writer,
            unwritten: BytesMut::new(),
            write_time: None,
            dirty: self.dirty.clone(),
            seqs: SeqCounter::new(),
            acks: false,
            live_feed: false,
            event_log: false,
            reservations: false,
            state: false,
            slots: false,
            blobs: false,
            tracing: false,
            max_event_bytes: 0,
            blob_fallback: false,
            confirms: HashMap::new(),
        });
        self.stage.send_replace(Stage::Down);
        self.credits.reset(id, false, false);
        Ok((id, reader))
    }

    /// Sends `Initialize` as the first frame of the current connection.
    pub(crate) async fn send_initialize<M: WireMessage>(&self, msg: &M) -> io::Result<()> {
        let mut guard = self.conn.lock().await;
        let conn = guard.as_mut().ok_or_else(not_connected)?;
        match conn.write(&encode_message(msg)).await {
            Ok(()) => {
                self.stage.send_replace(Stage::Initializing);
                Ok(())
            }
            Err(err) => {
                self.drop_conn(&mut guard);
                Err(err)
            }
        }
    }

    /// Sends a system message if the connection has reached `min`. A failed
    /// write drops the connection.
    pub(crate) async fn send<M: WireMessage>(&self, msg: &M, min: Stage) -> io::Result<()> {
        self.send_frame(&encode_message(msg), min, None).await
    }

    async fn send_frame(&self, frame: &[u8], min: Stage, conn_id: Option<u64>) -> io::Result<()> {
        self.send_frame_if(frame, min, conn_id, |_| true).await
    }

    /// Sends `frame` if `wanted` says so for the current connection (e.g.
    /// acks only where the hub enabled them); otherwise does nothing.
    async fn send_frame_if(
        &self,
        frame: &[u8],
        min: Stage,
        conn_id: Option<u64>,
        wanted: impl Fn(&Conn) -> bool,
    ) -> io::Result<()> {
        let mut guard = self.conn.lock().await;
        if self.stage() < min {
            return Err(not_connected());
        }
        let conn = guard.as_mut().ok_or_else(not_connected)?;
        if conn_id.is_some_and(|id| id != conn.id) {
            return Err(not_connected());
        }
        let result = if wanted(conn) {
            conn.write(frame).await
        } else {
            conn.write_out().await
        };
        if result.is_err() {
            self.drop_conn(&mut guard);
        }
        result
    }

    /// Accepted by the hub, on the current connection.
    pub(crate) fn is_connected(&self) -> bool {
        self.stage() >= Stage::Ready
    }

    /// Whether an event could go out now, without waiting for credit (a
    /// synchronous probe, e.g. for a readiness endpoint). While the
    /// connection is busy (another task holds it), it answers yes.
    pub(crate) fn is_ready(&self) -> bool {
        if !self.is_connected() {
            return false;
        }
        match self.conn.try_lock() {
            Ok(guard) => guard
                .as_ref()
                .is_some_and(|c| self.credits.would_send(c.id)),
            Err(_) => true,
        }
    }

    /// Waits until an event could be sent without waiting for credit: the
    /// connection is ready and has credit (or the hub didn't enable
    /// `CREDITS`), and nobody is ahead in the queue. Sends nothing, so it's
    /// cancel-safe. Fails while not connected, like [`HubClient::send_event`].
    pub(crate) async fn ready(&self) -> io::Result<()> {
        // Credit taken and given straight back: to the next in line, if any.
        drop(self.acquire(0).await?);
        Ok(())
    }

    /// The current connection's id, if it's ready for events.
    async fn ready_conn(&self) -> io::Result<u64> {
        let guard = self.conn.lock().await;
        if self.stage() < Stage::Ready {
            return Err(not_connected());
        }
        guard.as_ref().map(|c| c.id).ok_or_else(not_connected)
    }

    /// Credit to send one event of `size` body bytes on the current
    /// connection: at once, or in turn (longest-waiting first).
    async fn acquire(&self, size: u64) -> io::Result<Grant> {
        loop {
            let conn = self.ready_conn().await?;
            match self.credits.try_acquire(conn, size) {
                Acquire::Granted(grant) => return Ok(grant),
                Acquire::Wait(rx) => {
                    // The hub may be waiting for what's held back here.
                    self.write_out().await;
                    let mut stage = self.stage.subscribe();
                    tokio::select! {
                        grant = rx => match grant {
                            Ok(grant) => return Ok(grant),
                            // The connection changed: look again.
                            Err(_) => continue,
                        },
                        _ = stage.wait_for(|s| *s < Stage::Ready) => return Err(not_connected()),
                    }
                }
            }
        }
    }

    /// Writes what the last sends left, whenever told to: other tasks have
    /// had their turn by then, so what they sent goes along.
    pub(crate) async fn write_rest(self: Arc<Self>) {
        loop {
            self.dirty.notified().await;
            self.write_out().await;
        }
    }

    pub(crate) async fn write_out(&self) {
        let mut guard = self.conn.lock().await;
        if let Some(conn) = guard.as_mut()
            && conn.write_out().await.is_err()
        {
            self.drop_conn(&mut guard);
        }
    }

    /// [`Self::send_event`] of an input's output: it's written with the
    /// answer that follows ([`Self::ack`]).
    pub(crate) async fn send_output(
        &self,
        payload: PluginPayload,
        input: InputRef,
    ) -> io::Result<()> {
        self.send_event_in(payload, Some(input), None, &Origin::default(), false, true)
            .await
            .map(|_| ())
    }

    /// Sends a data event: waits for credit if the hub uses credits (in
    /// turn, longest-waiting first), and returns its seq. With `confirm`,
    /// also returns a receiver for the hub's ACK / NACK (resolved at once if
    /// the hub doesn't use acks).
    pub(crate) async fn send_event(
        &self,
        payload: PluginPayload,
        input: Option<InputRef>,
        confirm: bool,
    ) -> io::Result<(u64, Option<oneshot::Receiver<Confirmation>>)> {
        self.send_event_as(payload, input, None, &Origin::default(), confirm)
            .await
    }

    /// [`Self::send_event`] naming the output's slot (`SLOTS`; left out on a
    /// connection without the capability) and where a new trace comes from
    /// (both left out on outputs linked to an input).
    pub(crate) async fn send_event_as(
        &self,
        payload: PluginPayload,
        input: Option<InputRef>,
        slot: Option<u32>,
        origin: &Origin,
        confirm: bool,
    ) -> io::Result<(u64, Option<oneshot::Receiver<Confirmation>>)> {
        self.send_event_in(payload, input, slot, origin, confirm, false)
            .await
    }

    async fn send_event_in(
        &self,
        payload: PluginPayload,
        input: Option<InputRef>,
        slot: Option<u32>,
        origin: &Origin,
        confirm: bool,
        more: bool,
    ) -> io::Result<(u64, Option<oneshot::Receiver<Confirmation>>)> {
        let body = Event {
            payload: Some(payload),
        }
        .encode_to_vec();
        // Over the hub's limit, where it allows blobs: the event goes as one.
        let (body, blob) = match self.blob_limit().await {
            Some(limit) if body.len() as u64 > limit => {
                let blobs = self.blobs.get().ok_or_else(not_connected)?;
                let blob = blobs
                    .create(&body, crate::plugin::blob::EVENT_TYPE)
                    .await
                    .map_err(|e| match e {
                        crate::plugin::blob::BlobError::Interrupted
                        | crate::plugin::blob::BlobError::NotOffered => not_connected(),
                        other => io::Error::other(format!(
                            "an event of {} bytes couldn't go as a blob: {other}",
                            body.len()
                        )),
                    })?;
                (blob.encode_to_vec(), true)
            }
            _ => (body, false),
        };
        loop {
            let grant = self.acquire(body.len() as u64).await?;
            let mut guard = self.conn.lock().await;
            if self.stage() < Stage::Ready {
                return Err(not_connected());
            }
            let conn = guard.as_mut().ok_or_else(not_connected)?;
            if conn.id != grant.conn {
                // Credit of an earlier connection: ask again.
                continue;
            }
            let Some(seq) = conn.seqs.peek() else {
                // Used every seq this connection has: reconnect
                // (numbering starts at 1 again), as on a write error.
                log::warn!("Used up the event seqs of this connection; reconnecting");
                self.drop_conn(&mut guard);
                return Err(not_connected());
            };
            // seq numbers are per connection: an input from an
            // earlier connection can't be referred to any more.
            let input_seq = input.filter(|i| i.conn_id == conn.id).map_or(0, |i| i.seq);
            let header = FrameHeader {
                code: MsgCode::Event as i32,
                seq,
                input_seq,
                slot: slot.filter(|_| conn.slots && input_seq == 0),
                blob,
                traceparent: if input_seq == 0 {
                    origin.traceparent.to_string()
                } else {
                    String::new()
                },
                span: origin
                    .span
                    .clone()
                    .filter(|_| conn.tracing && input_seq == 0),
                ..Default::default()
            };
            let frame = encode_frame(&header, &body);
            let result = if more {
                conn.hold(&frame).await
            } else {
                conn.write(&frame).await
            };
            if let Err(err) = result {
                self.drop_conn(&mut guard);
                return Err(err);
            }
            conn.seqs.advance();
            grant.spend();
            let receiver = confirm.then(|| {
                let (tx, rx) = oneshot::channel();
                if conn.acks {
                    conn.confirms.insert(seq, tx);
                } else {
                    let _ = tx.send(Ok(()));
                }
                rx
            });
            return Ok((seq, receiver));
        }
    }

    /// Acknowledges an event received from the hub, if the hub uses acks.
    /// The runners handle events in order, so the ack is cumulative.
    /// ACKs one event by its seq (not cumulatively: a sink may finish
    /// events out of order).
    pub(crate) async fn ack(&self, conn_id: u64, seq: u64) -> io::Result<()> {
        let frame = encode_message(&Ack {
            up_to: 0,
            seqs: vec![seq],
        });
        self.send_frame_if(&frame, Stage::Ready, Some(conn_id), |c| c.acks)
            .await
    }

    pub(crate) async fn nack(
        &self,
        conn_id: u64,
        seq: u64,
        reason: String,
        retry: bool,
    ) -> io::Result<()> {
        let frame = encode_message(&Nack { seq, reason, retry });
        self.send_frame_if(&frame, Stage::Ready, Some(conn_id), |c| c.acks)
            .await
    }

    /// Marks connection `id` as accepted by the hub, with what it negotiated.
    pub(crate) async fn set_ready(&self, id: u64, response: &InitializeResponse) {
        let mut guard = self.conn.lock().await;
        if let Some(conn) = guard.as_mut().filter(|c| c.id == id)
            && self.stage() == Stage::Initializing
        {
            let has = |cap: Capability| response.capabilities.contains(&(cap as i32));
            self.redirects.store(0, Ordering::Relaxed);
            self.credits
                .reset(id, has(Capability::Credits), has(Capability::CreditBytes));
            conn.acks = has(Capability::Acks);
            conn.live_feed = has(Capability::LiveFeed) && self.live_feed.get().is_some();
            self.stage.send_replace(Stage::Ready);
            if conn.live_feed {
                self.live_conn.send_replace(Some(id));
            }
            conn.reservations = has(Capability::Reservations) && self.reservations.get().is_some();
            conn.event_log = has(Capability::EventLog) && self.event_log.get().is_some();
            conn.state = has(Capability::State) && self.state.get().is_some();
            if let Some(state) = self.state.get() {
                state.accepted(conn.state);
            }
            if let Some(fence) = self.fence.get() {
                fence.accepted(response.fence);
            }
            conn.slots = has(Capability::Slots) && self.slots.get().is_some();
            conn.blobs = has(Capability::BlobRef) && self.blobs.get().is_some();
            conn.tracing = has(Capability::Tracing);
            self.tracing.accepted(conn.tracing);
            conn.max_event_bytes = response.max_event_bytes;
            conn.blob_fallback = conn.blobs && response.blob_fallback;
            if let Some(slots) = self.slots.get() {
                slots.connection_started(conn.slots);
            }
            if conn.event_log
                && let Some(log) = self.event_log.get()
            {
                log.connected(id);
            }
        }
    }

    /// Connects the plugin's live feed: its task sends on every connection
    /// where the hub enabled the capability.
    pub(crate) fn attach_live_feed(self: &Arc<Self>, publisher: LiveFeedPublisher) {
        if self.live_feed.set(publisher.clone()).is_ok() {
            tokio::spawn(crate::plugin::live::run(
                Arc::downgrade(self),
                self.live_conn.subscribe(),
                publisher,
            ));
        }
    }

    /// Connects the plugin's event log: the hub's queries are answered from it.
    pub(crate) fn attach_event_log(&self, log: EventLog) {
        let _ = self.event_log.set(log);
    }

    /// Connects the plugin's reservations: its requests go through this client.
    pub(crate) fn attach_reservations(self: &Arc<Self>, reservations: Reservations) {
        reservations.attach(self);
        let _ = self.reservations.set(reservations);
    }

    /// Connects the plugin's fence: it follows each accepted connection's epoch.
    pub(crate) fn attach_fence(&self, fence: crate::plugin::fence::Fence) {
        let _ = self.fence.set(fence);
    }

    /// Connects the plugin's blobs: its requests go through this client.
    pub(crate) fn attach_blobs(self: &Arc<Self>, blobs: Blobs) {
        blobs.attach(self);
        let _ = self.blobs.set(blobs);
    }

    /// The size over which an event goes as a blob on the current
    /// connection: its limit, where the hub allows the fallback.
    async fn blob_limit(&self) -> Option<u64> {
        let guard = self.conn.lock().await;
        guard
            .as_ref()
            .filter(|c| c.blob_fallback && c.max_event_bytes > 0)
            .map(|c| c.max_event_bytes)
    }

    /// Sends a blob request on the current connection once it's ready.
    pub(crate) async fn send_blob<M: WireMessage>(
        &self,
        msg: &M,
    ) -> Result<(), crate::plugin::blob::BlobError> {
        use crate::plugin::blob::BlobError;
        let mut guard = self.conn.lock().await;
        if self.stage() < Stage::Ready {
            return Err(BlobError::Interrupted);
        }
        let conn = guard.as_mut().ok_or(BlobError::Interrupted)?;
        if !conn.blobs {
            return Err(BlobError::NotOffered);
        }
        if conn.write(&encode_message(msg)).await.is_err() {
            self.drop_conn(&mut guard);
            return Err(BlobError::Interrupted);
        }
        Ok(())
    }

    /// An event the hub sent as a blob, read into its payload (the runners
    /// call it before the plugin sees the event). `Err`: why, and whether
    /// it may work if sent again.
    pub(crate) async fn resolve(&self, event: &mut InboundEvent) -> Result<(), (String, bool)> {
        let Some(blob) = event.blob.take() else {
            return Ok(());
        };
        let blobs = self
            .blobs
            .get()
            .ok_or_else(|| ("no blobs".to_string(), true))?;
        let body = blobs.read(&blob).await.map_err(|e| {
            (
                format!("couldn't read the event's blob {}: {e}", blob.id),
                e.retryable(),
            )
        })?;
        let decoded = Event::decode(body.as_slice()).map_err(|e| {
            (
                format!("the event's blob {} doesn't decode: {e}", blob.id),
                false,
            )
        })?;
        event.payload = decoded.payload.unwrap_or_default();
        Ok(())
    }

    /// The hub's answers to blob requests. `Err`: they weren't negotiated.
    async fn blob_answer(&self, id: u64, frame: &Frame) -> Result<(), String> {
        let enabled = {
            let guard = self.conn.lock().await;
            match guard.as_ref().filter(|c| c.id == id) {
                Some(conn) => conn.blobs,
                None => return Ok(()),
            }
        };
        let code = frame.code();
        if !enabled {
            return Err(format!(
                "protocol violation by the hub: {code:?} without BLOB_REF"
            ));
        }
        let Some(blobs) = self.blobs.get() else {
            return Ok(());
        };
        match code {
            MsgCode::BlobCreated => blobs.created(decode(frame)?),
            MsgCode::BlobWritten => blobs.written(decode(frame)?),
            _ => blobs.data(decode(frame)?),
        }
        Ok(())
    }

    /// The plugin's spans.
    pub(crate) fn tracing(&self) -> &Arc<Tracing> {
        &self.tracing
    }

    /// Sends spans on the current connection, if the hub takes them there.
    pub(crate) async fn send_spans(&self, frame: &[u8]) -> io::Result<()> {
        self.send_frame_if(frame, Stage::Ready, None, |c| c.tracing)
            .await
    }

    /// Connects the plugin's slots: the hub's claims and releases update it.
    pub(crate) fn attach_slots(&self, slots: Slots) {
        let _ = self.slots.set(slots);
    }

    /// The plugin's slots for a slot message on connection `id`: `Err` when
    /// the hub didn't negotiate `SLOTS` there.
    async fn slots_for(&self, id: u64, what: &str) -> Result<Option<Slots>, String> {
        let guard = self.conn.lock().await;
        let Some(conn) = guard.as_ref().filter(|c| c.id == id) else {
            return Ok(None);
        };
        if !conn.slots {
            return Err(format!(
                "protocol violation by the hub: {what} without SLOTS"
            ));
        }
        Ok(self.slots.get().cloned())
    }

    /// Answers a `SlotRelease` on connection `id`, if it's still current
    /// (a new connection's claims say what's held anyway).
    pub(crate) async fn send_slot_released(&self, id: u64, request_id: u64) -> io::Result<()> {
        let frame = encode_message(&crate::schema::protocol::SlotReleased { request_id });
        self.send_frame_if(&frame, Stage::Ready, Some(id), |c| c.slots)
            .await
    }

    /// Connects the plugin's state: its requests go through this client.
    pub(crate) fn attach_state(self: &Arc<Self>, state: State) {
        state.attach(self);
        let _ = self.state.set(state);
    }

    /// Sends a state request on the current connection once it's ready.
    /// `Ok(false)`: the hub didn't enable `STATE` on it.
    pub(crate) async fn send_state<M: WireMessage>(&self, msg: &M) -> io::Result<bool> {
        let mut guard = self.conn.lock().await;
        if self.stage() < Stage::Ready {
            return Err(not_connected());
        }
        let conn = guard.as_mut().ok_or_else(not_connected)?;
        if !conn.state {
            return Ok(false);
        }
        let result = conn.write(&encode_message(msg)).await;
        if result.is_err() {
            self.drop_conn(&mut guard);
        }
        result.map(|()| true)
    }

    /// The hub's answer to a state request. `Err`: it wasn't negotiated.
    async fn state_result(
        &self,
        id: u64,
        result: crate::schema::protocol::StateResult,
    ) -> Result<(), String> {
        let guard = self.conn.lock().await;
        let Some(conn) = guard.as_ref().filter(|c| c.id == id) else {
            return Ok(());
        };
        if !conn.state {
            return Err("protocol violation by the hub: StateResult without STATE".into());
        }
        if let Some(state) = self.state.get() {
            state.answered(result);
        }
        Ok(())
    }

    /// Sends a reservation request on the current connection once it's
    /// ready. `Ok(false)`: the hub didn't enable `RESERVATIONS` on it.
    pub(crate) async fn send_reservation<M: WireMessage>(&self, msg: &M) -> io::Result<bool> {
        let mut guard = self.conn.lock().await;
        if self.stage() < Stage::Ready {
            return Err(not_connected());
        }
        let conn = guard.as_mut().ok_or_else(not_connected)?;
        if !conn.reservations {
            return Ok(false);
        }
        let result = conn.write(&encode_message(msg)).await;
        if result.is_err() {
            self.drop_conn(&mut guard);
        }
        result.map(|()| true)
    }

    /// The hub's answer to a reservation. `Err`: it wasn't negotiated.
    async fn reserve_result(
        &self,
        id: u64,
        result: crate::schema::protocol::ReserveResult,
    ) -> Result<(), String> {
        let guard = self.conn.lock().await;
        let Some(conn) = guard.as_ref().filter(|c| c.id == id) else {
            return Ok(());
        };
        if !conn.reservations {
            return Err("protocol violation by the hub: ReserveResult without RESERVATIONS".into());
        }
        if let Some(reservations) = self.reservations.get() {
            reservations.answered(result);
        }
        Ok(())
    }

    /// Sends an event log result on connection `id`, if it's still current.
    pub(crate) async fn send_event_log(&self, id: u64, frame: &[u8]) -> io::Result<()> {
        self.send_frame_if(frame, Stage::Ready, Some(id), |c| c.event_log)
            .await
    }

    /// The event log, if connection `id` negotiated it. `Err`: it didn't.
    async fn event_log_for(&self, id: u64, what: &str) -> Result<Option<EventLog>, String> {
        let guard = self.conn.lock().await;
        let Some(conn) = guard.as_ref().filter(|c| c.id == id) else {
            return Ok(None);
        };
        if !conn.event_log {
            return Err(format!(
                "protocol violation by the hub: {what} without EVENT_LOG"
            ));
        }
        Ok(self.event_log.get().cloned())
    }

    /// Sends a live feed frame on connection `id`, if it's still current.
    pub(crate) async fn send_live_feed(&self, id: u64, frame: &[u8]) -> io::Result<()> {
        self.send_frame_if(frame, Stage::Ready, Some(id), |c| c.live_feed)
            .await
    }

    /// The hub's list of watched channels. `Err`: it wasn't negotiated.
    async fn live_feed_control(&self, id: u64, control: LiveFeedControl) -> Result<(), String> {
        let guard = self.conn.lock().await;
        let Some(conn) = guard.as_ref().filter(|c| c.id == id) else {
            return Ok(());
        };
        if !conn.live_feed {
            return Err("protocol violation by the hub: LiveFeedControl without LIVE_FEED".into());
        }
        if let Some(publisher) = self.live_feed.get() {
            publisher.set_watched(control.channels.into_iter().collect());
        }
        Ok(())
    }

    /// The connection is gone: nothing is being watched any more.
    fn live_feed_ended(&self) {
        self.live_conn
            .send_if_modified(|conn| conn.take().is_some());
        if let Some(publisher) = self.live_feed.get() {
            publisher.set_watched(Default::default());
        }
        if let Some(log) = self.event_log.get() {
            log.ended();
        }
        if let Some(reservations) = self.reservations.get() {
            reservations.connection_ended();
        }
        if let Some(state) = self.state.get() {
            state.connection_ended();
        }
        if let Some(blobs) = self.blobs.get() {
            blobs.connection_ended();
        }
    }

    async fn add_credit(&self, id: u64, events: u32, bytes: u64) {
        self.credits.add(id, events, bytes);
    }

    /// The hub's ACK / NACK of emitted events.
    async fn confirm(&self, id: u64, acked: impl Fn(u64) -> bool, nack: Option<&Nack>) {
        let mut guard = self.conn.lock().await;
        let Some(conn) = guard.as_mut().filter(|c| c.id == id) else {
            return;
        };
        let done: Vec<u64> = conn
            .confirms
            .keys()
            .copied()
            .filter(|s| acked(*s))
            .collect();
        for seq in done {
            if let Some(tx) = conn.confirms.remove(&seq) {
                let _ = tx.send(Ok(()));
            }
        }
        if let Some(nack) = nack
            && let Some(tx) = conn.confirms.remove(&nack.seq)
        {
            let _ = tx.send(Err(crate::plugin::core::Unconfirmed::Refused {
                reason: nack.reason.clone(),
                retry: nack.retry,
            }));
        }
    }

    /// Drops connection `id` (or whatever connection is open, for `None`).
    pub(crate) async fn disconnect(&self, id: Option<u64>) {
        let mut guard = self.conn.lock().await;
        if guard
            .as_ref()
            .is_some_and(|c| id.is_none_or(|id| c.id == id))
        {
            // The last messages (an `Exit`) still go out.
            if let Some(conn) = guard.as_mut() {
                let _ = tokio::time::timeout(LAST_WRITE, conn.write_out()).await;
            }
            self.drop_conn(&mut guard);
        }
    }

    fn drop_conn(&self, guard: &mut Option<Conn>) {
        if let Some(conn) = guard.take() {
            fail_confirms(conn.confirms);
        }
        self.live_feed_ended();
        self.stage.send_replace(Stage::Down);
        self.credits.reset(0, false, false);
    }

    /// Waits until the stage is at least `min`.
    pub(crate) async fn wait_for(&self, min: Stage) {
        let mut rx = self.stage.subscribe();
        let _ = rx.wait_for(|stage| *stage >= min).await;
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Stage> {
        self.stage.subscribe()
    }

    /// Sends a `PING` (e.g. to test the connection).
    #[allow(dead_code)]
    pub(crate) async fn ping(&self) -> io::Result<()> {
        let nonce = self.next_nonce.fetch_add(1, Ordering::Relaxed);
        self.send(&Ping { nonce }, Stage::Ready).await
    }
}

/// `reader`, read in larger steps than a frame's parts ([`READ_BUFFER`]).
fn buffered(reader: impl AsyncRead + Send + Unpin + 'static) -> BoxedReader {
    Box::new(tokio::io::BufReader::with_capacity(READ_BUFFER, reader))
}

fn fail_confirms(confirms: HashMap<u64, oneshot::Sender<Confirmation>>) {
    for (_, tx) in confirms {
        let _ = tx.send(Err(crate::plugin::core::Unconfirmed::Lost));
    }
}

fn not_connected() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "not connected to the hub")
}

/// One connection's receiving side. Frames are read on their own task, so
/// waiting for the next one is cancel-safe (a half-read frame is never lost).
/// Dropping the session stops the reader.
pub(crate) struct Session {
    pub(crate) id: u64,
    rx: mpsc::Receiver<Incoming>,
    stage: watch::Receiver<Stage>,
    reader: JoinHandle<()>,
    pub(crate) accepted: bool,
}

impl Session {
    pub(crate) fn new(client: &Arc<HubClient>, id: u64, reader: BoxedReader) -> Self {
        let (tx, rx) = mpsc::channel(16);
        Self {
            id,
            rx,
            stage: client.subscribe(),
            reader: tokio::spawn(read_messages(client.clone(), id, reader, tx)),
            accepted: false,
        }
    }

    /// The next message from the hub, or `None` once the connection is gone
    /// (closed by the hub, a read error, a protocol violation, a silent hub,
    /// or a failed write on our side).
    pub(crate) async fn next(&mut self) -> Option<Incoming> {
        tokio::select! {
            msg = self.rx.recv() => msg,
            _ = self.stage.wait_for(|stage| *stage == Stage::Down) => None,
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// What the hub may send to this plugin type (after the handshake).
fn allowed(plugin_type: PluginType, code: MsgCode) -> bool {
    match code {
        MsgCode::InitializeResponse | MsgCode::Shutdown | MsgCode::Ping | MsgCode::Pong => true,
        MsgCode::Event => plugin_type != PluginType::Source,
        MsgCode::Credit | MsgCode::Ack | MsgCode::Nack => plugin_type != PluginType::Sink,
        MsgCode::LiveFeedControl
        | MsgCode::EventLogQuery
        | MsgCode::EventLogCancel
        | MsgCode::ReserveResult
        | MsgCode::StateResult
        | MsgCode::SlotClaim
        | MsgCode::SlotRelease
        | MsgCode::BlobCreated
        | MsgCode::BlobWritten
        | MsgCode::BlobData
        | MsgCode::TraceControl => true,
        _ => false,
    }
}

async fn read_messages(
    client: Arc<HubClient>,
    conn_id: u64,
    mut reader: BoxedReader,
    tx: mpsc::Sender<Incoming>,
) {
    let end = read_loop(&client, conn_id, &mut reader, &tx).await;
    match end {
        Ok(()) => log::warn!("The hub closed the connection"),
        Err(reason) => log::error!("Connection to the hub: {reason}; closing it"),
    }
    client.disconnect(Some(conn_id)).await;
}

/// The hubs a redirect named (see the module docs).
#[derive(Default)]
struct Redirected {
    /// Still to try, in order.
    hubs: std::collections::VecDeque<(String, u16)>,
    /// The hub of the current connection, if a redirect named it.
    current: Option<(String, u16)>,
}

fn show(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// A redirect before acceptance: the connection ends (as a disconnect), and
/// the next ones go to the hubs it names.
fn follow(client: &HubClient, redirect: Redirect, reason: &str) -> Result<(), String> {
    let mut hubs = Vec::with_capacity(redirect.hubs.len());
    for hub in redirect.hubs {
        match u16::try_from(hub.port) {
            Ok(port) if port > 0 && !hub.host.is_empty() => hubs.push((hub.host, port)),
            _ => {
                client.end_redirect();
                return Err(format!(
                    "protocol violation by the hub: a redirect to {:?} port {}",
                    hub.host, hub.port
                ));
            }
        }
    }
    if hubs.is_empty() {
        client.end_redirect();
        return Err("protocol violation by the hub: a redirect to no hub".into());
    }
    let shown = hubs
        .iter()
        .map(|(host, port)| show(host, *port))
        .collect::<Vec<_>>()
        .join(", ");
    if client.redirect_to(hubs) {
        log::info!("The hub redirects this plugin to {shown}: {reason}");
        Ok(())
    } else {
        Err(format!(
            "{MAX_REDIRECTS} redirects in a row without being accepted (the last to {shown}); \
             trying the configured hub again after a delay"
        ))
    }
}

async fn read_loop(
    client: &Arc<HubClient>,
    conn_id: u64,
    reader: &mut BoxedReader,
    tx: &mpsc::Sender<Incoming>,
) -> Result<(), String> {
    let mut heartbeat: Option<Duration> = None;
    let mut seqs = SeqCounter::new();
    let mut accepted = false;
    loop {
        // Only time spent waiting to read counts as silence; time spent
        // waiting for the runner (backpressure) doesn't.
        let read = match heartbeat {
            Some(interval) => {
                let limit = interval * MISSED_HEARTBEATS;
                match tokio::time::timeout(limit, read_frame(reader)).await {
                    Ok(read) => read,
                    Err(_) => {
                        return Err(format!("nothing from the hub for {} ms", limit.as_millis()));
                    }
                }
            }
            None => read_frame(reader).await,
        };
        let frame = match read {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(()),
            Err(err) => return Err(format!("read error: {err}")),
        };
        let code = frame.code();
        if !allowed(client.plugin_type, code) {
            return Err(format!(
                "protocol violation by the hub: unexpected {code:?}"
            ));
        }
        if !accepted && !matches!(code, MsgCode::InitializeResponse | MsgCode::Shutdown) {
            return Err(format!(
                "protocol violation by the hub: {code:?} before InitializeResponse"
            ));
        }
        let incoming = match code {
            MsgCode::InitializeResponse => {
                let response: InitializeResponse = decode(&frame)?;
                accepted = true;
                heartbeat = (response.heartbeat_interval_ms > 0)
                    .then(|| Duration::from_millis(u64::from(response.heartbeat_interval_ms)));
                client.set_ready(conn_id, &response).await;
                Some(Incoming::Accepted(response))
            }
            MsgCode::Shutdown => {
                let shutdown: Shutdown = decode(&frame)?;
                if !accepted && client.follows_redirects.load(Ordering::Relaxed) {
                    if let Some(redirect) = shutdown.redirect {
                        return follow(client, redirect, &shutdown.reason);
                    }
                    // Refused by a hub a redirect named: the node may have
                    // moved on. Back to the configured hub, which decides.
                    if client.is_redirected() {
                        client.end_redirect();
                        return Err(format!(
                            "the hub this plugin was redirected to refused it ({}); \
                             back to the configured hub",
                            shutdown.reason
                        ));
                    }
                }
                Some(Incoming::Shutdown(shutdown))
            }
            MsgCode::Ping => {
                let ping: Ping = decode(&frame)?;
                let pong = encode_message(&Pong { nonce: ping.nonce });
                if client
                    .send_frame(&pong, Stage::Initializing, Some(conn_id))
                    .await
                    .is_err()
                {
                    return Err("couldn't answer a PING".into());
                }
                None
            }
            MsgCode::Pong => None,
            MsgCode::Credit => {
                let credit: Credit = decode(&frame)?;
                client
                    .add_credit(conn_id, credit.events, credit.bytes)
                    .await;
                None
            }
            MsgCode::Ack => {
                let ack: Ack = decode(&frame)?;
                client
                    .confirm(conn_id, |s| s <= ack.up_to || ack.seqs.contains(&s), None)
                    .await;
                None
            }
            MsgCode::Nack => {
                let nack: Nack = decode(&frame)?;
                client.confirm(conn_id, |_| false, Some(&nack)).await;
                None
            }
            MsgCode::LiveFeedControl => {
                client.live_feed_control(conn_id, decode(&frame)?).await?;
                None
            }
            MsgCode::EventLogQuery => {
                let query: EventLogQuery = decode(&frame)?;
                if let Some(log) = client.event_log_for(conn_id, "EventLogQuery").await? {
                    log.start(client.clone(), conn_id, query);
                }
                None
            }
            MsgCode::ReserveResult => {
                client.reserve_result(conn_id, decode(&frame)?).await?;
                None
            }
            MsgCode::StateResult => {
                client.state_result(conn_id, decode(&frame)?).await?;
                None
            }
            MsgCode::SlotClaim => {
                let claim: crate::schema::protocol::SlotClaim = decode(&frame)?;
                match client.slots_for(conn_id, "SlotClaim").await? {
                    Some(slots) => {
                        let claim = Claim::from_wire(&claim);
                        slots.claimed(&claim);
                        Some(Incoming::SlotClaim(claim))
                    }
                    None => None,
                }
            }
            MsgCode::SlotRelease => {
                let release: crate::schema::protocol::SlotRelease = decode(&frame)?;
                match client.slots_for(conn_id, "SlotRelease").await? {
                    Some(slots) => {
                        let ranges: Vec<SlotRange> = release
                            .ranges
                            .iter()
                            .filter_map(SlotRange::from_wire)
                            .collect();
                        // Out of what's held at once, so the plugin's other
                        // tasks stop using them; its hook runs in turn.
                        slots.released(&ranges);
                        Some(Incoming::SlotRelease {
                            conn_id,
                            request_id: release.request_id,
                            ranges,
                        })
                    }
                    None => None,
                }
            }
            MsgCode::BlobCreated | MsgCode::BlobWritten | MsgCode::BlobData => {
                client.blob_answer(conn_id, &frame).await?;
                None
            }
            MsgCode::TraceControl => {
                if !client.tracing.enabled() {
                    return Err(
                        "protocol violation by the hub: TraceControl without TRACING".into(),
                    );
                }
                client.tracing.set_control(decode(&frame)?);
                None
            }
            MsgCode::EventLogCancel => {
                let cancel: EventLogCancel = decode(&frame)?;
                if let Some(log) = client.event_log_for(conn_id, "EventLogCancel").await? {
                    log.cancel(conn_id, &cancel);
                }
                None
            }
            MsgCode::Event => {
                seqs.accept(frame.header.seq)
                    .map_err(|err| format!("protocol violation by the hub: {err}"))?;
                // A blob event: its reference; the runner reads it.
                let (payload, blob) = if frame.header.blob {
                    let blob = crate::schema::payload::BlobRef::decode(frame.body.clone())
                        .map_err(|e| {
                            format!(
                                "protocol violation by the hub: an undecodable blob reference: {e}"
                            )
                        })?;
                    (Default::default(), Some(Box::new(blob)))
                } else {
                    let event: Event = decode(&frame)?;
                    (event.payload.unwrap_or_default(), None)
                };
                Some(Incoming::Event(InboundEvent {
                    seq: frame.header.seq,
                    attempt: frame.header.attempt.max(1),
                    metadata: frame.header.metadata.clone(),
                    payload,
                    slot: frame.header.slot,
                    slot_epoch: frame.header.slot_epoch,
                    conn_id,
                    blob,
                    trace: TraceContext::from_wire(&client.tracing, frame.header.span.as_ref())
                        .map(Box::new),
                }))
            }
            _ => unreachable!("checked by allowed()"),
        };
        if let Some(incoming) = incoming
            && tx.send(incoming).await.is_err()
        {
            return Ok(()); // the session is gone
        }
    }
}

fn decode<M: WireMessage>(frame: &Frame) -> Result<M, String> {
    frame.decode::<M>().map_err(|err| match err {
        FrameError::Decode(e) => {
            format!(
                "protocol violation by the hub: undecodable {:?}: {e}",
                frame.code()
            )
        }
        other => other.to_string(),
    })
}

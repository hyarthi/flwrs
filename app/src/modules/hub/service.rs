//! The hub: the endpoint plugins connect to (protocol v2, `docs/protocol.md`).
//!
//! The director tells the hub which plugin instances (nodes) to expect with
//! [`Hub::expect`], and gets a [`NodeLink`] back: a stream of [`HubEvent`]s
//! from that node's plugin, and a way to send it messages. For each incoming
//! connection the hub runs the handshake (instance id, token, protocol
//! version, type, plugin version and payload schemas; capabilities), then one
//! reader and one writer task. The newest accepted connection for a node wins.
//!
//! On a running connection the hub enforces the protocol (allowed codes per
//! plugin type, sequence numbers, credit), answers and sends heartbeats,
//! remembers the metadata of events it sent to transforms (so their outputs
//! continue the right trace), and forwards data events and acknowledgements
//! to the director in the order they arrived.

use super::config::HubConfig;
use super::credit::{ByteBudget, ByteCredit, Credits};
use super::event_log::{EventLogInfo, EventLogs};
use super::link_stats::{HubConnections, LinkReport, LinkStats, Lost, Pings};
use super::live::{self, LiveFeeds};
use super::pending::{PendingLimits, PendingSlot};
use super::wire::{self, DataEvent, InitInfo, Negotiated};
use crate::modules::plugin::manifest::PluginType;
use crate::modules::rate_limit::RateLimit;
use crate::modules::reservations::{self, Reservations, Scope};
use crate::modules::telemetry::traces;
use flwrs_plugin::plugin::frame::{
    Frame, LimitedFrame, PROTOCOL_VERSION, READ_BUFFER, SeqCounter, WRITE_BATCH, WireMessage,
    encode_frame, encode_message, read_frame_limited,
};
use flwrs_plugin::schema::payload::{Field, SchemaDefinition, field_value::Value};
use flwrs_plugin::schema::protocol::{
    Ack, Credit, ErrorEvent, EventLogResult, EventMetadata, Exit, FrameHeader, Initialize,
    InitializeResponse, LiveFeed, LiveFeedControl, LogEvent, Nack, Ping, Pong, Release, Reserve,
    ReserveResult, Shutdown, Spans, TraceControl, capability::Enum as Capability,
    log_level::Enum as LogLevel, msg_code::Enum as MsgCode,
};
use flwrs_plugin::schema::rules;
use parking_lot::Mutex;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

/// Frames queued for one connection's writer.
const OUTBOUND_CAPACITY: usize = 64;
/// Events queued from one node's plugin to the director, beyond the credit
/// window. When full, the reader stops reading the socket: TCP backpressure
/// on plugins without credits.
const EVENTS_CAPACITY: usize = 64;
/// At most one WARN/ERROR per this interval for repeated handshake failures.
const REJECT_LOG_INTERVAL: Duration = Duration::from_secs(60);
/// A connection silent for this many heartbeat intervals is dead.
const MISSED_HEARTBEATS: u32 = 3;
/// Spans taken from one `SPANS` message; more are dropped.
const MAX_SPANS: usize = 512;
/// Inputs a transform's outputs can still refer to after they're acked.
const INPUT_MEMORY: usize = 1024;
/// At most one WARN per this interval about a node's dropped live feed frames.
const LIVE_DROP_LOG_INTERVAL: Duration = Duration::from_secs(60);

pub(crate) type BoxedReader = Box<dyn AsyncRead + Send + Unpin>;
pub(crate) type BoxedWriter = Box<dyn AsyncWrite + Send + Unpin>;

/// A plugin instance the hub should accept.
#[derive(Debug, Clone)]
pub(crate) struct ExpectedNode {
    pub scene_id: String,
    /// The node; unique.
    pub node_id: String,
    /// The id the plugin must send in `Initialize`: the node id for local
    /// plugins, the `remote_id` for remote ones. Not unique: several nodes
    /// (e.g. in two copies of an imported scene) may expect the same one, and
    /// the token decides which node a connection belongs to.
    pub instance_id: String,
    /// The installed plugin package.
    pub plugin_id: String,
    pub plugin_type: PluginType,
    pub plugin_version: String,
    /// From the manifest: what the plugin must declare.
    pub in_schema: Option<SchemaDefinition>,
    pub out_schema: Option<SchemaDefinition>,
    /// How the plugin proves it's this node.
    pub auth: NodeAuth,
    /// The node's own event size limit (`runtime.queue.max_event_bytes`); the
    /// hub applies the lower of this and its own.
    pub max_event_bytes: Option<usize>,
    /// Where the node runs, for the resources its plugin reserves.
    pub scope: Scope,
    /// The node's state on the server, when its plugin keeps it there
    /// (capability `STATE`).
    pub state: Option<Arc<crate::modules::plugin_state::NodeState>>,
    /// The node's own flow limits (its runtime settings, or its plugin's
    /// defaults); `None` in each: the hub's.
    pub flow: Flow,
    /// The slots of its scene this instance holds (capability `SLOTS`).
    pub slots: Option<super::slots::SceneSlots>,
    /// The key's paths when the plugin is to emit only its slots' share
    /// (sent in its slot claims; empty: it emits everything).
    pub filter_key: crate::modules::slots::Filter,
    /// A remote node that runs on other instances too (a cool scene's
    /// replicas, a partitioned scene's hosts): while a plugin is connected as
    /// it, another one is sent to an instance that has none
    /// (`Redirector::locate_replica`) instead of replacing it.
    pub replicated: bool,
    /// It handles only some of its scene's slots (or its own partitions) and
    /// must know which: it filters its input by them, or keeps state per
    /// slot. A plugin that doesn't offer `SLOTS` is refused.
    pub needs_slots: bool,
    /// Its scene's `defaults.blob_fallback` (else `[blobs] fallback`): an
    /// event over the size limit travels as a blob instead of being refused.
    pub blob_fallback: bool,
    /// The plugin runs on this machine (a local node): blobs may be handed
    /// to it as file paths.
    pub local: bool,
    /// Records the node's spans, its plugin's too (capability `TRACING`).
    pub tracer: Option<Arc<traces::NodeTracer>>,
}

/// A node's flow limits (`runtime.credit_window`, `credit_bytes`,
/// `max_unacked_bytes`). Changing them reconnects the plugin.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Flow {
    pub credit_window: Option<u32>,
    pub credit_bytes: Option<u64>,
    pub max_unacked_bytes: Option<u64>,
}

/// How a node's plugin authenticates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NodeAuth {
    /// The per-launch token (local) or the pre-shared token (remote). Never
    /// empty. With `require_tls`, only over the TLS listener.
    Token { token: String, require_tls: bool },
    /// A client certificate on the TLS listener: with the pinned SHA-256
    /// fingerprint (lower-case hex), or else chaining to `[hub.tls]
    /// client_ca` and naming the instance id (SAN or CN).
    Mtls { pin: Option<String> },
}

impl NodeAuth {
    /// A local node's: a token, over any listener (local plugins use loopback).
    pub(crate) fn local(token: String) -> Self {
        Self::Token {
            token,
            require_tls: false,
        }
    }
}

/// How a connection reached the hub.
#[derive(Debug, Clone, Default)]
pub(crate) struct Transport {
    /// Through the TLS listener.
    pub tls: bool,
    /// The client certificate it presented, if any.
    pub client_cert: Option<ClientCert>,
    /// Cluster mode: the instance that passed it through (proxied), which
    /// checked the two above; `None` when it came straight here.
    pub via: Option<String>,
}

/// Where a node runs that this hub doesn't expect (cluster mode: its
/// scene runs on another instance). Answers only once the plugin's
/// credentials match the node's ([`credentials_match_auth`]), so a
/// stranger learns nothing.
#[async_trait::async_trait]
pub(crate) trait Redirector: Send + Sync {
    /// Where the node of a plugin this hub doesn't expect runs.
    async fn locate(&self, init: &InitInfo, transport: &Transport) -> Located;

    /// Where to send a plugin for a replicated node (a cool scene's remote
    /// node) whose replica here has a plugin connected already: another
    /// instance running a replica of it with none. `Later` when there's
    /// none: the plugin comes back after its backoff.
    async fn locate_replica(
        &self,
        init: &InitInfo,
        transport: &Transport,
        scene_id: &str,
        node_id: &str,
    ) -> Located {
        let _ = (init, transport, scene_id, node_id);
        Located::Later("no other replica".into())
    }

    /// Passes the plugin's connection through to `to` (after [`locate`]
    /// answered [`Located::Proxy`]), until either side closes it.
    /// `initialize`: the plugin's `Initialize` (protobuf).
    async fn proxy(
        &self,
        to: Proxy,
        initialize: Vec<u8>,
        transport: Transport,
        peer: SocketAddr,
        reader: BoxedReader,
        writer: BoxedWriter,
    );
}

/// A [`Redirector`]'s answer.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    not(any(test, feature = "cluster")),
    allow(dead_code, reason = "made by cluster mode's redirector")
)]
pub(crate) enum Located {
    /// Not a node it knows, or not these credentials: refused as usual.
    Unknown,
    /// The node and its credentials are known, but there's nowhere to send
    /// it now (its scene starting here, placed nowhere, or on an instance
    /// that takes no redirects): the connection is closed without
    /// `Shutdown`, so the plugin comes back after its backoff rather than
    /// stopping. `why`: for the log.
    Later(String),
    /// Send it there.
    Redirect(Redirect),
    /// Pass its connection through to the instance that runs it (it can't
    /// be redirected there).
    Proxy(Proxy),
}

/// Where to pass a plugin's connection through to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Proxy {
    /// The instance that runs the node.
    pub instance_id: String,
    /// Its internal address (`[cluster.internal]`).
    pub address: (String, u16),
    pub reason: String,
}

/// Where to send a plugin: hubs in order of preference, with a reason for
/// the plugin's log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Redirect {
    pub hubs: Vec<(String, u16)>,
    pub reason: String,
}

/// What the hub knows about a client certificate.
#[derive(Debug, Clone)]
pub(crate) struct ClientCert {
    /// SHA-256 of the certificate (DER), lower-case hex.
    pub sha256: String,
    /// SAN DNS names and URIs, and the subject CN.
    pub names: Vec<String>,
    /// It chains to `[hub.tls] client_ca`.
    pub ca_verified: bool,
}

/// What the hub reports about a node's plugin.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum HubEvent {
    /// The plugin passed the handshake and got `InitializeResponse`.
    Connected {
        conn_id: u64,
        peer: SocketAddr,
        negotiated: Negotiated,
    },
    /// The plugin authenticated, but declared the wrong type, version or
    /// schemas. It got `Shutdown`. Retrying the same executable won't help.
    Rejected { reasons: Vec<String> },
    /// A data event from a source or transform. `event.metadata` is the
    /// metadata of the transform input it belongs to, if any.
    Event {
        conn_id: u64,
        seq: u64,
        event: DataEvent,
        size: usize,
        /// A transform output's input (`FrameHeader.input_seq`, a seq of
        /// this connection's deliveries), 0 for none.
        input_seq: u64,
    },
    /// A consumer acknowledged events the hub sent on `conn_id`.
    Acked {
        conn_id: u64,
        up_to: u64,
        seqs: Vec<u64>,
    },
    /// A consumer rejected an event the hub sent on `conn_id`.
    Nacked {
        conn_id: u64,
        seq: u64,
        reason: String,
        retry: bool,
    },
    /// The plugin reported an `ErrorEvent` (also logged by the hub).
    PluginError {
        message: String,
        details: Vec<Field>,
    },
    /// The plugin sent `Exit`.
    Exit { conn_id: u64, exit: Exit },
    /// The current connection was lost (closed by the plugin, an I/O error,
    /// silence or a protocol violation). Not sent when the hub closed it.
    Disconnected { conn_id: u64, reason: String },
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub(crate) enum HubError {
    #[error("the plugin isn't connected")]
    NotConnected,
    #[error("can't send this message: {0}")]
    Invalid(String),
}

/// How the hub finished with an event a producer sent.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Routed {
    /// In every target's queue, or legitimately not forwarded.
    Accepted,
    /// Not (fully) taken: dropped somewhere. `retry` = sending it again may
    /// succeed.
    Rejected { reason: String, retry: bool },
}

/// The hub. Cheap to clone.
#[derive(Clone)]
pub(crate) struct Hub {
    inner: Arc<Inner>,
}

struct Inner {
    config: HubConfig,
    local_addr: SocketAddr,
    listener: Mutex<Option<TcpListener>>,
    /// The TLS listener's address, if `[hub.tls]` is set.
    tls_addr: Option<SocketAddr>,
    #[cfg(feature = "remote")]
    tls: Mutex<Option<Arc<super::tls::TlsListener>>>,
    nodes: Mutex<HashMap<String, NodeEntry>>,
    /// The room for producers' byte grants.
    byte_budget: Arc<ByteBudget>,
    next_id: AtomicU64,
    /// Cancelled when the hub stops; every connection's token is a child.
    shutdown: CancellationToken,
    /// For handshake failures that aren't tied to an expected node.
    stranger_log: RateLimit,
    /// Connections still in their handshake.
    pending: Arc<PendingLimits>,
    /// Connections closed at once for the pending limits.
    refused_busy: AtomicU64,
    /// Handshakes that failed before reaching a node ([`stranger`]).
    failed_handshakes: AtomicU64,
    /// Live observation data, per node.
    live: LiveFeeds,
    /// Nodes' event logs.
    event_logs: EventLogs,
    /// What nodes hold (the director's declared reservations, the plugins'
    /// requests).
    reservations: Reservations,
    /// Where nodes it doesn't expect run (cluster mode).
    redirector: std::sync::OnceLock<Arc<dyn Redirector>>,
}

struct NodeEntry {
    link_id: u64,
    expected: Arc<ExpectedNode>,
    events: mpsc::Sender<HubEvent>,
    conn: Option<ConnHandle>,
    reject_log: RateLimit,
    /// Heartbeats and connections, across the node's connections.
    stats: Arc<LinkStats>,
}

#[derive(Clone)]
struct ConnHandle {
    id: u64,
    out: mpsc::Sender<Vec<u8>>,
    /// Cancelled when the hub closes the connection on purpose.
    close: CancellationToken,
    negotiated: Negotiated,
    shared: Arc<ConnShared>,
}

/// State of one connection shared by its reader and the senders.
struct ConnShared {
    plugin_type: PluginType,
    /// Next seq of an event the hub sends; held while the frame is queued, so
    /// frames go out in seq order.
    seqs: tokio::sync::Mutex<SeqCounter>,
    /// Transforms: metadata of the inputs the hub sent.
    memory: Option<Mutex<InputMemory>>,
    /// Producers with CREDITS.
    credit: Option<Credits>,
    /// The hub's pings waiting for their PONG.
    pings: Pings,
    /// With SLOTS: the slots claimed to the plugin.
    slots: Option<super::slots::ConnSlots>,
    /// The node's spans.
    tracer: Option<Arc<traces::NodeTracer>>,
}

/// Metadata of the inputs sent to a transform: every unacked one, plus the
/// most recent ones (an accumulator may emit for an input it acked earlier).
#[derive(Default)]
struct InputMemory {
    recent: VecDeque<(u64, EventMetadata)>,
    unacked: HashMap<u64, EventMetadata>,
}

impl InputMemory {
    fn insert(&mut self, seq: u64, metadata: EventMetadata, acks: bool) {
        if acks {
            self.unacked.insert(seq, metadata.clone());
        }
        if self.recent.len() == INPUT_MEMORY {
            self.recent.pop_front();
        }
        self.recent.push_back((seq, metadata));
    }

    fn get(&self, seq: u64) -> Option<EventMetadata> {
        if let Some(meta) = self.unacked.get(&seq) {
            return Some(meta.clone());
        }
        // seqs are increasing, so the ring is sorted.
        self.recent
            .binary_search_by_key(&seq, |(s, _)| *s)
            .ok()
            .map(|i| self.recent[i].1.clone())
    }

    fn acked(&mut self, up_to: u64, seqs: &[u64]) {
        self.unacked
            .retain(|seq, _| *seq > up_to && !seqs.contains(seq));
    }
}

impl Hub {
    /// Binds the listener. Call [`Hub::run`] to start accepting.
    pub(crate) async fn bind(config: HubConfig) -> std::io::Result<Self> {
        let listener = TcpListener::bind((config.host.as_str(), config.port)).await?;
        let local_addr = listener.local_addr()?;
        #[cfg(feature = "remote")]
        let tls = match &config.tls {
            Some(tls) => Some(Arc::new(super::tls::bind(tls).await?)),
            None => None,
        };
        #[cfg(feature = "remote")]
        let tls_addr = match &tls {
            Some(tls) => Some(tls.listener.local_addr()?),
            None => None,
        };
        #[cfg(not(feature = "remote"))]
        let tls_addr = {
            if config.tls.is_some() {
                log::warn!(
                    "Hub: [hub.tls] is set, but this server was built without the remote feature; no TLS listener"
                );
            }
            None
        };
        let pending = PendingLimits::new(config.max_pending_connections, config.max_pending_per_ip);
        Ok(Self {
            inner: Arc::new(Inner {
                byte_budget: ByteBudget::new(config.max_inflight_bytes as u64),
                config,
                local_addr,
                listener: Mutex::new(Some(listener)),
                tls_addr,
                #[cfg(feature = "remote")]
                tls: Mutex::new(tls),
                nodes: Mutex::new(HashMap::new()),
                next_id: AtomicU64::new(1),
                shutdown: CancellationToken::new(),
                stranger_log: RateLimit::new(Duration::from_secs(10)),
                pending,
                refused_busy: AtomicU64::new(0),
                failed_handshakes: AtomicU64::new(0),
                live: LiveFeeds::default(),
                event_logs: EventLogs::default(),
                reservations: Reservations::default(),
                redirector: std::sync::OnceLock::new(),
            }),
        })
    }

    pub(crate) fn config(&self) -> &HubConfig {
        &self.inner.config
    }

    /// How much of `[hub] max_inflight_bytes` the node queues hold: byte
    /// grants are held back from the largest holders when it runs short.
    pub(crate) fn set_queued_bytes(&self, queued: impl Fn() -> u64 + Send + Sync + 'static) {
        self.inner.byte_budget.set_queued(queued);
    }

    /// Connections now, and refusals so far.
    pub(crate) fn connections(&self) -> HubConnections {
        let inner = &self.inner;
        let connected = inner
            .nodes
            .lock()
            .values()
            .filter(|e| e.conn.is_some())
            .count();
        HubConnections {
            connected: connected as u64,
            pending: inner.pending.pending() as u64,
            refused_busy: inner.refused_busy.load(Ordering::Relaxed),
            failed_handshakes: inner.failed_handshakes.load(Ordering::Relaxed),
        }
    }

    /// Nodes' live feeds (what the live view reads).
    pub(crate) fn live(&self) -> LiveFeeds {
        self.inner.live.clone()
    }

    /// Nodes' event logs (what the events views read).
    pub(crate) fn event_logs(&self) -> EventLogs {
        self.inner.event_logs.clone()
    }

    /// What nodes hold, server-wide.
    /// Sets where plugins of nodes this hub doesn't expect are sent (once).
    #[cfg_attr(
        not(any(test, feature = "cluster")),
        allow(dead_code, reason = "cluster mode")
    )]
    pub(crate) fn set_redirector(&self, redirector: Arc<dyn Redirector>) {
        let _ = self.inner.redirector.set(redirector);
    }

    pub(crate) fn reservations(&self) -> Reservations {
        self.inner.reservations.clone()
    }

    /// The address plugins connect to (with the actual port if `port = 0`).
    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.inner.local_addr
    }

    /// The TLS listener's address, if there is one.
    pub(crate) fn tls_addr(&self) -> Option<SocketAddr> {
        self.inner.tls_addr
    }

    /// Starts expecting `node`. Replaces an earlier expectation for the same
    /// node id (its link stops receiving events and its connection is closed).
    pub(crate) fn expect(&self, node: ExpectedNode) -> NodeLink {
        let window = node.flow.credit_window.unwrap_or(0);
        let capacity = EVENTS_CAPACITY + self.inner.config.credit_window.max(window) as usize;
        let (tx, rx) = mpsc::channel(capacity);
        let link_id = self.inner.next_id();
        let node_id = node.node_id.clone();
        let stats = Arc::new(LinkStats::default());
        let old = self.inner.nodes.lock().insert(
            node_id.clone(),
            NodeEntry {
                link_id,
                expected: Arc::new(node),
                events: tx,
                conn: None,
                reject_log: RateLimit::new(REJECT_LOG_INTERVAL),
                stats: stats.clone(),
            },
        );
        if let Some(conn) = old.and_then(|old| old.conn) {
            conn.close.cancel();
        }
        NodeLink {
            sender: LinkSender {
                node_id: node_id.into(),
                link_id,
                inner: self.inner.clone(),
                stats,
            },
            events: rx,
        }
    }

    /// A plugin's connection another instance passes through (cluster
    /// mode's proxy): served as if it had come here, with the transport the
    /// other instance checked; `initialize`: the plugin's (protobuf).
    #[cfg_attr(
        not(feature = "cluster"),
        allow(dead_code, reason = "cluster mode's proxy")
    )]
    pub(crate) async fn serve_relayed(
        &self,
        reader: BoxedReader,
        writer: BoxedWriter,
        peer: SocketAddr,
        transport: Transport,
        initialize: Vec<u8>,
    ) {
        let init = match <Initialize as prost::Message>::decode(initialize.as_slice()) {
            Ok(init) => init,
            Err(err) => {
                return stranger(
                    &self.inner,
                    peer,
                    format!("invalid Initialize passed through: {err}"),
                );
            }
        };
        serve_connection(
            self.inner.clone(),
            reader,
            writer,
            peer,
            transport,
            None,
            Some((init.into(), initialize)),
        )
        .await;
    }

    /// Accepts connections until `shutdown` is cancelled, then closes every
    /// connection.
    pub(crate) async fn run(&self, shutdown: CancellationToken) -> std::io::Result<()> {
        let listener = self
            .inner
            .listener
            .lock()
            .take()
            .ok_or_else(|| std::io::Error::other("the hub is already running"))?;
        log::info!("Hub: listening for plugins on {}", self.inner.local_addr);
        #[cfg(feature = "remote")]
        let tls = self.inner.tls.lock().take();
        #[cfg(feature = "remote")]
        if tls.is_some() {
            log::info!(
                "Hub: listening for remote plugins over TLS on {}",
                self.inner.tls_addr.expect("bound with the listener")
            );
        }
        loop {
            #[cfg(feature = "remote")]
            let tls_accept = async {
                match &tls {
                    Some(tls) => tls.listener.accept().await.map(|a| (a, tls.clone())),
                    None => std::future::pending().await,
                }
            };
            #[cfg(not(feature = "remote"))]
            let tls_accept =
                std::future::pending::<std::io::Result<((TcpStream, SocketAddr), ())>>();
            tokio::select! {
                _ = shutdown.cancelled() => break,
                accepted = listener.accept() => match accepted {
                    // Over the pending limits, `stream` is dropped: closed
                    // before anything is read.
                    Ok((stream, peer)) => match self.inner.pending.admit(peer.ip()) {
                        Ok(slot) => {
                            tokio::spawn(serve_tcp(self.inner.clone(), stream, peer, slot));
                        }
                        Err(reason) => refuse_busy(&self.inner, peer, reason),
                    },
                    // E.g. out of file descriptors: keep going after a pause.
                    Err(err) => {
                        log::error!("Hub: accept failed: {err}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                },
                accepted = tls_accept => match accepted {
                    #[cfg(feature = "remote")]
                    Ok(((stream, peer), tls)) => match self.inner.pending.admit(peer.ip()) {
                        Ok(slot) => {
                            tokio::spawn(serve_tls(self.inner.clone(), tls, stream, peer, slot));
                        }
                        Err(reason) => refuse_busy(&self.inner, peer, reason),
                    },
                    #[cfg(not(feature = "remote"))]
                    Ok(_) => {}
                    Err(err) => {
                        log::error!("Hub: TLS accept failed: {err}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                },
            }
        }
        self.inner.shutdown.cancel();
        log::info!("Hub: stopped");
        Ok(())
    }
}

/// The director's side of one expected node. Dropping it makes the hub stop
/// expecting the node and close its connection.
pub(crate) struct NodeLink {
    sender: LinkSender,
    events: mpsc::Receiver<HubEvent>,
}

/// Sends to an expected node's current connection. Cheap to clone; it stays
/// valid across reconnects and token renewals, until the link is dropped.
#[derive(Clone)]
pub(crate) struct LinkSender {
    node_id: Arc<str>,
    link_id: u64,
    inner: Arc<Inner>,
    stats: Arc<LinkStats>,
}

impl LinkSender {
    fn with_entry<R>(&self, f: impl FnOnce(&mut NodeEntry) -> R) -> Option<R> {
        self.inner
            .nodes
            .lock()
            .get_mut(&*self.node_id)
            .filter(|entry| entry.link_id == self.link_id)
            .map(f)
    }

    /// Takes the node's new flow limits. A connection made under others is
    /// closed: the plugin reconnects and gets the new ones.
    pub(crate) fn set_flow(&self, flow: Flow) {
        self.with_entry(|entry| {
            if entry.expected.flow == flow {
                return;
            }
            let mut expected = (*entry.expected).clone();
            expected.flow = flow;
            entry.expected = Arc::new(expected);
            if let Some(conn) = entry.conn.take() {
                conn.close.cancel();
            }
        });
    }

    fn current_conn(&self) -> Option<ConnHandle> {
        self.with_entry(|entry| entry.conn.clone()).flatten()
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.current_conn().is_some()
    }

    /// Heartbeat round trips and how connections went, across the plugin's
    /// connections.
    pub(crate) fn link_report(&self) -> LinkReport {
        self.stats.report()
    }

    /// The node's event log, while it's connected with one.
    pub(crate) fn event_log(&self) -> Option<EventLogInfo> {
        self.inner.event_logs.info(&self.node_id)
    }

    /// The current connection's id and what it negotiated.
    pub(crate) fn connection(&self) -> Option<(u64, Negotiated)> {
        self.current_conn().map(|c| (c.id, c.negotiated))
    }

    /// Sends a data event to the plugin's current connection (sinks and
    /// transforms). Waits while the connection's outbound queue is full.
    /// Returns the connection id and the event's seq on it.
    pub(crate) async fn send_event(&self, event: &DataEvent) -> Result<(u64, u64), HubError> {
        let conn = self.current_conn().ok_or(HubError::NotConnected)?;
        if conn.shared.plugin_type == PluginType::Source {
            return Err(HubError::Invalid("a source doesn't receive events".into()));
        }
        // A blob event: its reference, with where this plugin may read it.
        let blob_body = if event.blob {
            if !conn.negotiated.blobs {
                return Err(HubError::Invalid(
                    "the event is in a blob, and the plugin doesn't take them (capability BLOB_REF)"
                        .into(),
                ));
            }
            let mut blob = event
                .blob_ref()
                .ok_or_else(|| HubError::Invalid("a blob event without a reference".into()))?;
            let local = self.with_entry(|e| e.expected.local).unwrap_or(false);
            if let Some(blobs) = crate::modules::blobs::get() {
                blob.access = blobs.access(&blob, local).await;
            }
            Some(prost::Message::encode_to_vec(&blob))
        } else {
            None
        };
        let mut seqs = conn.shared.seqs.lock().await;
        let Some(seq) = seqs.peek() else {
            // Used every seq this connection has: close it. The plugin
            // reconnects (numbering starts at 1 again), and the event is
            // delivered on the new connection.
            log::warn!("Hub: used up the event seqs of a connection; closing it");
            conn.close.cancel();
            return Err(HubError::NotConnected);
        };
        let (slot, slot_epoch) = match &conn.shared.slots {
            Some(slots) => {
                // Claims first: the event's slot is the plugin's before it.
                let claims = slots.catch_up();
                if !claims.is_empty() {
                    conn.out
                        .send(claims)
                        .await
                        .map_err(|_| HubError::NotConnected)?;
                }
                let hash = event.metadata.as_ref().and_then(|m| m.partition_hash);
                let (slot, epoch) = slots.scene.stamp(hash);
                (Some(slot), epoch)
            }
            None => (None, 0),
        };
        let header = FrameHeader {
            code: MsgCode::Event as i32,
            seq,
            metadata: event.metadata.clone(),
            attempt: event.attempt.max(1),
            slot,
            slot_epoch,
            blob: event.blob,
            // Whatever the plugin speaks: it can send a `traceparent` on.
            span: event
                .metadata
                .as_ref()
                .filter(|m| m.sampled)
                .and_then(|m| conn.shared.tracer.as_ref()?.delivery(m, event.attempt)),
            ..Default::default()
        };
        let frame = encode_frame(&header, blob_body.as_deref().unwrap_or(&event.body));
        if let (Some(memory), Some(metadata)) = (&conn.shared.memory, &event.metadata) {
            memory
                .lock()
                .insert(seq, metadata.clone(), conn.negotiated.acks);
        }
        conn.out
            .send(frame)
            .await
            .map_err(|_| HubError::NotConnected)?;
        seqs.advance();
        Ok((conn.id, seq))
    }

    /// Waits until the plugin has released `from..to` of its scene's slots
    /// (being handed over: [`super::slots::SceneSlots::start_release`]), or
    /// holds none of them; at once when it isn't connected or doesn't take
    /// slots. A connection that ends meanwhile counts as released.
    pub(crate) async fn slots_released(&self, from: u32, to: u32) {
        let Some(conn) = self.current_conn() else {
            return;
        };
        let Some(slots) = &conn.shared.slots else {
            return;
        };
        tokio::select! {
            _ = slots.until_free_of(from, to) => {}
            _ = conn.close.cancelled() => {}
        }
    }

    /// Asks the plugin to stop (`Shutdown`).
    pub(crate) async fn shutdown(&self, reason: &str) -> Result<(), HubError> {
        let conn = self.current_conn().ok_or(HubError::NotConnected)?;
        let frame = encode_message(&Shutdown {
            reason: reason.into(),
            ..Default::default()
        });
        conn.out
            .send(frame)
            .await
            .map_err(|_| HubError::NotConnected)
    }

    /// Tells a producer how the hub finished with its event `seq` on
    /// `conn_id`: an ACK / NACK (with ACKS), and its credit back (with
    /// CREDITS). Does nothing if that connection is gone.
    pub(crate) async fn routed(&self, conn_id: u64, seq: u64, outcome: Routed) {
        if let Some(conn) = self.current_conn().filter(|c| c.id == conn_id) {
            send_routed(&conn, seq, outcome).await;
        }
    }
}

impl NodeLink {
    /// The next event from the node's plugin. `None` if the expectation was
    /// replaced by a newer [`Hub::expect`] for the same node.
    pub(crate) async fn recv(&mut self) -> Option<HubEvent> {
        self.events.recv().await
    }

    /// A cloneable handle for sending to the plugin.
    pub(crate) fn sender(&self) -> LinkSender {
        self.sender.clone()
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.sender.is_connected()
    }

    pub(crate) async fn shutdown(&self, reason: &str) -> Result<(), HubError> {
        self.sender.shutdown(reason).await
    }

    /// Closes the current connection, if any (no `Disconnected` event follows).
    /// A plugin that's still running will reconnect.
    #[cfg(test)]
    pub(crate) fn disconnect(&self) {
        self.sender.with_entry(|entry| {
            if let Some(conn) = entry.conn.take() {
                conn.close.cancel();
            }
        });
    }

    /// Expects a new token from now on (e.g. for a relaunch), and closes the
    /// current connection: the old process's token no longer works.
    pub(crate) fn renew_token(&self, token: String) {
        self.sender.with_entry(|entry| {
            let mut expected = (*entry.expected).clone();
            expected.auth = NodeAuth::local(token);
            entry.expected = Arc::new(expected);
            if let Some(conn) = entry.conn.take() {
                conn.close.cancel();
            }
        });
    }
}

impl Drop for NodeLink {
    fn drop(&mut self) {
        let mut nodes = self.sender.inner.nodes.lock();
        let sender = &self.sender;
        if nodes
            .get(&*sender.node_id)
            .is_some_and(|entry| entry.link_id == sender.link_id)
            && let Some(entry) = nodes.remove(&*sender.node_id)
            && let Some(conn) = entry.conn
        {
            conn.close.cancel();
        }
    }
}

impl Inner {
    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }
}

/// How the handshake went.
enum Verdict {
    /// Unknown instance id or wrong token: reply `Shutdown`, tell nobody.
    Refused(String),
    /// A replicated node whose replica here has a plugin already: sent to
    /// another replica's instance, if one has none.
    Replica { scene_id: String, node_id: String },
    /// Wrong protocol version, type, version or schemas: reply `Shutdown`,
    /// tell the director.
    Mismatch {
        reasons: Vec<String>,
        events: mpsc::Sender<HubEvent>,
        log: bool,
    },
    Accepted {
        expected: Arc<ExpectedNode>,
        events: mpsc::Sender<HubEvent>,
        conn: ConnHandle,
        superseded: bool,
    },
}

/// The largest event body taken from the node's plugin: the lower of the
/// node's own limit and the hub's.
fn event_limit(config: &HubConfig, expected: &ExpectedNode) -> usize {
    expected
        .max_event_bytes
        .map_or(config.max_event_bytes, |n| n.min(config.max_event_bytes))
}

/// What the hub enables for a plugin of `plugin_type` that offered `init`.
fn negotiate(
    config: &HubConfig,
    plugin_type: PluginType,
    init: &InitInfo,
    flow: &Flow,
) -> Negotiated {
    let acks = init.capabilities.contains(&Capability::Acks);
    let credits =
        init.capabilities.contains(&Capability::Credits) && plugin_type != PluginType::Sink;
    let consumer = plugin_type != PluginType::Source;
    let max_unacked = if acks && consumer {
        let asked = if init.max_unacked == 0 {
            config.default_max_unacked
        } else {
            init.max_unacked
        };
        asked.clamp(1, config.max_unacked.max(1))
    } else {
        0
    };
    // The lowest of what the plugin, its node and the hub say (0: none).
    let max_unacked_bytes = if acks && consumer {
        [
            init.max_unacked_bytes,
            flow.max_unacked_bytes.unwrap_or(0),
            config.max_unacked_bytes,
        ]
        .into_iter()
        .filter(|n| *n > 0)
        .min()
        .unwrap_or(0)
    } else {
        0
    };
    Negotiated {
        acks,
        credits,
        credit_bytes: credits && init.capabilities.contains(&Capability::CreditBytes),
        max_unacked,
        max_unacked_bytes,
        live_feed: init.capabilities.contains(&Capability::LiveFeed),
        event_log: init.capabilities.contains(&Capability::EventLog),
        reservations: init.capabilities.contains(&Capability::Reservations),
        state: false,
        slots: false,
        // Only with a blob store to keep them in.
        blobs: init.capabilities.contains(&Capability::BlobRef)
            && crate::modules::blobs::get().is_some(),
        tracing: false,
    }
}

/// Whether a connection's credentials (and transport) prove it's `expected`.
fn credentials_match(expected: &ExpectedNode, init: &InitInfo, transport: &Transport) -> bool {
    credentials_match_auth(&expected.auth, &expected.instance_id, init, transport)
}

/// Whether `init`, over `transport`, carries the credentials `auth` asks of
/// the node with instance id `instance_id`.
pub(crate) fn credentials_match_auth(
    auth: &NodeAuth,
    instance_id: &str,
    init: &InitInfo,
    transport: &Transport,
) -> bool {
    match auth {
        NodeAuth::Token { token, require_tls } => {
            (transport.tls || !require_tls) && tokens_match(token, &init.token)
        }
        NodeAuth::Mtls { pin } => transport
            .client_cert
            .as_ref()
            .is_some_and(|cert| match pin {
                Some(pin) => tokens_match(pin, &cert.sha256),
                None => cert.ca_verified && cert.names.iter().any(|n| n == instance_id),
            }),
    }
}

/// Checks `init` and, if it passes, registers the connection as the node's
/// current one.
fn authenticate(
    inner: &Inner,
    init: &InitInfo,
    transport: &Transport,
    out: mpsc::Sender<Vec<u8>>,
) -> Verdict {
    let mut nodes = inner.nodes.lock();
    // Every expected node with this instance id; the credentials pick among
    // them. If several match them too, prefer one that isn't connected yet.
    let mut candidates = 0;
    let mut chosen: Option<(&String, bool)> = None;
    for (node_id, entry) in nodes.iter() {
        if entry.expected.instance_id != init.instance_id {
            continue;
        }
        candidates += 1;
        if !credentials_match(&entry.expected, init, transport) {
            continue;
        }
        let free = entry.conn.is_none();
        if chosen.is_none_or(|(_, chosen_free)| free && !chosen_free) {
            chosen = Some((node_id, free));
        }
    }
    if let Some((node_id, false)) = chosen
        && inner.redirector.get().is_some()
        && nodes.get(node_id).is_some_and(|e| e.expected.replicated)
    {
        // Its replica here is taken: another replica's, not this one.
        let entry = &nodes[node_id];
        return Verdict::Replica {
            scene_id: entry.expected.scene_id.clone(),
            node_id: node_id.clone(),
        };
    }
    let Some((node_id, _)) = chosen else {
        return Verdict::Refused(if candidates == 0 {
            format!("unknown instance id {:?}", init.instance_id)
        } else {
            format!(
                "wrong credentials for instance [{}] ({})",
                init.instance_id,
                describe(transport)
            )
        });
    };
    let node_id = node_id.clone();
    let entry = nodes.get_mut(&node_id).expect("found above");
    let reasons = check_declaration(&entry.expected, init);
    if !reasons.is_empty() {
        entry.stats.rejected();
        return Verdict::Mismatch {
            reasons,
            events: entry.events.clone(),
            log: entry.reject_log.allow(),
        };
    }
    let plugin_type = entry.expected.plugin_type;
    let mut negotiated = negotiate(&inner.config, plugin_type, init, &entry.expected.flow);
    negotiated.state =
        init.capabilities.contains(&Capability::State) && entry.expected.state.is_some();
    negotiated.tracing = init.capabilities.contains(&Capability::Tracing)
        && entry.expected.tracer.is_some()
        && traces::tracer().is_some();
    negotiated.slots =
        init.capabilities.contains(&Capability::Slots) && entry.expected.slots.is_some();
    let flow = entry.expected.flow;
    let credit = negotiated.credits.then(|| {
        let window = flow.credit_window.unwrap_or(inner.config.credit_window);
        let bytes = negotiated.credit_bytes.then(|| {
            // Never below the event size limit: any legal event can go.
            let max_event = inner
                .config
                .max_event_bytes
                .min(entry.expected.max_event_bytes.unwrap_or(usize::MAX));
            let window = flow
                .credit_bytes
                .unwrap_or(inner.config.credit_bytes)
                .max(max_event as u64)
                .max(1);
            ByteCredit::new(window, inner.byte_budget.clone())
        });
        Credits::new(u64::from(window.max(1)), bytes)
    });
    let conn = ConnHandle {
        id: inner.next_id(),
        out,
        close: inner.shutdown.child_token(),
        negotiated,
        shared: Arc::new(ConnShared {
            plugin_type,
            seqs: tokio::sync::Mutex::new(SeqCounter::new()),
            memory: (plugin_type == PluginType::Transform)
                .then(|| Mutex::new(InputMemory::default())),
            credit,
            pings: Pings::new(entry.stats.clone()),
            slots: entry
                .expected
                .slots
                .clone()
                .filter(|_| negotiated.slots)
                .map(|scene| {
                    super::slots::ConnSlots::new(scene, entry.expected.filter_key.clone())
                }),
            tracer: entry.expected.tracer.clone(),
        }),
    };
    let superseded = match entry.conn.replace(conn.clone()) {
        Some(old) => {
            old.close.cancel();
            true
        }
        None => false,
    };
    entry.stats.accepted(superseded);
    Verdict::Accepted {
        expected: entry.expected.clone(),
        events: entry.events.clone(),
        conn,
        superseded,
    }
}

/// Protocol version, type, version and schema checks. Returns every difference.
fn check_declaration(expected: &ExpectedNode, init: &InitInfo) -> Vec<String> {
    let mut reasons = vec![];
    if !(init.min_protocol_version..=init.max_protocol_version).contains(&PROTOCOL_VERSION) {
        reasons.push(format!(
            "no common protocol version: the hub speaks {PROTOCOL_VERSION}..{PROTOCOL_VERSION}, the plugin {}..{}",
            init.min_protocol_version, init.max_protocol_version
        ));
        return reasons;
    }
    let Some(declared) = init.plugin_type else {
        reasons.push("type: UNDEFINED from the plugin".into());
        return reasons;
    };
    if declared != expected.plugin_type {
        reasons.push(format!(
            "type: {} in the registry, {} from the plugin",
            expected.plugin_type.as_str(),
            declared.as_str()
        ));
        return reasons; // the schemas can't be compared meaningfully
    }
    if init.plugin_version != expected.plugin_version {
        reasons.push(format!(
            "version: {} in the registry, {:?} from the plugin",
            expected.plugin_version, init.plugin_version
        ));
    }
    if expected.needs_slots && !init.capabilities.contains(&Capability::Slots) {
        reasons.push(
            "capabilities: its node runs on several instances, each with a share of the slots, \
             so the plugin must offer SLOTS"
                .into(),
        );
    }
    let sides: &[(&str, &Option<SchemaDefinition>, &Option<SchemaDefinition>)] =
        match expected.plugin_type {
            PluginType::Source => &[("out", &expected.out_schema, &init.out_schema)],
            PluginType::Sink => &[("in", &expected.in_schema, &init.in_schema)],
            PluginType::Transform => &[
                ("in", &expected.in_schema, &init.in_schema),
                ("out", &expected.out_schema, &init.out_schema),
            ],
        };
    for (side, manifest, declared) in sides {
        match (manifest, declared) {
            (None, _) => reasons.push(format!("{side}: no schema in the manifest")),
            (Some(_), None) => reasons.push(format!("{side}: no schema from the plugin")),
            (Some(manifest), Some(declared)) => {
                let problems = rules::check_well_formed(declared);
                if problems.is_empty() {
                    reasons.extend(
                        rules::diff(manifest, declared)
                            .into_iter()
                            .map(|d| format!("{side}.{d}")),
                    );
                } else {
                    reasons.extend(problems.into_iter().map(|p| format!("{side}: {p}")));
                }
            }
        }
    }
    reasons
}

/// Compares tokens in time independent of where they differ. An empty
/// expected token never matches.
fn tokens_match(expected: &str, actual: &str) -> bool {
    let (a, b) = (expected.as_bytes(), actual.as_bytes());
    let mut diff = u8::from(a.len() != b.len() || a.is_empty());
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    diff == 0
}

/// For log lines: how a refused connection came in.
fn describe(transport: &Transport) -> String {
    match (&transport.tls, &transport.client_cert) {
        (false, _) => "plain TCP".into(),
        (true, None) => "TLS, no client certificate".into(),
        (true, Some(cert)) => format!(
            "TLS, client certificate {} for {:?}{}",
            cert.sha256,
            cert.names,
            if cert.ca_verified {
                ""
            } else {
                ", not from the client CA"
            }
        ),
    }
}

/// `reader`, read in larger steps than a frame's parts ([`READ_BUFFER`]).
fn buffered(reader: impl AsyncRead + Send + Unpin + 'static) -> BoxedReader {
    Box::new(tokio::io::BufReader::with_capacity(READ_BUFFER, reader))
}

async fn serve_tcp(inner: Arc<Inner>, stream: TcpStream, peer: SocketAddr, slot: PendingSlot) {
    let _ = stream.set_nodelay(true);
    let (reader, writer) = stream.into_split();
    serve_connection(
        inner,
        buffered(reader),
        Box::new(writer),
        peer,
        Transport::default(),
        Some(slot),
        None,
    )
    .await;
}

#[cfg(feature = "remote")]
async fn serve_tls(
    inner: Arc<Inner>,
    tls: Arc<super::tls::TlsListener>,
    stream: TcpStream,
    peer: SocketAddr,
    slot: PendingSlot,
) {
    let _ = stream.set_nodelay(true);
    let timeout = Duration::from_millis(inner.config.handshake_timeout_ms);
    let stream = match tokio::time::timeout(timeout, tls.acceptor.accept(stream)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(err)) => return stranger(&inner, peer, format!("TLS handshake failed: {err}")),
        Err(_) => return stranger(&inner, peer, "TLS handshake timed out".into()),
    };
    let client_cert = tls.client_cert(stream.get_ref().1.peer_certificates());
    let (reader, writer) = tokio::io::split(stream);
    let transport = Transport {
        tls: true,
        client_cert,
        via: None,
    };
    serve_connection(
        inner,
        buffered(reader),
        Box::new(writer),
        peer,
        transport,
        Some(slot),
        None,
    )
    .await;
}

/// The handshake's first frame: an `Initialize` within the timeout and size
/// limit. `None` (after logging why) if the connection should just close.
async fn read_initialize(
    inner: &Inner,
    reader: &mut BoxedReader,
    peer: SocketAddr,
) -> Option<(InitInfo, Vec<u8>)> {
    let timeout = Duration::from_millis(inner.config.handshake_timeout_ms);
    let first = tokio::select! {
        _ = inner.shutdown.cancelled() => return None,
        first = tokio::time::timeout(
            timeout,
            read_frame_limited(reader, inner.config.max_handshake_bytes),
        ) => first,
    };
    let frame = match first {
        Ok(Ok(Some(LimitedFrame::Frame(frame)))) => frame,
        Ok(Ok(Some(LimitedFrame::Oversized { body_len, .. }))) => {
            stranger(
                inner,
                peer,
                format!("first frame too large ({body_len} bytes)"),
            );
            return None;
        }
        Ok(Ok(None)) => {
            log::debug!("Hub: {peer} closed the connection before Initialize");
            return None;
        }
        Ok(Err(err)) => {
            stranger(inner, peer, format!("invalid first frame: {err}"));
            return None;
        }
        Err(_) => {
            stranger(
                inner,
                peer,
                format!("no Initialize within {} ms", timeout.as_millis()),
            );
            return None;
        }
    };
    if frame.code() != MsgCode::Initialize {
        stranger(
            inner,
            peer,
            format!("first frame is {:?}, not Initialize", frame.code()),
        );
        return None;
    }
    match frame.decode::<Initialize>() {
        Ok(init) => {
            let bytes = prost::Message::encode_to_vec(&init);
            Some((init.into(), bytes))
        }
        Err(err) => {
            stranger(inner, peer, format!("invalid Initialize: {err}"));
            None
        }
    }
}

async fn serve_connection(
    inner: Arc<Inner>,
    mut reader: BoxedReader,
    mut writer: BoxedWriter,
    peer: SocketAddr,
    transport: Transport,
    slot: Option<PendingSlot>,
    // Read already (a proxied connection's).
    first: Option<(InitInfo, Vec<u8>)>,
) {
    let (out_tx, out_rx) = mpsc::channel(OUTBOUND_CAPACITY);
    // The connection counts as pending until the handshake has its answer.
    let (init, initialize, verdict) = {
        let _slot = slot;
        let first = match first {
            Some(first) => Some(first),
            None => read_initialize(&inner, &mut reader, peer).await,
        };
        let Some((init, initialize)) = first else {
            return;
        };
        let verdict = authenticate(&inner, &init, &transport, out_tx);
        (init, initialize, verdict)
    };
    let from = match &transport.via {
        Some(via) => format!("{peer} (through instance {via})"),
        None => peer.to_string(),
    };
    let (expected, events, conn, superseded) = match verdict {
        Verdict::Replica { scene_id, node_id } => {
            let redirector = inner.redirector.get().expect("checked by authenticate");
            match redirector
                .locate_replica(&init, &transport, &scene_id, &node_id)
                .await
            {
                Located::Redirect(redirect)
                    if init.capabilities.contains(&Capability::Redirect) =>
                {
                    log::debug!(
                        "Hub: plugin instance [{}] from {from} sent to {:?} ({})",
                        init.instance_id,
                        redirect.hubs,
                        redirect.reason
                    );
                    return reply_redirect(writer, redirect).await;
                }
                Located::Proxy(to) if transport.via.is_none() => {
                    log::debug!(
                        "Hub: plugin instance [{}] from {peer} passed through to instance {} ({})",
                        init.instance_id,
                        to.instance_id,
                        to.reason
                    );
                    return redirector
                        .proxy(to, initialize, transport, peer, reader, writer)
                        .await;
                }
                _ => {
                    log::debug!(
                        "Hub: plugin instance [{}] from {from}: every replica of [{scene_id}/{node_id}] has a plugin; closed for now",
                        init.instance_id
                    );
                    let mut writer = writer;
                    let _ = writer.shutdown().await;
                    return;
                }
            }
        }
        Verdict::Refused(reason) => {
            if let Some(redirector) = inner.redirector.get() {
                match redirector.locate(&init, &transport).await {
                    Located::Redirect(redirect)
                        if init.capabilities.contains(&Capability::Redirect) =>
                    {
                        log::debug!(
                            "Hub: plugin instance [{}] from {from} sent to {:?} ({})",
                            init.instance_id,
                            redirect.hubs,
                            redirect.reason
                        );
                        return reply_redirect(writer, redirect).await;
                    }
                    // Never twice: a connection proxied here whose node
                    // has moved on is closed, and comes back.
                    Located::Proxy(to) if transport.via.is_none() => {
                        log::debug!(
                            "Hub: plugin instance [{}] from {peer} passed through to instance {} ({})",
                            init.instance_id,
                            to.instance_id,
                            to.reason
                        );
                        return redirector
                            .proxy(to, initialize, transport, peer, reader, writer)
                            .await;
                    }
                    // Known, but not to be sent anywhere now (or it doesn't
                    // follow redirects): closed, so it comes back.
                    Located::Redirect(_) | Located::Later(_) | Located::Proxy(_) => {
                        log::debug!(
                            "Hub: plugin instance [{}] from {from}: its node runs elsewhere; closed for now",
                            init.instance_id
                        );
                        let mut writer = writer;
                        let _ = writer.shutdown().await;
                        return;
                    }
                    Located::Unknown => {}
                }
            }
            stranger(&inner, peer, reason);
            // The plugin learns only that it's not welcome here.
            return reply_and_close(writer, "unknown instance id or wrong credentials").await;
        }
        Verdict::Mismatch {
            reasons,
            events,
            log,
        } => {
            let message = format!(
                "Hub: rejected plugin instance [{}] from {from}: {}",
                init.instance_id,
                reasons.join("; ")
            );
            if log {
                log::error!("{message}");
            } else {
                log::debug!("{message}");
            }
            let reason = reasons.join("; ");
            let _ = events.send(HubEvent::Rejected { reasons }).await;
            return reply_and_close(writer, &reason).await;
        }
        Verdict::Accepted {
            expected,
            events,
            conn,
            superseded,
        } => (expected, events, conn, superseded),
    };
    let tag = format!("[{}/{}]", expected.scene_id, expected.node_id);
    if superseded {
        log::warn!("Hub: {tag} new connection from {from} replaces the previous one");
    }

    // InitializeResponse (and the initial credit) go out before anything the
    // director queues.
    let heartbeat_ms = inner.config.heartbeat_interval_ms;
    let mut accept = encode_message(&InitializeResponse {
        protocol_version: PROTOCOL_VERSION,
        capabilities: conn.negotiated.capabilities(),
        heartbeat_interval_ms: heartbeat_ms,
        max_unacked: conn.negotiated.max_unacked,
        max_unacked_bytes: conn.negotiated.max_unacked_bytes,
        // Read now: a connection is accepted only while this instance holds
        // the scene, and a takeover ends it.
        fence: crate::modules::cluster::fence(&expected.scene_id)
            .and_then(|e| u64::try_from(e).ok())
            .unwrap_or(0),
        max_event_bytes: event_limit(&inner.config, &expected) as u64,
        blob_fallback: conn.negotiated.blobs && expected.blob_fallback,
    });
    if let Some(credit) = &conn.shared.credit {
        accept.extend(encode_message(&Credit {
            events: u32::try_from(credit.window).unwrap_or(u32::MAX),
            bytes: credit.bytes.as_ref().map_or(0, |b| b.window),
        }));
    }
    if let Some(slots) = &conn.shared.slots {
        // Before any event: the slots held now.
        accept.extend(slots.catch_up());
    }
    // Producers start traces: how many to record, and each change of it.
    let mut rates = (conn.negotiated.tracing && expected.plugin_type != PluginType::Sink)
        .then(|| conn.shared.tracer.as_ref().map(|t| t.rate()))
        .flatten();
    if let Some(rates) = &mut rates {
        accept.extend(trace_control(*rates.borrow_and_update()));
    }
    if let Err(err) = write_and_flush(&mut writer, &accept).await {
        log::warn!("Hub: {tag} couldn't send InitializeResponse: {err}");
        unregister(&inner, &expected.node_id, conn.id);
        return;
    }
    log::info!(
        "Hub: {tag} plugin [{}] {} ({}) connected from {from} (capabilities {:?})",
        expected.plugin_id,
        expected.plugin_version,
        expected.plugin_type.as_str(),
        conn.negotiated
    );
    let heartbeat = (heartbeat_ms > 0).then(|| Duration::from_millis(u64::from(heartbeat_ms)));
    let write_failed = CancellationToken::new();
    let watched = conn
        .negotiated
        .live_feed
        .then(|| inner.live.connected(&expected.node_id, conn.id));
    if conn.negotiated.event_log {
        inner.event_logs.connected(
            &expected.node_id,
            conn.id,
            conn.out.clone(),
            EventLogInfo {
                text_search: init.event_log_text_search,
            },
        );
    }
    if conn.shared.slots.is_some() {
        tokio::spawn(watch_slots(conn.clone()));
    }
    tokio::spawn(write_frames(
        writer,
        out_rx,
        conn.close.clone(),
        write_failed.clone(),
        heartbeat,
        conn.shared.clone(),
        watched,
        rates,
    ));
    let _ = events
        .send(HubEvent::Connected {
            conn_id: conn.id,
            peer,
            negotiated: conn.negotiated,
        })
        .await;

    // --- running ---
    let max_event_bytes = event_limit(&inner.config, &expected);
    let mut session = Running {
        tag: tag.clone(),
        node_id: expected.node_id.clone(),
        plugin_type: expected.plugin_type,
        conn: conn.clone(),
        events: events.clone(),
        seqs: SeqCounter::new(),
        exited: false,
        max_event_bytes,
        live: inner.live.clone(),
        event_logs: inner.event_logs.clone(),
        reservations: inner.reservations.clone(),
        expected: expected.clone(),
        max_live_feed_bytes: inner.config.max_live_feed_bytes,
        live_drop_log: RateLimit::new(LIVE_DROP_LOG_INTERVAL),
        state_options: init.state_options,
        state_requests: Arc::new(AtomicUsize::new(0)),
        created_blobs: Default::default(),
    };
    // Blob parts (BLOB_WRITE) may be larger than an event may: frames are
    // read up to the larger, and events checked against theirs.
    let read_limit = if conn.negotiated.blobs {
        max_event_bytes.max(crate::modules::blobs::CHUNK + 4096)
    } else {
        max_event_bytes
    };
    let lost = loop {
        // Only time spent waiting to read counts as silence; time spent
        // waiting for the director (backpressure) doesn't.
        let read = async {
            match heartbeat {
                Some(interval) => {
                    let limit = interval * MISSED_HEARTBEATS;
                    tokio::time::timeout(limit, read_frame_limited(&mut reader, read_limit))
                        .await
                        .map_err(|_| {
                            format!("nothing from the plugin for {} ms", limit.as_millis())
                        })
                }
                None => Ok(read_frame_limited(&mut reader, read_limit).await),
            }
        };
        let read = tokio::select! {
            _ = conn.close.cancelled() => break None,
            _ = write_failed.cancelled() => {
                break Some((Lost::IoError, "writing to the plugin failed".to_string()));
            }
            read = read => read,
        };
        let frame = match read {
            Err(silence) => break Some((Lost::TimedOut, silence)),
            Ok(Ok(Some(LimitedFrame::Frame(frame)))) => Ok(frame),
            Ok(Ok(Some(LimitedFrame::Oversized { header, body_len }))) => Err((header, body_len)),
            Ok(Ok(None)) => break Some((Lost::ClosedByPlugin, "closed by the plugin".into())),
            Ok(Err(err)) => break Some((Lost::IoError, format!("read error: {err}"))),
        };
        let handled = match frame {
            Ok(frame) if frame.code() == MsgCode::Event && frame.body.len() > max_event_bytes => {
                let len = frame.body.len();
                session.oversized(frame.header, len).await
            }
            Ok(frame) => session.handle(frame).await,
            Err((header, body_len)) => session.oversized(header, body_len).await,
        };
        match handled {
            Ok(true) => {}
            Ok(false) => break None, // nobody's listening any more
            Err(violation) => {
                log::error!("Hub: {tag} protocol violation: {violation}; closing the connection");
                break Some((
                    Lost::ProtocolViolation,
                    format!("protocol violation: {violation}"),
                ));
            }
        }
    };

    conn.close.cancel(); // stops the writer
    if conn.negotiated.live_feed {
        inner.live.disconnected(&expected.node_id, conn.id);
    }
    if conn.negotiated.event_log {
        inner.event_logs.disconnected(&expected.node_id, conn.id);
    }
    let was_current = unregister(&inner, &expected.node_id, conn.id);
    if let Some((cause, reason)) = lost
        && was_current
    {
        if session.exited {
            log::debug!("Hub: {tag} connection closed after Exit: {reason}");
        } else {
            log::warn!("Hub: {tag} connection lost: {reason}");
            conn.shared.pings.stats().lost(cause);
        }
        let _ = events
            .send(HubEvent::Disconnected {
                conn_id: conn.id,
                reason,
            })
            .await;
    }
}

/// A connection after the handshake.
struct Running {
    tag: String,
    /// For the node's log book (`node_logs`).
    node_id: String,
    plugin_type: PluginType,
    conn: ConnHandle,
    events: mpsc::Sender<HubEvent>,
    /// Checks the seq of each event from the plugin.
    seqs: SeqCounter,
    /// After Exit, the plugin closing the connection is expected.
    exited: bool,
    max_event_bytes: usize,
    live: LiveFeeds,
    event_logs: EventLogs,
    reservations: Reservations,
    /// The node, for its reservations.
    expected: Arc<ExpectedNode>,
    max_live_feed_bytes: usize,
    live_drop_log: RateLimit,
    /// How the plugin asked its outbox to be kept (`STATE`).
    state_options: flwrs_plugin::schema::protocol::StateOptions,
    /// State requests being answered.
    state_requests: Arc<AtomicUsize>,
    /// Blobs this connection created and hasn't named in an event yet: the
    /// only ones it may write or send (`BLOB_REF`), so a blob is never
    /// owned twice (a reference echoed back) and an id can't be guessed.
    created_blobs: Arc<parking_lot::Mutex<CreatedBlobs>>,
}

/// The blobs a connection created and hasn't sent as an event, the newest
/// [`MAX_OPEN_BLOBS`]: blobs for payload fields are never sent as events,
/// so the oldest are forgotten rather than refused.
#[derive(Default)]
struct CreatedBlobs {
    ids: HashSet<String>,
    order: VecDeque<String>,
}

const MAX_OPEN_BLOBS: usize = 4096;

impl CreatedBlobs {
    fn insert(&mut self, id: String) {
        while self.order.len() >= MAX_OPEN_BLOBS {
            if let Some(old) = self.order.pop_front() {
                self.ids.remove(&old);
            }
        }
        self.ids.insert(id.clone());
        self.order.push_back(id);
    }

    fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    /// Taken for an event: it can't be sent again.
    fn remove(&mut self, id: &str) -> bool {
        let found = self.ids.remove(id);
        if found {
            self.order.retain(|o| o != id);
        }
        found
    }
}

impl Running {
    /// Handles one frame. `Ok(false)` = the director stopped listening;
    /// `Err` = a protocol violation.
    async fn handle(&mut self, frame: Frame) -> Result<bool, String> {
        let code = frame.code();
        if !wire::plugin_may_send(self.plugin_type, code) {
            return Err(format!("{code:?} from a {}", self.plugin_type.as_str()));
        }
        let event = match code {
            MsgCode::Event => {
                let seq = self.data_frame(&frame.header, frame.body.len())?;
                let metadata = match (&self.conn.shared.memory, frame.header.input_seq) {
                    (Some(memory), input) if input > 0 => {
                        let found = memory.lock().get(input);
                        if found.is_none() {
                            log::debug!(
                                "Hub: {} output for unknown input {input}: a new trace",
                                self.tag
                            );
                        }
                        found
                    }
                    _ => None,
                };
                // A new trace may go on a caller's, or the plugin's span.
                let caller = match &metadata {
                    None => match &frame.header.span {
                        Some(span) if self.conn.negotiated.tracing => {
                            Some(traces::plugins_metadata(span))
                        }
                        _ => traces::caller_metadata(&frame.header.traceparent),
                    },
                    Some(_) => None,
                };
                // A new trace in a slot the plugin names (a timer's output):
                // the slot is its key's hash. One this instance doesn't hold
                // is refused.
                let metadata = match (frame.header.slot, &self.conn.shared.slots, metadata) {
                    (Some(slot), Some(slots), None) => {
                        if !slots.scene.holds(slot) {
                            send_routed(
                                &self.conn,
                                seq,
                                Routed::Rejected {
                                    reason: format!("slot {slot} isn't held here"),
                                    retry: false,
                                },
                            )
                            .await;
                            return Ok(true);
                        }
                        Some(EventMetadata {
                            partition_hash: Some(u64::from(slot)),
                            ..caller.unwrap_or_default()
                        })
                    }
                    (_, _, metadata) => metadata.or(caller),
                };
                // A blob event: its reference, checked to name a blob that's
                // there (the producer wrote it), access fields dropped.
                let body = if frame.header.blob {
                    if !self.conn.negotiated.blobs {
                        return Err("a blob event without BLOB_REF".into());
                    }
                    match self.blob_event(&frame.body).await {
                        Ok(body) => body,
                        Err(reason) => {
                            send_routed(
                                &self.conn,
                                seq,
                                Routed::Rejected {
                                    reason,
                                    retry: false,
                                },
                            )
                            .await;
                            return Ok(true);
                        }
                    }
                } else {
                    frame.body
                };
                let size = body.len();
                HubEvent::Event {
                    conn_id: self.conn.id,
                    seq,
                    event: DataEvent {
                        body,
                        metadata,
                        attempt: 0,
                        blob: frame.header.blob,
                    },
                    size,
                    input_seq: frame.header.input_seq,
                }
            }
            MsgCode::Ack => {
                self.require_acks(code)?;
                let ack: Ack = decode(&frame)?;
                if let Some(memory) = &self.conn.shared.memory {
                    memory.lock().acked(ack.up_to, &ack.seqs);
                }
                HubEvent::Acked {
                    conn_id: self.conn.id,
                    up_to: ack.up_to,
                    seqs: ack.seqs,
                }
            }
            MsgCode::Nack => {
                self.require_acks(code)?;
                let nack: Nack = decode(&frame)?;
                if let Some(memory) = &self.conn.shared.memory {
                    memory.lock().acked(0, &[nack.seq]);
                }
                HubEvent::Nacked {
                    conn_id: self.conn.id,
                    seq: nack.seq,
                    reason: nack.reason,
                    retry: nack.retry,
                }
            }
            MsgCode::Exit => {
                self.exited = true;
                HubEvent::Exit {
                    conn_id: self.conn.id,
                    exit: decode(&frame)?,
                }
            }
            MsgCode::Log => {
                log_plugin_record(&self.tag, &self.node_id, decode(&frame)?);
                return Ok(true);
            }
            MsgCode::Error => {
                let error: ErrorEvent = decode(&frame)?;
                let (message, details) = (error.message.clone(), error.details.clone());
                log_plugin_error(&self.tag, &self.node_id, error);
                HubEvent::PluginError { message, details }
            }
            MsgCode::LiveFeed => {
                self.live_feed(&frame)?;
                return Ok(true);
            }
            MsgCode::SlotReleased => {
                let Some(slots) = &self.conn.shared.slots else {
                    return Err("SlotReleased without SLOTS".into());
                };
                let released: flwrs_plugin::schema::protocol::SlotReleased = decode(&frame)?;
                slots.released(released.request_id);
                return Ok(true);
            }
            MsgCode::Spans => {
                self.spans(decode(&frame)?)?;
                return Ok(true);
            }
            MsgCode::StateGet
            | MsgCode::StateScan
            | MsgCode::StateOutbox
            | MsgCode::StateCommit => {
                self.state_request(code, &frame)?;
                return Ok(true);
            }
            MsgCode::BlobCreate => {
                self.blob_create(&frame)?;
                return Ok(true);
            }
            MsgCode::BlobWrite => {
                self.blob_write(&frame).await?;
                return Ok(true);
            }
            MsgCode::BlobRead => {
                self.blob_read(&frame)?;
                return Ok(true);
            }
            MsgCode::Reserve => {
                self.require_reservations("Reserve")?;
                let request: Reserve = decode(&frame)?;
                let result = self.reserve(request).await;
                let _ = self.conn.out.send(encode_message(&result)).await;
                return Ok(true);
            }
            MsgCode::Release => {
                self.require_reservations("Release")?;
                let release: Release = decode(&frame)?;
                // What can't be resolved was never reserved.
                let resources: Vec<_> = release
                    .resources
                    .iter()
                    .filter_map(|r| {
                        reservations::from_wire(r, &self.expected.scope)
                            .ok()
                            .flatten()
                    })
                    .collect();
                if release.resources.is_empty() || !resources.is_empty() {
                    self.reservations.release(
                        &self.expected.scene_id,
                        &self.expected.node_id,
                        &resources,
                    );
                }
                return Ok(true);
            }
            MsgCode::EventLogResult => {
                self.require_event_log()?;
                let result: EventLogResult = decode(&frame)?;
                self.event_logs.receive(&self.node_id, self.conn.id, result);
                return Ok(true);
            }
            MsgCode::Ping => {
                let ping: Ping = decode(&frame)?;
                let _ = self
                    .conn
                    .out
                    .send(encode_message(&Pong { nonce: ping.nonce }))
                    .await;
                return Ok(true);
            }
            MsgCode::Pong => {
                let pong: Pong = decode(&frame)?;
                self.conn
                    .shared
                    .pings
                    .answered(pong.nonce, std::time::Instant::now());
                return Ok(true);
            }
            _ => unreachable!("checked by plugin_may_send"),
        };
        Ok(self.events.send(event).await.is_ok())
    }

    /// A data frame larger than the event size limit: its body was skipped.
    async fn oversized(&mut self, header: FrameHeader, body_len: usize) -> Result<bool, String> {
        if header.code() == MsgCode::LiveFeed {
            self.require_live_feed()?;
            self.live_frame_dropped(body_len);
            return Ok(true);
        }
        if header.code() == MsgCode::EventLogResult {
            // Its query waits until it times out (or the next result).
            self.require_event_log()?;
            log::warn!(
                "Hub: {} dropped an event log result of {body_len} bytes (limit {})",
                self.tag,
                self.max_event_bytes
            );
            return Ok(true);
        }
        if header.code() != MsgCode::Event
            || !wire::plugin_may_send(self.plugin_type, MsgCode::Event)
        {
            return Err(format!(
                "{:?} of {body_len} bytes (limit {})",
                header.code(),
                self.max_event_bytes
            ));
        }
        let seq = self.data_frame(&header, body_len)?;
        log::error!(
            "Hub: {} dropped an event of {body_len} bytes (limit {})",
            self.tag,
            self.max_event_bytes
        );
        let reason = format!(
            "event too large: {body_len} bytes, limit {}",
            self.max_event_bytes
        );
        send_routed(
            &self.conn,
            seq,
            Routed::Rejected {
                reason,
                retry: false,
            },
        )
        .await;
        Ok(true)
    }

    /// The plugin's finished spans. One that isn't valid is left out: tracing
    /// never ends a connection that says it speaks it.
    fn spans(&self, sent: Spans) -> Result<(), String> {
        let (true, Some(tracer)) = (self.conn.negotiated.tracing, &self.conn.shared.tracer) else {
            return Err("Spans without TRACING".into());
        };
        let over = sent.spans.len().saturating_sub(MAX_SPANS) as u64;
        let mut invalid = 0;
        for span in sent.spans.into_iter().take(MAX_SPANS) {
            invalid += u64::from(!tracer.plugins(span));
        }
        if invalid > 0 {
            log::debug!("Hub: {} sent {invalid} invalid span(s), left out", self.tag);
        }
        traces::plugin_dropped(sent.dropped.saturating_add(over));
        Ok(())
    }

    /// Takes a live feed frame. It never waits, so observation can't hold up
    /// this connection's events or heartbeats. Too large = dropped.
    fn live_feed(&mut self, frame: &Frame) -> Result<(), String> {
        self.require_live_feed()?;
        if frame.body.len() > self.max_live_feed_bytes {
            self.live_frame_dropped(frame.body.len());
            return Ok(());
        }
        let feed: LiveFeed = decode(frame)?;
        if let Some(violation) = live::violation(&feed) {
            return Err(violation);
        }
        let channel = feed.channel.clone();
        if !self.live.receive(&self.node_id, self.conn.id, feed) && self.live_drop_log.allow() {
            log::warn!(
                "Hub: {} ignored live feed channel {channel:?}: too many channels",
                self.tag
            );
        }
        Ok(())
    }

    fn live_frame_dropped(&self, body_len: usize) {
        if self.live_drop_log.allow() {
            log::warn!(
                "Hub: {} dropped a live feed frame of {body_len} bytes (limit {})",
                self.tag,
                self.max_live_feed_bytes.min(self.max_event_bytes)
            );
        }
    }

    fn require_event_log(&self) -> Result<(), String> {
        if self.conn.negotiated.event_log {
            Ok(())
        } else {
            Err("EventLogResult without the EVENT_LOG capability".into())
        }
    }

    /// Answers a state request on a task of its own (they may overlap, up
    /// to the protocol's limit); a `FENCED` answer is followed by `Shutdown`.
    fn state_request(&self, code: MsgCode, frame: &Frame) -> Result<(), String> {
        use flwrs_plugin::schema::protocol::state_status::Enum as Status;
        let Some(state) = self
            .expected
            .state
            .clone()
            .filter(|_| self.conn.negotiated.state)
        else {
            return Err(format!("{code:?} without STATE"));
        };
        let max = flwrs_plugin::plugin::state::MAX_OUTSTANDING;
        if self.state_requests.fetch_add(1, Ordering::SeqCst) >= max {
            return Err(format!("more than {max} state requests outstanding"));
        }
        enum Request {
            Get(flwrs_plugin::schema::protocol::StateGet),
            Scan(flwrs_plugin::schema::protocol::StateScan),
            Outbox(flwrs_plugin::schema::protocol::StateOutbox),
            Commit(flwrs_plugin::schema::protocol::StateCommit),
        }
        let decoded = match code {
            MsgCode::StateGet => decode(frame).map(Request::Get),
            MsgCode::StateScan => decode(frame).map(Request::Scan),
            MsgCode::StateOutbox => decode(frame).map(Request::Outbox),
            _ => decode(frame).map(Request::Commit),
        };
        let request = match decoded {
            Ok(request) => request,
            Err(e) => {
                self.state_requests.fetch_sub(1, Ordering::SeqCst);
                return Err(e);
            }
        };
        // With SLOTS: a request about a slot this instance doesn't hold
        // (handed over, or never here) is refused before the store sees it.
        let (request_id, slot) = match &request {
            Request::Get(r) => (r.request_id, r.slot),
            Request::Scan(r) => (r.request_id, r.slot),
            Request::Outbox(r) => (r.request_id, None),
            Request::Commit(r) => (r.request_id, r.slot),
        };
        // With SLOTS, a request names its slot (none: slot 0; an outbox read
        // names none and is fenced by nothing), fenced by it at the epoch
        // it's held at here.
        use crate::modules::plugin_state::At;
        let is_outbox = matches!(request, Request::Outbox(_));
        let (at, not_held) = match &self.conn.shared.slots {
            None => (At::Node, None),
            Some(_) if is_outbox => (At::Unfenced, None),
            Some(slots) => {
                let slot = slot.unwrap_or(0);
                match slots
                    .scene
                    .held()
                    .epoch(slot)
                    .filter(|_| slots.scene.holds(slot))
                {
                    Some(epoch) => (
                        At::Slot(slot, i64::try_from(epoch).unwrap_or(i64::MAX)),
                        None,
                    ),
                    None => (At::Node, Some(slot)),
                }
            }
        };
        if let Some(slot) = not_held {
            self.state_requests.fetch_sub(1, Ordering::SeqCst);
            let result = flwrs_plugin::schema::protocol::StateResult {
                request_id,
                status: Status::NotHeld as i32,
                message: format!("slot {slot} isn't held here"),
                ..Default::default()
            };
            let out = self.conn.out.clone();
            tokio::spawn(async move {
                let _ = out.send(encode_message(&result)).await;
            });
            return Ok(());
        }
        let (out, options, count, tag) = (
            self.conn.out.clone(),
            self.state_options,
            self.state_requests.clone(),
            self.tag.clone(),
        );
        tokio::spawn(async move {
            let result = match request {
                Request::Get(r) => state.get(r, at).await,
                Request::Scan(r) => state.scan(r, at).await,
                Request::Outbox(r) => state.outbox(r, &options, at).await,
                Request::Commit(r) => state.commit(r, &options, at).await,
            };
            let fenced = result.status == Status::Fenced as i32;
            if result.status == Status::Unavailable as i32 {
                log::debug!("Hub: {tag} state store: {}", result.message);
            }
            let mut frames = encode_message(&result);
            if fenced {
                log::warn!("Hub: {tag} {}; stopping the plugin", result.message);
                frames.extend(encode_message(&Shutdown {
                    reason: result.message.clone(),
                    redirect: None,
                }));
            }
            let _ = out.send(frames).await;
            count.fetch_sub(1, Ordering::SeqCst);
        });
        Ok(())
    }

    /// A producer's blob event: its `BlobRef`, re-encoded without access
    /// fields, once its blob is found with the size it declares.
    async fn blob_event(&self, body: &[u8]) -> Result<bytes::Bytes, String> {
        use prost::Message;
        let mut blob = flwrs_plugin::schema::payload::BlobRef::decode(body)
            .map_err(|e| format!("a blob event whose reference doesn't decode: {e}"))?;
        blob.access = None;
        if !self.created_blobs.lock().remove(&blob.id) {
            return Err(format!(
                "a blob event naming blob {}, which this connection didn't create (or sent already)",
                blob.id
            ));
        }
        let blobs = crate::modules::blobs::get().ok_or("no blob store")?;
        blobs.check(&blob).await?;
        Ok(blob.encode_to_vec().into())
    }

    fn require_blobs(&self, what: &str) -> Result<(), String> {
        if self.conn.negotiated.blobs {
            Ok(())
        } else {
            Err(format!("{what} without the BLOB_REF capability"))
        }
    }

    /// `BLOB_CREATE`: a blob made for the plugin to fill (answered at once
    /// or on a task: making it may touch the store).
    fn blob_create(&self, frame: &Frame) -> Result<(), String> {
        use flwrs_plugin::schema::protocol::{BlobCreate, BlobCreated, blob_created::Target};
        self.require_blobs("BlobCreate")?;
        let request: BlobCreate = decode(frame)?;
        let (out, local) = (self.conn.out.clone(), self.expected.local);
        let created = self.created_blobs.clone();
        tokio::spawn(async move {
            let blobs = crate::modules::blobs::get().expect("negotiated with a store");
            let answer = match blobs
                .create(
                    request.size,
                    request.sha256,
                    &request.content_type,
                    request.direct,
                    local,
                )
                .await
            {
                Ok((blob, target)) => {
                    created.lock().insert(blob.id.clone());
                    BlobCreated {
                        request_id: request.request_id,
                        blob: Some(blob),
                        target: target.map(|t| match t {
                            crate::modules::blobs::Target::Path(p) => Target::Path(p),
                            crate::modules::blobs::Target::Url(u) => Target::Url(u),
                        }),
                        error: String::new(),
                    }
                }
                Err(error) => BlobCreated {
                    request_id: request.request_id,
                    error,
                    ..Default::default()
                },
            };
            let _ = out.send(encode_message(&answer)).await;
        });
        Ok(())
    }

    /// `BLOB_WRITE`: written in place, in order (the next part waits).
    async fn blob_write(&self, frame: &Frame) -> Result<(), String> {
        use flwrs_plugin::schema::protocol::{BlobWrite, BlobWritten};
        self.require_blobs("BlobWrite")?;
        let part: BlobWrite = decode(frame)?;
        let blobs = crate::modules::blobs::get().expect("negotiated with a store");
        let result = if self.created_blobs.lock().contains(&part.blob_id) {
            blobs
                .write(&part.blob_id, part.offset, &part.data, part.last)
                .await
        } else {
            Err(format!(
                "blob {} wasn't created on this connection",
                part.blob_id
            ))
        };
        // Answered after the last part, or at the first failure.
        if part.last || result.is_err() {
            let answer = BlobWritten {
                blob_id: part.blob_id,
                error: result.err().unwrap_or_default(),
            };
            let _ = self.conn.out.send(encode_message(&answer)).await;
        }
        Ok(())
    }

    /// `BLOB_READ`: answered on a task of its own.
    fn blob_read(&self, frame: &Frame) -> Result<(), String> {
        use flwrs_plugin::schema::protocol::{BlobData, BlobRead};
        self.require_blobs("BlobRead")?;
        let request: BlobRead = decode(frame)?;
        let out = self.conn.out.clone();
        tokio::spawn(async move {
            let blobs = crate::modules::blobs::get().expect("negotiated with a store");
            let max = usize::try_from(request.max_bytes).unwrap_or(usize::MAX);
            let answer = match blobs.read(&request.blob_id, request.offset, max).await {
                Ok((data, eof)) => BlobData {
                    request_id: request.request_id,
                    offset: request.offset,
                    data,
                    eof,
                    error: String::new(),
                },
                Err(error) => BlobData {
                    request_id: request.request_id,
                    offset: request.offset,
                    error,
                    ..Default::default()
                },
            };
            let _ = out.send(encode_message(&answer)).await;
        });
        Ok(())
    }

    fn require_reservations(&self, what: &str) -> Result<(), String> {
        if self.conn.negotiated.reservations {
            Ok(())
        } else {
            Err(format!("{what} without the RESERVATIONS capability"))
        }
    }

    /// Answers a plugin's reservation request: all of it, or nothing.
    async fn reserve(&self, request: Reserve) -> ReserveResult {
        let mut resources = vec![];
        for r in &request.resources {
            match reservations::from_wire(r, &self.expected.scope) {
                Ok(Some(resource)) => resources.push(resource),
                Ok(None) => {} // on the remote node's own machine
                Err(error) => {
                    return ReserveResult {
                        request_id: request.request_id,
                        error,
                        ..Default::default()
                    };
                }
            }
        }
        match self
            .reservations
            .request(&self.expected.scene_id, &self.expected.node_id, resources)
            .await
        {
            Ok(()) => ReserveResult {
                request_id: request.request_id,
                granted: true,
                ..Default::default()
            },
            Err(reservations::Refusal::Failed(error)) => {
                log::warn!(
                    "Hub: {}'s reservation couldn't be checked: {error}",
                    self.tag
                );
                ReserveResult {
                    request_id: request.request_id,
                    error: format!("the reservation couldn't be checked: {error}"),
                    ..Default::default()
                }
            }
            Err(reservations::Refusal::Conflicts(conflicts)) => {
                let lines: Vec<String> = conflicts.iter().map(|c| c.line("it")).collect();
                log::info!(
                    "Hub: {} was refused a reservation: {}",
                    self.tag,
                    lines.join("; ")
                );
                ReserveResult {
                    request_id: request.request_id,
                    granted: false,
                    conflicts: conflicts.iter().map(|c| c.to_wire()).collect(),
                    error: String::new(),
                }
            }
        }
    }

    fn require_live_feed(&self) -> Result<(), String> {
        if self.conn.negotiated.live_feed {
            Ok(())
        } else {
            Err("LiveFeed without the LIVE_FEED capability".into())
        }
    }

    /// Checks an EVENT frame's seq and credit. Returns its seq.
    fn data_frame(&mut self, header: &FrameHeader, size: usize) -> Result<u64, String> {
        self.seqs.accept(header.seq)?;
        if let Some(credit) = &self.conn.shared.credit {
            credit.received(header.seq, size as u64)?;
        }
        Ok(header.seq)
    }

    fn require_acks(&self, code: MsgCode) -> Result<(), String> {
        if self.conn.negotiated.acks {
            Ok(())
        } else {
            Err(format!("{code:?} without the ACKS capability"))
        }
    }
}

/// The ACK / NACK (with ACKS) and the returned credit (with CREDITS) for a
/// producer's event.
async fn send_routed(conn: &ConnHandle, seq: u64, outcome: Routed) {
    if conn.negotiated.acks {
        let frame = match outcome {
            // By seq, not cumulative: answers can finish out of order (a
            // durable target's commit).
            Routed::Accepted => encode_message(&Ack {
                up_to: 0,
                seqs: vec![seq],
            }),
            Routed::Rejected { reason, retry } => encode_message(&Nack { seq, reason, retry }),
        };
        if conn.out.send(frame).await.is_err() {
            return;
        }
    }
    if let Some(credit) = &conn.shared.credit
        && let Some((events, bytes)) = credit.returned(seq)
    {
        let _ = conn
            .out
            .send(encode_message(&Credit { events, bytes }))
            .await;
    }
}

fn decode<M: WireMessage>(frame: &Frame) -> Result<M, String> {
    frame
        .decode::<M>()
        .map_err(|err| format!("undecodable {:?}: {err}", frame.code()))
}

/// Clears the node's connection if it's still `conn_id`. Returns whether it was.
fn unregister(inner: &Inner, node_id: &str, conn_id: u64) -> bool {
    let mut nodes = inner.nodes.lock();
    match nodes.get_mut(node_id) {
        Some(entry) if entry.conn.as_ref().is_some_and(|c| c.id == conn_id) => {
            entry.conn = None;
            true
        }
        _ => false,
    }
}

/// Logs and counts a connection closed at accept for the pending limits.
fn refuse_busy(inner: &Inner, peer: SocketAddr, reason: String) {
    inner.refused_busy.fetch_add(1, Ordering::Relaxed);
    let message = format!("Hub: refused connection from {peer}: {reason}");
    if inner.stranger_log.allow() {
        log::warn!("{message}");
    } else {
        log::debug!("{message}");
    }
}

/// Logs and counts a failed handshake from a connection that isn't (yet) tied to a node.
fn stranger(inner: &Inner, peer: SocketAddr, reason: String) {
    inner.failed_handshakes.fetch_add(1, Ordering::Relaxed);
    let message = format!("Hub: refused connection from {peer}: {reason}");
    if inner.stranger_log.allow() {
        log::warn!("{message}");
    } else {
        log::debug!("{message}");
    }
}

/// `Shutdown` with a redirect, then close.
async fn reply_redirect(mut writer: BoxedWriter, redirect: Redirect) {
    let frame = encode_message(&Shutdown {
        reason: redirect.reason,
        redirect: Some(flwrs_plugin::schema::protocol::Redirect {
            hubs: redirect
                .hubs
                .into_iter()
                .map(|(host, port)| flwrs_plugin::schema::protocol::HubAddress {
                    host,
                    port: u32::from(port),
                })
                .collect(),
        }),
    });
    let _ = write_and_flush(&mut writer, &frame).await;
    let _ = writer.shutdown().await;
}

async fn reply_and_close(mut writer: BoxedWriter, reason: &str) {
    let frame = encode_message(&Shutdown {
        reason: reason.into(),
        ..Default::default()
    });
    let _ = write_and_flush(&mut writer, &frame).await;
    let _ = writer.shutdown().await;
}

async fn write_and_flush(writer: &mut BoxedWriter, frame: &[u8]) -> std::io::Result<()> {
    writer.write_all(frame).await?;
    writer.flush().await
}

/// Writes queued frames, a PING every heartbeat interval, and the watched
/// live channels when they change (the newest list only, so it takes no room
/// in the queue and can't be held up by it).
/// Tells a plugin with SLOTS what its scene's slots become, as they change
/// (under the seq lock, so a claim goes before the events of its slots, and
/// a release after them).
async fn watch_slots(conn: ConnHandle) {
    let Some(slots) = &conn.shared.slots else {
        return;
    };
    let mut changes = slots.scene.subscribe();
    loop {
        tokio::select! {
            _ = conn.close.cancelled() => return,
            changed = changes.changed() => if changed.is_err() { return },
        }
        let _seqs = conn.shared.seqs.lock().await;
        let frames = slots.catch_up();
        if !frames.is_empty() && conn.out.send(frames).await.is_err() {
            return;
        }
    }
}

/// `TRACE_CONTROL`: what a producer is told of recording its new traces.
fn trace_control(sample_rate: f64) -> Vec<u8> {
    encode_message(&TraceControl {
        sample_rate,
        continue_traces: traces::tracer().is_some_and(|t| t.continue_traces),
    })
}

#[allow(clippy::too_many_arguments)]
async fn write_frames(
    mut writer: BoxedWriter,
    mut frames: mpsc::Receiver<Vec<u8>>,
    close: CancellationToken,
    failed: CancellationToken,
    heartbeat: Option<Duration>,
    shared: Arc<ConnShared>,
    mut watched: Option<watch::Receiver<BTreeSet<String>>>,
    mut rates: Option<watch::Receiver<f64>>,
) {
    let mut ticker = heartbeat.map(|interval| {
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker
    });
    let mut nonce = 0u64;
    loop {
        let tick = async {
            match ticker.as_mut() {
                Some(ticker) => ticker.tick().await,
                None => std::future::pending().await,
            }
        };
        let live = async {
            match watched.as_mut() {
                Some(rx) => rx.changed().await.is_ok(),
                None => std::future::pending().await,
            }
        };
        let rate = async {
            match rates.as_mut() {
                Some(rx) => rx.changed().await.is_ok(),
                None => std::future::pending().await,
            }
        };
        let frame = tokio::select! {
            _ = close.cancelled() => break,
            open = rate => {
                let Some(rx) = rates.as_mut().filter(|_| open) else {
                    rates = None;
                    continue;
                };
                trace_control(*rx.borrow_and_update())
            }
            open = live => {
                let Some(rx) = watched.as_mut().filter(|_| open) else {
                    watched = None;
                    continue;
                };
                let channels = rx.borrow_and_update().iter().cloned().collect();
                encode_message(&LiveFeedControl { channels })
            }
            frame = frames.recv() => match frame {
                Some(mut frame) => {
                    // What else is waiting goes with it, in one write.
                    while frame.len() < WRITE_BATCH
                        && let Ok(next) = frames.try_recv()
                    {
                        frame.extend_from_slice(&next);
                    }
                    frame
                }
                None => break,
            },
            _ = tick => {
                nonce += 1;
                // Noted before it's written, so even an instant answer matches.
                let horizon = heartbeat.unwrap_or_default() * MISSED_HEARTBEATS;
                shared.pings.sent(nonce, std::time::Instant::now(), horizon);
                encode_message(&Ping { nonce })
            }
        };
        if write_and_flush(&mut writer, &frame).await.is_err() {
            failed.cancel();
            return;
        }
    }
    let _ = writer.shutdown().await;
}

fn log_plugin_record(tag: &str, node_id: &str, event: LogEvent) {
    let details = format_details(&event.details);
    let level = match event.level() {
        LogLevel::Trace => log::Level::Trace,
        LogLevel::Debug => log::Level::Debug,
        LogLevel::Info => log::Level::Info,
        LogLevel::Warn => log::Level::Warn,
        LogLevel::Error => log::Level::Error,
        LogLevel::Undefined => {
            log::warn!("{tag} (log level missing) {}{details}", event.message);
            log::Level::Warn
        }
    };
    if event.level() != LogLevel::Undefined {
        log::log!(level, "{tag} {}{details}", event.message);
    }
    crate::modules::node_logs::push(
        node_id,
        level,
        crate::modules::node_logs::Source::Plugin,
        event.message,
        details_map(&event.details),
    );
}

fn log_plugin_error(tag: &str, node_id: &str, event: ErrorEvent) {
    log::error!(
        "{tag} plugin error: {}{}",
        event.message,
        format_details(&event.details)
    );
    crate::modules::node_logs::push(
        node_id,
        log::Level::Error,
        crate::modules::node_logs::Source::Error,
        event.message,
        details_map(&event.details),
    );
}

/// The details as text, for the node's log book.
fn details_map(fields: &[Field]) -> std::collections::BTreeMap<String, String> {
    fields
        .iter()
        .map(|f| {
            let text = match f.value.as_ref().and_then(|v| v.value.as_ref()) {
                Some(Value::String(s)) => s.clone(),
                Some(other) => format!("{other:?}"),
                None => "null".into(),
            };
            (f.key.clone(), text)
        })
        .collect()
}

/// ` {k=v, …}`, or nothing without details.
fn format_details(fields: &[Field]) -> String {
    if fields.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = fields
        .iter()
        .map(|f| match f.value.as_ref().and_then(|v| v.value.as_ref()) {
            Some(Value::String(s)) => format!("{}={s}", f.key),
            Some(other) => format!("{}={other:?}", f.key),
            None => format!("{}=null", f.key),
        })
        .collect();
    format!(" {{{}}}", parts.join(", "))
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn token_comparison() {
        assert!(tokens_match("secret-token", "secret-token"));
        assert!(!tokens_match("secret-token", "secret-tokeX"));
        assert!(!tokens_match("secret-token", "secret-token-longer"));
        assert!(!tokens_match("secret-token", ""));
        assert!(!tokens_match("", ""));
    }

    #[test]
    fn input_memory_keeps_unacked_and_recent_inputs() {
        let meta = |id: &str| EventMetadata {
            event_id: id.into(),
            ..Default::default()
        };
        let mut memory = InputMemory::default();
        for seq in 1..=(INPUT_MEMORY as u64 + 10) {
            memory.insert(seq, meta(&seq.to_string()), true);
        }
        // The oldest fell out of the ring but is still unacked.
        assert_eq!(memory.get(1).unwrap().event_id, "1");
        memory.acked(5, &[]);
        assert!(memory.get(1).is_none());
        assert_eq!(memory.get(11).unwrap().event_id, "11"); // still recent
        assert!(memory.get(INPUT_MEMORY as u64 + 11).is_none());
    }

    #[test]
    fn credit_is_granted_back_in_batches() {
        let credit = Credits::new(8, None);
        credit.test_set(1, 1);
        // 1 of 8 back, 7 left: wait for more.
        assert_eq!(credit.take_grant(), None);
        credit.test_set(2, 1);
        assert_eq!(credit.take_grant(), Some(2));
        // None left: grant even a single one.
        credit.test_set(1, 10);
        assert_eq!(credit.take_grant(), Some(1));
    }

    #[test]
    fn negotiation() {
        let config = HubConfig::default();
        let init = |caps: Vec<Capability>, max_unacked| InitInfo {
            instance_id: String::new(),
            plugin_version: String::new(),
            plugin_type: None,
            token: String::new(),
            in_schema: None,
            out_schema: None,
            min_protocol_version: 2,
            max_protocol_version: 2,
            capabilities: caps,
            max_unacked,
            max_unacked_bytes: 0,
            event_log_text_search: false,
            state_options: Default::default(),
        };
        let both = vec![Capability::Acks, Capability::Credits];
        let sink = negotiate(
            &config,
            PluginType::Sink,
            &init(both.clone(), 0),
            &Flow::default(),
        );
        assert_eq!(
            (sink.acks, sink.credits, sink.max_unacked),
            (true, false, 64)
        );
        let source = negotiate(
            &config,
            PluginType::Source,
            &init(both.clone(), 5),
            &Flow::default(),
        );
        assert_eq!(
            (source.acks, source.credits, source.max_unacked),
            (true, true, 0)
        );
        let transform = negotiate(
            &config,
            PluginType::Transform,
            &init(both, 100_000),
            &Flow::default(),
        );
        assert_eq!(transform.max_unacked, 1024);
        let plain = negotiate(
            &config,
            PluginType::Transform,
            &init(vec![], 8),
            &Flow::default(),
        );
        assert_eq!(plain, Negotiated::default());
    }
}

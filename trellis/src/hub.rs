//! The fake hub: starts the plugin, accepts its connections and speaks the
//! hub's side of the protocol. Shared by `audit`, `test` and `bench`.

use crate::target::Target;
use flwrs_plugin::plugin::frame::{
    Frame, FrameError, PROTOCOL_VERSION, WireMessage, encode_frame, encode_message, read_frame,
};
use flwrs_plugin::schema::payload::PluginPayload;
use flwrs_plugin::schema::protocol::{
    Event, EventMetadata, FrameHeader, Initialize, InitializeResponse, Ping, Release, Reserve,
    ReserveResult, Resource, Span, SpanContext, Spans, TraceControl,
    capability::Enum as Capability, msg_code::Enum as MsgCode, span_kind,
};
use prost::Message;
use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

/// The instance id the plugin is started with.
pub const INSTANCE_ID: &str = "trellis-node";

/// The fake hub with the plugin running against it.
pub(crate) struct Fixture {
    pub target: Target,
    pub listener: TcpListener,
    /// `None` for an in-process peer (bench calibration).
    pub child: Option<Child>,
    pub token: String,
    /// When the current process was started.
    pub spawned: Instant,
    /// The node's state, when it keeps it on the server (`STATE`): kept
    /// across the plugin's restarts.
    pub state: Arc<parking_lot::Mutex<crate::state::MemState>>,
    /// The ownership epoch accepted connections get (`InitializeResponse.fence`;
    /// 0 = no fencing, as on a single server).
    pub fence: u64,
    /// Blobs (`BLOB_REF`): kept across the plugin's restarts.
    pub blobs: Arc<parking_lot::Mutex<crate::blobs::MemBlobs>>,
    /// With `BLOB_REF`: the event size limit accepted connections get, with
    /// the blob fallback allowed (`None`: no limit, no fallback).
    pub blob_limit: Option<u64>,
    /// Every event it sends belongs to a recorded trace ([`TRACE`]), and
    /// producers are told to record every trace.
    pub tracing: bool,
    /// The spans the plugin sent (`TRACING`), across its connections.
    pub spans: Arc<parking_lot::Mutex<Vec<Span>>>,
}

/// The trace the fake hub's events belong to, when it traces.
pub const TRACE: u128 = 0x4bf92f3577b34da6a3ce929d0e0e4736;

/// What's wrong with a span a plugin sent, if anything.
pub(crate) fn span_problem(span: &Span) -> Option<&'static str> {
    Some(match span {
        s if s.trace_id.len() != 16 || s.trace_id.iter().all(|b| *b == 0) => {
            "its trace_id isn't 16 bytes, not all zero"
        }
        s if s.span_id == 0 => "it has no span_id",
        s if s.name.is_empty() => "it has no name",
        s if s.kind() == span_kind::Enum::Undefined => "it has no kind",
        s => match (&s.start_time, &s.finish_time) {
            (Some(a), Some(b)) if (a.seconds, a.nanos) <= (b.seconds, b.nanos) => return None,
            (Some(_), Some(_)) => "it finishes before it starts",
            _ => "it has no start_time or no finish_time",
        },
    })
}

impl Fixture {
    pub async fn start(target: &Target) -> Result<Self, String> {
        let (host, port) = match &target.remote {
            Some(r) => (r.bind_host().trim_matches(['[', ']']).to_string(), r.port),
            None => ("127.0.0.1".to_string(), 0),
        };
        let listener = TcpListener::bind((host.as_str(), port))
            .await
            .map_err(|e| format!("fake hub on {host}:{port}: {e}"))?;
        let token = target
            .remote
            .as_ref()
            .and_then(|r| r.token.clone())
            .unwrap_or_else(random_token);
        let child = spawn(target, &listener, &token)?;
        Ok(Self {
            target: target.clone(),
            listener,
            child: Some(child),
            token,
            spawned: Instant::now(),
            state: Default::default(),
            fence: 0,
            blobs: Default::default(),
            blob_limit: None,
            tracing: false,
            spans: Default::default(),
        })
    }

    /// The fake hub alone: something in this process connects to [`Self::port`].
    pub async fn without_process(target: &Target) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("fake hub: {e}"))?;
        Ok(Self {
            target: target.clone(),
            listener,
            child: None,
            token: String::new(),
            spawned: Instant::now(),
            state: Default::default(),
            fence: 0,
            blobs: Default::default(),
            blob_limit: None,
            tracing: false,
            spans: Default::default(),
        })
    }

    pub fn port(&self) -> u16 {
        self.listener.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    /// Kills the plugin and starts it again (same hub, same token). A
    /// remote one: its `stop` command, then `start` again.
    pub async fn restart(&mut self) -> Result<(), String> {
        if let Some(child) = &mut self.child {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        self.remote_stop().await?;
        self.child = Some(spawn(&self.target, &self.listener, &self.token)?);
        self.spawned = Instant::now();
        Ok(())
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().and_then(Child::id)
    }

    /// The plugin's next connection.
    pub async fn accept(&self, wait: Duration) -> Result<Conn, String> {
        match tokio::time::timeout(wait, self.listener.accept()).await {
            Ok(Ok((stream, _))) => Ok(Conn::from_stream(stream)),
            Ok(Err(e)) => Err(format!("accept: {e}")),
            Err(_) => Err(format!(
                "the plugin didn't connect within {} s",
                wait.as_secs()
            )),
        }
    }

    /// Accepts a connection and reads its Initialize (the first frame).
    pub async fn handshake(&self) -> Result<(Conn, Initialize), String> {
        let mut conn = self.accept(Duration::from_secs(10)).await?;
        let first = conn
            .reader
            .frame(Duration::from_secs(10))
            .await?
            .ok_or("the plugin closed the connection before Initialize")?;
        if first.code() != MsgCode::Initialize {
            return Err(format!(
                "the first frame is {:?}, not Initialize",
                first.code()
            ));
        }
        let init = decode::<Initialize>(&first)?;
        Ok((conn, init))
    }

    /// Handshake, then accept it with every capability it offered.
    pub async fn accepted(&self) -> Result<(Conn, Initialize, Negotiated), String> {
        self.accepted_with(&[]).await
    }

    /// [`Fixture::accepted`], also enabling `extra` capabilities the plugin
    /// offered (e.g. `EVENT_LOG`, which only its case enables).
    pub async fn accepted_with(
        &self,
        extra: &[Capability],
    ) -> Result<(Conn, Initialize, Negotiated), String> {
        self.accepted_as(extra, true).await
    }

    /// [`Fixture::accepted_with`]; `reservations`: whether the hub's own
    /// services are enabled when offered: `RESERVATIONS` (every request
    /// granted) and, for a node keeping its state on the server, `STATE`
    /// (answered from [`Fixture::state`]); see [`ConnReader`].
    pub async fn accepted_as(
        &self,
        extra: &[Capability],
        reservations: bool,
    ) -> Result<(Conn, Initialize, Negotiated), String> {
        let (mut conn, init) = self.handshake().await?;
        let has = |c: Capability| init.capabilities.contains(&(c as i32));
        let negotiated = Negotiated {
            acks: has(Capability::Acks),
            credits: has(Capability::Credits) && self.target.produces(),
            max_unacked: if init.max_unacked == 0 {
                64
            } else {
                init.max_unacked.min(1024)
            },
        };
        let mut caps = vec![];
        if negotiated.acks {
            caps.push(Capability::Acks as i32);
        }
        if negotiated.credits {
            caps.push(Capability::Credits as i32);
        }
        caps.extend(extra.iter().filter(|c| has(**c)).map(|c| *c as i32));
        if reservations && has(Capability::Reservations) {
            caps.push(Capability::Reservations as i32);
            conn.reader.grants = true;
        }
        if reservations && has(Capability::State) && self.target.keeps_state_on_server() {
            caps.push(Capability::State as i32);
            conn.reader.state = Some((self.state.clone(), init.state.unwrap_or_default()));
        }
        let blobs = reservations && has(Capability::BlobRef);
        if blobs {
            caps.push(Capability::BlobRef as i32);
            conn.reader.blobs = Some(self.blobs.clone());
            conn.writer.blobs = Some(self.blobs.clone());
        }
        let tracing = has(Capability::Tracing)
            && (reservations && self.tracing || extra.contains(&Capability::Tracing));
        if tracing {
            if !extra.contains(&Capability::Tracing) {
                caps.push(Capability::Tracing as i32);
            }
            conn.reader.spans = Some(self.spans.clone());
        }
        conn.writer.tracing = self.tracing;
        conn.writer
            .send(&InitializeResponse {
                protocol_version: PROTOCOL_VERSION,
                capabilities: caps,
                heartbeat_interval_ms: 0,
                max_unacked: if negotiated.acks && self.target.consumes() {
                    negotiated.max_unacked
                } else {
                    0
                },
                fence: self.fence,
                max_unacked_bytes: 0,
                max_event_bytes: self.blob_limit.filter(|_| blobs).unwrap_or(0),
                blob_fallback: blobs && self.blob_limit.is_some(),
            })
            .await?;
        if tracing && self.target.produces() {
            conn.writer
                .send(&TraceControl {
                    sample_rate: 1.0,
                    continue_traces: true,
                })
                .await?;
        }
        Ok((conn, init, negotiated))
    }

    /// Whether the plugin's process exits within `wait`. A remote plugin's
    /// process can't be watched from here: the cases check its connection.
    pub async fn exits(&mut self, wait: Duration) -> bool {
        if self.target.launched_remotely() {
            return true;
        }
        match &mut self.child {
            Some(child) => tokio::time::timeout(wait, child.wait()).await.is_ok(),
            None => true,
        }
    }

    pub async fn stop(mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        if let Err(e) = self.remote_stop().await {
            eprintln!("remote stop: {e}");
        }
    }

    /// A remote plugin's `stop` command, if it has one.
    async fn remote_stop(&self) -> Result<(), String> {
        let Some(remote) = self.target.remote.as_ref().filter(|r| !r.stop.is_empty()) else {
            return Ok(());
        };
        let argv = remote.command(
            &remote.stop,
            self.port(),
            self.target.instance_id(),
            &self.token,
        );
        match tokio::time::timeout(
            Duration::from_secs(60),
            crate::stimulus::run_command(&argv, &remote.dir, self.port()),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(format!("{} didn't finish within 60 s", argv.join(" "))),
        }
    }
}

fn spawn(target: &Target, listener: &TcpListener, token: &str) -> Result<Child, String> {
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let output = || {
        if target.show_output {
            Stdio::inherit()
        } else {
            Stdio::null()
        }
    };
    if let Some(remote) = target.remote.as_ref().filter(|r| !r.start.is_empty()) {
        let argv = remote.command(&remote.start, port, target.instance_id(), token);
        let (program, args) = argv
            .split_first()
            .ok_or("[remote] start is empty: give the command that makes the plugin connect")?;
        return Command::new(program)
            .args(args)
            .current_dir(&remote.dir)
            .env("FLWRS_TOKEN", token)
            .stdin(Stdio::null())
            .stdout(output())
            .stderr(output())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("couldn't run {program}: {e}"));
    }
    if target.program.as_os_str().is_empty() {
        return Err(
            "a remote plugin definition has no executable: give [remote] start in trellis.toml (commands that make the plugin connect), or a local stand-in (--executable, Target::with_executable)"
                .into(),
        );
    }
    Command::new(&target.program)
        .args([
            "--id",
            target.instance_id(),
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--log-level",
            "debug",
        ])
        .args(target.argv())
        .current_dir(target.workdir())
        .env("FLWRS_TOKEN", token)
        .envs(target.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(output())
        .stderr(output())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("couldn't start {}: {e}", target.program.display()))
}

/// What the handshake settled.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Negotiated {
    pub acks: bool,
    pub credits: bool,
    pub max_unacked: u32,
}

/// A connection from the plugin, as two halves (`bench` reads and writes
/// from separate tasks).
pub(crate) struct Conn {
    pub reader: ConnReader,
    pub writer: ConnWriter,
}

impl Conn {
    pub(crate) fn from_stream(stream: TcpStream) -> Self {
        let _ = stream.set_nodelay(true);
        let (reader, writer) = stream.into_split();
        let writer = Arc::new(Mutex::new(writer));
        Self {
            reader: ConnReader {
                stream: reader,
                early: VecDeque::new(),
                writer: writer.clone(),
                grants: false,
                reserved: vec![],
                state: None,
                blobs: None,
                spans: None,
            },
            writer: ConnWriter {
                stream: writer,
                blobs: None,
                tracing: false,
                next_seq: 1,
            },
        }
    }

    /// Waits until the plugin has taken what was sent to it so far (its
    /// acceptance): it answers a PING only after that. A stimulus before it
    /// may find a server that still refuses requests, not being connected yet.
    pub(crate) async fn settled(&mut self) -> Result<(), String> {
        const NONCE: u64 = 0x5e77_1ed0;
        const WAIT: Duration = Duration::from_secs(10);
        self.writer.send(&Ping { nonce: NONCE }).await?;
        let mut early = VecDeque::new();
        let pong = async {
            loop {
                match self.reader.read().await? {
                    Some(frame) if frame.code() == MsgCode::Pong => return Ok(()),
                    Some(frame) => early.push_back(frame),
                    None => return Err("the plugin closed the connection".to_string()),
                }
            }
        };
        tokio::time::timeout(WAIT, pong)
            .await
            .unwrap_or_else(|_| Err(format!("no PONG within {} s", WAIT.as_secs())))?;
        self.reader.early = early;
        Ok(())
    }
}

/// The reading half. With `RESERVATIONS` enabled it answers the plugin's
/// reservations itself (every request granted, kept in `reserved`), so they
/// never reach a case, test or benchmark.
pub(crate) struct ConnReader {
    stream: OwnedReadHalf,
    /// Frames that came while waiting for a PONG ([`Conn::settled`]), read first.
    early: VecDeque<Frame>,
    /// Shared with the writer, for the grants.
    writer: Arc<Mutex<OwnedWriteHalf>>,
    grants: bool,
    /// What the plugin holds (requested, not released).
    pub reserved: Vec<Resource>,
    /// With `STATE` enabled: the store that answers its requests, and how
    /// the plugin asked its outbox to be kept.
    state: Option<(
        Arc<parking_lot::Mutex<crate::state::MemState>>,
        flwrs_plugin::schema::protocol::StateOptions,
    )>,
    /// With `BLOB_REF` enabled: the store that answers its blob requests and
    /// reads its blob events back.
    blobs: Option<Arc<parking_lot::Mutex<crate::blobs::MemBlobs>>>,
    /// With `TRACING` enabled: where the plugin's spans go.
    spans: Option<Arc<parking_lot::Mutex<Vec<Span>>>>,
}

pub(crate) struct ConnWriter {
    stream: Arc<Mutex<OwnedWriteHalf>>,
    /// With `BLOB_REF` enabled: where blob values of payloads it sends are
    /// stored first ([`crate::blobs::MemBlobs::stage`]).
    blobs: Option<Arc<parking_lot::Mutex<crate::blobs::MemBlobs>>>,
    /// The events it sends are of a recorded trace.
    pub tracing: bool,
    /// Next seq for an event the fake hub sends.
    next_seq: u64,
}

impl ConnWriter {
    pub async fn send<M: WireMessage>(&mut self, msg: &M) -> Result<(), String> {
        self.raw(&encode_message(msg)).await
    }

    pub async fn raw(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.stream
            .lock()
            .await
            .write_all(bytes)
            .await
            .map_err(|e| format!("writing to the plugin: {e}"))
    }

    /// Closes the connection from the hub's side (the plugin sees it end).
    pub async fn close(&mut self) {
        let _ = self.stream.lock().await.shutdown().await;
    }

    /// The seq of the last event sent (0: none yet).
    pub fn last_seq(&self) -> u64 {
        self.next_seq - 1
    }

    /// Sends an event; returns its seq.
    pub async fn send_event(
        &mut self,
        payload: PluginPayload,
        event_id: &str,
        attempt: u32,
    ) -> Result<u64, String> {
        let frame = self.event_frame(payload, event_id, attempt);
        self.raw(&frame.1).await?;
        Ok(frame.0)
    }

    /// Sends an event as a blob (`BLOB_REF`): its body kept in `blobs`, the
    /// frame naming it. Returns its seq.
    pub(crate) async fn send_blob_event(
        &mut self,
        payload: PluginPayload,
        event_id: &str,
        blobs: &parking_lot::Mutex<crate::blobs::MemBlobs>,
    ) -> Result<u64, String> {
        let (seq, mut header, body) = self.event_parts(payload, event_id, 1);
        let blob = blobs.lock().put(body);
        header.blob = true;
        self.raw(&encode_frame(&header, &blob.encode_to_vec()))
            .await?;
        Ok(seq)
    }

    /// An encoded event frame with the next seq, for sending later.
    pub fn event_frame(
        &mut self,
        payload: PluginPayload,
        event_id: &str,
        attempt: u32,
    ) -> (u64, Vec<u8>) {
        let (seq, header, body) = self.event_parts(payload, event_id, attempt);
        (seq, encode_frame(&header, &body))
    }

    /// An event's header (with the next seq) and body.
    fn event_parts(
        &mut self,
        payload: PluginPayload,
        event_id: &str,
        attempt: u32,
    ) -> (u64, FrameHeader, Vec<u8>) {
        let mut payload = payload;
        if let Some(blobs) = &self.blobs {
            blobs.lock().stage(&mut payload);
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        let header = FrameHeader {
            code: MsgCode::Event as i32,
            seq,
            metadata: Some(EventMetadata {
                event_id: event_id.to_string(),
                trace_id: format!("trace-{event_id}"),
                hops: 1,
                origin_node_id: "trellis-source".into(),
                create_time: None,
                ..Default::default()
            }),
            attempt,
            // Its delivery's span id: the seq does.
            span: self.tracing.then(|| SpanContext {
                trace_id: TRACE.to_be_bytes().to_vec(),
                span_id: seq,
            }),
            ..Default::default()
        };
        let body = Event {
            payload: Some(payload),
        }
        .encode_to_vec();
        (seq, header, body)
    }
}

impl ConnReader {
    /// The next frame, however long it takes; `None` if the plugin closed
    /// the connection.
    pub(crate) async fn read(&mut self) -> Result<Option<Frame>, String> {
        if let Some(frame) = self.early.pop_front() {
            return Ok(Some(frame));
        }
        loop {
            let frame = read_frame(&mut self.stream)
                .await
                .map_err(|e| format!("invalid frame from the plugin: {e}"))?;
            match frame {
                Some(frame) if self.state.is_some() && crate::state::is_request(frame.code()) => {
                    let (store, options) = self.state.as_ref().expect("checked");
                    let answer = store.lock().answer(&frame, options)?;
                    self.writer
                        .lock()
                        .await
                        .write_all(&encode_message(&answer))
                        .await
                        .map_err(|e| format!("writing to the plugin: {e}"))?;
                }
                Some(frame)
                    if self.blobs.is_some() && crate::blobs::MemBlobs::is_request(frame.code()) =>
                {
                    let answer = self
                        .blobs
                        .as_ref()
                        .expect("checked")
                        .lock()
                        .answer(&frame)?;
                    if let Some(answer) = answer {
                        self.writer
                            .lock()
                            .await
                            .write_all(&answer)
                            .await
                            .map_err(|e| format!("writing to the plugin: {e}"))?;
                    }
                }
                Some(frame) if frame.code() == MsgCode::Event && frame.header.blob => {
                    let Some(blobs) = &self.blobs else {
                        return Err("a blob event without BLOB_REF".into());
                    };
                    return blobs.lock().resolve(frame).map(Some);
                }
                Some(frame) if frame.code() == MsgCode::Spans => {
                    let Some(spans) = &self.spans else {
                        return Err("SPANS, though the hub didn't enable TRACING".into());
                    };
                    let sent = decode::<Spans>(&frame)?;
                    if let Some(why) = sent.spans.iter().find_map(span_problem) {
                        return Err(format!("an invalid span: {why}"));
                    }
                    spans.lock().extend(sent.spans);
                }
                Some(frame) if self.grants && frame.code() == MsgCode::Reserve => {
                    self.grant(decode::<Reserve>(&frame)?).await?;
                }
                Some(frame) if self.grants && frame.code() == MsgCode::Release => {
                    let release = decode::<Release>(&frame)?;
                    if release.resources.is_empty() {
                        self.reserved.clear();
                    } else {
                        self.reserved.retain(|r| !release.resources.contains(r));
                    }
                }
                other => return Ok(other),
            }
        }
    }

    async fn grant(&mut self, request: Reserve) -> Result<(), String> {
        if let Some(bad) = request
            .resources
            .iter()
            .find(|r| r.r#type == 0 || r.key.is_empty())
        {
            return Err(format!(
                "RESERVE with a resource without a type or key: {bad:?}"
            ));
        }
        for r in request.resources {
            if !self.reserved.contains(&r) {
                self.reserved.push(r);
            }
        }
        let answer = encode_message(&ReserveResult {
            request_id: request.request_id,
            granted: true,
            ..Default::default()
        });
        self.writer
            .lock()
            .await
            .write_all(&answer)
            .await
            .map_err(|e| format!("writing to the plugin: {e}"))
    }

    /// The next frame that isn't a log or error record, however long it takes.
    pub(crate) async fn read_next(&mut self) -> Result<Option<Frame>, String> {
        loop {
            let Some(frame) = self.read().await? else {
                return Ok(None);
            };
            if !matches!(frame.code(), MsgCode::Log | MsgCode::Error) {
                return Ok(Some(frame));
            }
        }
    }

    /// The next frame; `None` if the plugin closed the connection.
    pub async fn frame(&mut self, wait: Duration) -> Result<Option<Frame>, String> {
        tokio::time::timeout(wait, self.read())
            .await
            .unwrap_or_else(|_| Err(nothing_within(wait)))
    }

    /// The next frame that isn't a log or error record.
    pub async fn next(&mut self, wait: Duration) -> Result<Option<Frame>, String> {
        tokio::time::timeout(wait, self.read_next())
            .await
            .unwrap_or_else(|_| Err(nothing_within(wait)))
    }

    /// Reads until the plugin closes the connection.
    pub async fn closed(&mut self, wait: Duration) -> Result<(), String> {
        let until_closed = async {
            // An invalid frame ends the connection too.
            while let Ok(Some(_)) = read_frame(&mut self.stream).await {}
        };
        tokio::time::timeout(wait, until_closed).await.map_err(|_| {
            format!(
                "the plugin kept the connection open for {} s",
                wait.as_secs()
            )
        })
    }
}

fn nothing_within(wait: Duration) -> String {
    format!("nothing from the plugin within {} ms", wait.as_millis())
}

pub(crate) fn decode<M: WireMessage>(frame: &Frame) -> Result<M, String> {
    frame.decode::<M>().map_err(|e| match e {
        FrameError::Decode(e) => format!("undecodable {:?}: {e}", frame.code()),
        other => other.to_string(),
    })
}

fn random_token() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS has random numbers");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

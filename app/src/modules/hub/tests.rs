//! Hub tests: a hand-rolled fake plugin for exact protocol cases, and the real
//! Rust SDK (in a child process, like a real plugin) for the end-to-end ones.

use super::HubConfig;
use super::service::{ExpectedNode, Hub, HubError, HubEvent, NodeAuth, NodeLink, Routed};
use super::wire::DataEvent;
use crate::modules::plugin::manifest::PluginType;
use flwrs_plugin::plugin::core::InboundEvent;
use flwrs_plugin::plugin::frame::{
    Frame, PROTOCOL_VERSION, WireMessage, encode_frame, header, read_frame, write_frame,
    write_message,
};
use flwrs_plugin::schema::payload::{
    Field, FieldDefinition, FieldValue, PluginPayload, SchemaDefinition, field_type,
    field_value::Value,
};
use flwrs_plugin::schema::protocol::{
    Ack, Credit, Event, EventMetadata, Exit, FrameHeader, Initialize, InitializeResponse, LiveFeed,
    LiveFeedControl, LogEvent, Nack, Ping, Pong, Shutdown, capability::Enum as Capability,
    exit_code, msg_code::Enum as MsgCode, plugin_type::Enum as PbPluginType,
};
use prost::Message;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

pub(super) const TOKEN: &str = "a-sufficiently-long-token";
const WAIT: Duration = Duration::from_secs(5);

fn text_schema(key: &str) -> SchemaDefinition {
    SchemaDefinition {
        fields: vec![FieldDefinition {
            key: key.into(),
            r#type: field_type::Enum::String as i32,
            ..Default::default()
        }],
    }
}

fn text_payload(text: &str) -> PluginPayload {
    PluginPayload {
        fields: vec![Field {
            key: "text".into(),
            value: Some(FieldValue {
                value: Some(Value::String(text.into())),
            }),
        }],
    }
}

pub(super) fn expected(node_id: &str, plugin_type: PluginType) -> ExpectedNode {
    let (in_schema, out_schema) = match plugin_type {
        PluginType::Source => (None, Some(text_schema("text"))),
        PluginType::Sink => (Some(text_schema("text")), None),
        PluginType::Transform => (Some(text_schema("text")), Some(text_schema("text"))),
    };
    ExpectedNode {
        scene_id: "scene-1".into(),
        node_id: node_id.into(),
        instance_id: node_id.into(),
        plugin_id: "test-plugin".into(),
        plugin_type,
        plugin_version: "1.0.0".into(),
        in_schema,
        out_schema,
        auth: NodeAuth::local(TOKEN.into()),
        max_event_bytes: None,
        flow: Default::default(),
        scope: crate::modules::reservations::Scope::Local {
            node_dir: std::env::temp_dir().join("flwrs-hub-tests").join(node_id),
        },
        state: None,
        slots: None,
        tracer: None,
        filter_key: Default::default(),
        replicated: false,
        needs_slots: false,
        blob_fallback: false,
        local: true,
    }
}

pub(super) struct TestHub {
    pub hub: Hub,
    pub stop: CancellationToken,
}

impl Drop for TestHub {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

pub(super) async fn start_hub(config: HubConfig) -> TestHub {
    let hub = Hub::bind(config).await.unwrap();
    let stop = CancellationToken::new();
    let running = hub.clone();
    let token = stop.clone();
    tokio::spawn(async move { running.run(token).await });
    TestHub { hub, stop }
}

pub(super) fn config() -> HubConfig {
    HubConfig {
        handshake_timeout_ms: 300,
        // No pings unless a test wants them (they'd interleave with frames).
        heartbeat_interval_ms: 0,
        credit_window: 4,
        ..HubConfig::default()
    }
}

pub(super) async fn next(link: &mut NodeLink) -> HubEvent {
    tokio::time::timeout(WAIT, link.recv())
        .await
        .expect("timed out waiting for a hub event")
        .expect("link closed")
}

pub(super) async fn assert_quiet(link: &mut NodeLink) {
    let quiet = tokio::time::timeout(Duration::from_millis(200), link.recv()).await;
    assert!(quiet.is_err(), "unexpected event: {quiet:?}");
}

pub(super) fn init(plugin_type: PbPluginType, id: &str, token: &str) -> Initialize {
    let schema = Some(text_schema("text"));
    let (in_schema, out_schema) = match plugin_type {
        PbPluginType::Source => (None, schema),
        PbPluginType::Sink => (schema, None),
        _ => (schema.clone(), schema),
    };
    Initialize {
        instance_id: id.into(),
        plugin_version: "1.0.0".into(),
        plugin_type: plugin_type as i32,
        token: token.into(),
        in_schema,
        out_schema,
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        capabilities: vec![],
        max_unacked: 0,
        max_unacked_bytes: 0,
        event_log: None,
        state: None,
    }
}

fn sink_init(id: &str, token: &str) -> Initialize {
    init(PbPluginType::Sink, id, token)
}

fn with_caps(mut init: Initialize, caps: &[Capability]) -> Initialize {
    init.capabilities = caps.iter().map(|c| *c as i32).collect();
    init
}

/// A byte stream to the hub: plain TCP, or TLS.
pub(super) trait Io: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> Io for T {}

/// A plugin speaking raw frames.
pub(super) struct FakePlugin {
    pub stream: Box<dyn Io>,
    next_seq: u64,
}

impl FakePlugin {
    pub(super) async fn connect(hub: &Hub) -> Self {
        Self::over(Box::new(
            TcpStream::connect(hub.local_addr()).await.unwrap(),
        ))
    }

    pub(super) fn over(stream: Box<dyn Io>) -> Self {
        Self {
            stream,
            next_seq: 1,
        }
    }

    pub(super) async fn send<M: WireMessage>(&mut self, msg: &M) {
        write_message(&mut self.stream, msg).await.unwrap();
    }

    pub(super) async fn send_raw(&mut self, header: &FrameHeader, body: &[u8]) {
        write_frame(&mut self.stream, header, body).await.unwrap();
    }

    /// An EVENT with the next seq.
    pub(super) async fn send_event(&mut self, payload: PluginPayload, input_seq: u64) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        let header = FrameHeader {
            code: MsgCode::Event as i32,
            seq,
            input_seq,
            ..Default::default()
        };
        let body = Event {
            payload: Some(payload),
        }
        .encode_to_vec();
        self.send_raw(&header, &body).await;
        seq
    }

    pub(super) async fn recv(&mut self) -> Option<Frame> {
        tokio::time::timeout(WAIT, read_frame(&mut self.stream))
            .await
            .expect("timed out waiting for the hub")
            .ok()
            .flatten()
    }

    pub(super) async fn recv_msg<M: WireMessage>(&mut self) -> M {
        let frame = self.recv().await.expect("hub closed the connection");
        frame
            .decode()
            .unwrap_or_else(|e| panic!("expected {:?}: {e} ({frame:?})", M::CODE))
    }

    pub(super) async fn expect_closed(&mut self) {
        while self.recv().await.is_some() {}
    }

    pub(super) async fn expect_shutdown(&mut self) -> String {
        let shutdown: Shutdown = self.recv_msg().await;
        self.expect_closed().await;
        shutdown.reason
    }
}

/// Connects a plugin with valid credentials and checks it's accepted.
async fn connected(
    hub: &Hub,
    link: &mut NodeLink,
    init: Initialize,
) -> (FakePlugin, u64, InitializeResponse) {
    let mut plugin = FakePlugin::connect(hub).await;
    plugin.send(&init).await;
    let response: InitializeResponse = plugin.recv_msg().await;
    assert_eq!(response.protocol_version, PROTOCOL_VERSION);
    match next(link).await {
        HubEvent::Connected { conn_id, .. } => (plugin, conn_id, response),
        other => panic!("expected Connected, got {other:?}"),
    }
}

async fn connected_sink(hub: &Hub, link: &mut NodeLink) -> (FakePlugin, u64) {
    let (plugin, conn_id, _) = connected(hub, link, sink_init("sink", TOKEN)).await;
    (plugin, conn_id)
}

fn data(text: &str, metadata: Option<EventMetadata>) -> DataEvent {
    DataEvent {
        metadata,
        attempt: 1,
        ..DataEvent::from_payload(text_payload(text))
    }
}

// --- handshake ---

#[tokio::test]
async fn accepts_a_valid_plugin_and_relays_both_directions() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("sink", PluginType::Sink));
    assert!(!link.is_connected());
    let (mut plugin, conn_id) = connected_sink(&hub.hub, &mut link).await;
    assert!(link.is_connected());

    let metadata = EventMetadata {
        trace_id: "t".into(),
        hops: 1,
        ..Default::default()
    };
    let sender = link.sender();
    let (id, seq) = sender
        .send_event(&data("hi", Some(metadata.clone())))
        .await
        .unwrap();
    assert_eq!((id, seq), (conn_id, 1));
    let frame = plugin.recv().await.unwrap();
    assert_eq!(frame.code(), MsgCode::Event);
    assert_eq!(
        (
            frame.header.seq,
            frame.header.attempt,
            frame.header.metadata.clone()
        ),
        (1, 1, Some(metadata))
    );
    let event: Event = frame.decode().unwrap();
    assert_eq!(event.payload, Some(text_payload("hi")));
    let (_, seq) = sender.send_event(&data("again", None)).await.unwrap();
    assert_eq!(seq, 2, "seqs count up per connection");
    plugin.recv().await.unwrap();

    // Logs are only written to the server log; errors are passed on too
    // (for the scene's error catch nodes).
    plugin
        .send(&LogEvent {
            message: "hello from the plugin".into(),
            ..Default::default()
        })
        .await;
    plugin
        .send(&flwrs_plugin::schema::protocol::ErrorEvent {
            message: "disk full".into(),
            details: vec![],
        })
        .await;
    assert_eq!(
        next(&mut link).await,
        HubEvent::PluginError {
            message: "disk full".into(),
            details: vec![]
        }
    );

    link.shutdown("done").await.unwrap();
    let shutdown: Shutdown = plugin.recv_msg().await;
    assert_eq!(shutdown.reason, "done");
    let exit = Exit {
        code: exit_code::Enum::Ok as i32,
        message: String::new(),
    };
    plugin.send(&exit).await;
    assert_eq!(next(&mut link).await, HubEvent::Exit { conn_id, exit });

    drop(plugin);
    match next(&mut link).await {
        HubEvent::Disconnected {
            conn_id: id,
            reason,
        } => {
            assert_eq!(id, conn_id);
            assert!(reason.contains("closed by the plugin"), "{reason}");
        }
        other => panic!("expected Disconnected, got {other:?}"),
    }
    assert!(!link.is_connected());
    assert_eq!(link.shutdown("").await, Err(HubError::NotConnected));
}

#[tokio::test]
async fn unknown_instance_and_wrong_token_get_shutdown_and_no_event() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("sink", PluginType::Sink));

    for (id, token) in [
        ("nobody", TOKEN),
        ("sink", "wrong-token-wrong-token"),
        ("sink", ""),
    ] {
        let mut plugin = FakePlugin::connect(&hub.hub).await;
        plugin.send(&sink_init(id, token)).await;
        let reason = plugin.expect_shutdown().await;
        // Strangers learn nothing about which part was wrong.
        assert_eq!(
            reason, "unknown instance id or wrong credentials",
            "{id}/{token}"
        );
    }
    assert_quiet(&mut link).await;
}

/// Sends instance `elsewhere` with token `right` to 10.0.0.9:7400 and
/// [fd00::9]:7400; instance `starting` with that token: later.
struct FakeRedirector {
    /// Passes plugins of node `sink` through to this hub.
    to: Option<Hub>,
}

#[async_trait::async_trait]
impl super::service::Redirector for FakeRedirector {
    async fn locate(
        &self,
        init: &crate::modules::hub::wire::InitInfo,
        _: &super::service::Transport,
    ) -> super::service::Located {
        match (init.instance_id.as_str(), init.token.as_str()) {
            ("sink", TOKEN) if self.to.is_some() => {
                super::service::Located::Proxy(super::service::Proxy {
                    instance_id: "b".into(),
                    address: ("127.0.0.1".into(), 1),
                    reason: "runs on b".into(),
                })
            }
            ("elsewhere", "right") => super::service::Located::Redirect(super::service::Redirect {
                hubs: vec![("10.0.0.9".into(), 7400), ("fd00::9".into(), 7400)],
                reason: "runs on b".into(),
            }),
            ("starting", "right") => super::service::Located::Later("starting".into()),
            _ => super::service::Located::Unknown,
        }
    }

    /// A replica of `sink` elsewhere: on the other hub.
    async fn locate_replica(
        &self,
        _: &crate::modules::hub::wire::InitInfo,
        _: &super::service::Transport,
        _: &str,
        _: &str,
    ) -> super::service::Located {
        match &self.to {
            Some(_) => super::service::Located::Proxy(super::service::Proxy {
                instance_id: "b".into(),
                address: ("127.0.0.1".into(), 1),
                reason: "a replica on b".into(),
            }),
            None => super::service::Located::Later("none".into()),
        }
    }

    /// Straight to the other hub, as cluster mode's proxy does over its
    /// channel.
    async fn proxy(
        &self,
        _: super::service::Proxy,
        initialize: Vec<u8>,
        transport: super::service::Transport,
        peer: std::net::SocketAddr,
        reader: super::service::BoxedReader,
        writer: super::service::BoxedWriter,
    ) {
        let transport = super::service::Transport {
            via: Some("a".into()),
            ..transport
        };
        if let Some(to) = &self.to {
            to.serve_relayed(reader, writer, peer, transport, initialize)
                .await;
        }
    }
}

#[tokio::test]
async fn plugins_are_passed_through_to_the_hub_that_runs_their_node() {
    let b = start_hub(config()).await;
    let a = start_hub(config()).await;
    a.hub.set_redirector(std::sync::Arc::new(FakeRedirector {
        to: Some(b.hub.clone()),
    }));
    // B, asked again, would pass it on too: it never does twice.
    b.hub.set_redirector(std::sync::Arc::new(FakeRedirector {
        to: Some(a.hub.clone()),
    }));
    // Not expected on B yet: closed, and nothing reaches A again.
    let mut plugin = FakePlugin::connect(&a.hub).await;
    plugin.send(&sink_init("sink", TOKEN)).await;
    assert!(plugin.recv().await.is_none(), "closed without Shutdown");

    let mut link = b.hub.expect(expected("sink", PluginType::Sink));
    // Through A to B, which accepts it: events flow both ways.
    let (mut plugin, conn_id, _) = {
        let mut plugin = FakePlugin::connect(&a.hub).await;
        plugin.send(&sink_init("sink", TOKEN)).await;
        let response: InitializeResponse = plugin.recv_msg().await;
        assert_eq!(response.protocol_version, PROTOCOL_VERSION);
        match next(&mut link).await {
            HubEvent::Connected { conn_id, .. } => (plugin, conn_id, response),
            other => panic!("expected Connected, got {other:?}"),
        }
    };
    let _ = conn_id;
    link.sender()
        .send_event(&data("hello", None))
        .await
        .unwrap();
    let frame = plugin.recv().await.unwrap();
    assert_eq!(frame.code(), MsgCode::Event);
    // The wrong token: refused, as before.
    let mut stranger = FakePlugin::connect(&a.hub).await;
    stranger.send(&sink_init("sink", "wrong")).await;
    let shutdown: Shutdown = stranger.recv_msg().await;
    assert_eq!(shutdown.reason, "unknown instance id or wrong credentials");
}

#[tokio::test]
async fn a_replicated_nodes_second_plugin_goes_to_another_replica() {
    let b = start_hub(config()).await;
    let a = start_hub(config()).await;
    a.hub.set_redirector(std::sync::Arc::new(FakeRedirector {
        to: Some(b.hub.clone()),
    }));
    b.hub.set_redirector(std::sync::Arc::new(FakeRedirector {
        to: Some(a.hub.clone()),
    }));
    let replica = || ExpectedNode {
        replicated: true,
        ..expected("sink", PluginType::Sink)
    };
    let mut on_a = a.hub.expect(replica());
    let mut on_b = b.hub.expect(replica());
    // The first takes A's replica.
    let (mut first, _) = connected_sink(&a.hub, &mut on_a).await;
    // The second reaches A too (a load balancer), and is passed through to
    // B's replica rather than replacing the first.
    let (mut second, _) = connected_sink(&a.hub, &mut on_b).await;
    assert!(on_a.is_connected() && on_b.is_connected());
    on_a.sender().send_event(&data("to-a", None)).await.unwrap();
    assert_eq!(first.recv().await.unwrap().code(), MsgCode::Event);
    on_b.sender().send_event(&data("to-b", None)).await.unwrap();
    assert_eq!(second.recv().await.unwrap().code(), MsgCode::Event);
    // A third: B's replica is taken too, and it's never passed on twice:
    // closed without a word, so it comes back later.
    let mut third = FakePlugin::connect(&a.hub).await;
    third.send(&sink_init("sink", TOKEN)).await;
    assert!(third.recv().await.is_none(), "closed without Shutdown");
    assert!(on_a.is_connected() && on_b.is_connected());
}

#[tokio::test]
async fn a_node_with_a_share_of_the_slots_needs_a_plugin_that_knows_slots() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(ExpectedNode {
        needs_slots: true,
        ..expected("sink", PluginType::Sink)
    });
    let mut plugin = FakePlugin::connect(&hub.hub).await;
    plugin.send(&sink_init("sink", TOKEN)).await;
    let shutdown: Shutdown = plugin.recv_msg().await;
    assert!(shutdown.reason.contains("SLOTS"), "{}", shutdown.reason);
    assert!(matches!(link.recv().await, Some(HubEvent::Rejected { .. })));
    // One that offers it is taken.
    let mut plugin = FakePlugin::connect(&hub.hub).await;
    plugin
        .send(&with_caps(sink_init("sink", TOKEN), &[Capability::Slots]))
        .await;
    let _: InitializeResponse = plugin.recv_msg().await;
}

#[tokio::test]
async fn plugins_of_nodes_running_elsewhere_are_redirected_when_they_follow() {
    let hub = start_hub(config()).await;
    hub.hub
        .set_redirector(std::sync::Arc::new(FakeRedirector { to: None }));
    let mut link = hub.hub.expect(expected("sink", PluginType::Sink));

    let mut plugin = FakePlugin::connect(&hub.hub).await;
    plugin
        .send(&with_caps(
            sink_init("elsewhere", "right"),
            &[Capability::Redirect],
        ))
        .await;
    let shutdown: Shutdown = plugin.recv_msg().await;
    plugin.expect_closed().await;
    assert_eq!(shutdown.reason, "runs on b");
    let hubs: Vec<_> = shutdown
        .redirect
        .unwrap()
        .hubs
        .into_iter()
        .map(|h| (h.host, h.port))
        .collect();
    assert_eq!(
        hubs,
        [
            ("10.0.0.9".to_string(), 7400),
            ("fd00::9".to_string(), 7400)
        ]
    );

    // A known node with nowhere to go now, or a plugin that doesn't follow
    // redirects: closed without a word, so it comes back later.
    for init in [
        with_caps(sink_init("starting", "right"), &[Capability::Redirect]),
        sink_init("elsewhere", "right"),
    ] {
        let mut plugin = FakePlugin::connect(&hub.hub).await;
        plugin.send(&init).await;
        assert!(plugin.recv().await.is_none(), "closed without Shutdown");
    }
    // The wrong token: refused as before.
    for init in [with_caps(
        sink_init("elsewhere", "wrong"),
        &[Capability::Redirect],
    )] {
        let mut plugin = FakePlugin::connect(&hub.hub).await;
        plugin.send(&init).await;
        let shutdown: Shutdown = plugin.recv_msg().await;
        assert_eq!(shutdown.redirect, None);
        assert_eq!(shutdown.reason, "unknown instance id or wrong credentials");
    }
    // A node expected here is accepted here, whatever the redirector says.
    connected(
        &hub.hub,
        &mut link,
        with_caps(sink_init("sink", TOKEN), &[Capability::Redirect]),
    )
    .await;
}

#[tokio::test]
async fn mismatched_declarations_are_rejected_with_reasons() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("sink", PluginType::Sink));

    let mut wrong_version = sink_init("sink", TOKEN);
    wrong_version.plugin_version = "2.0.0".into();
    let mut wrong_schema = sink_init("sink", TOKEN);
    wrong_schema.in_schema = Some(text_schema("body"));
    let mut malformed = sink_init("sink", TOKEN);
    malformed.in_schema = Some(SchemaDefinition {
        fields: vec![FieldDefinition {
            key: "text".into(),
            ..Default::default()
        }],
    });
    let mut old_protocol = sink_init("sink", TOKEN);
    old_protocol.min_protocol_version = 1;
    old_protocol.max_protocol_version = 1;
    let mut no_type = sink_init("sink", TOKEN);
    no_type.plugin_type = 0;
    let cases = [
        (wrong_version, "version: 1.0.0 in the registry"),
        (wrong_schema, "in.body: not in manifest"),
        (malformed, "in: "),
        (
            old_protocol,
            "no common protocol version: the hub speaks 2..2, the plugin 1..1",
        ),
        (no_type, "type: UNDEFINED"),
        (
            init(PbPluginType::Source, "sink", TOKEN),
            "type: SINK in the registry, SOURCE from the plugin",
        ),
    ];
    for (init, expected_reason) in cases {
        let mut plugin = FakePlugin::connect(&hub.hub).await;
        plugin.send(&init).await;
        let reason = plugin.expect_shutdown().await;
        assert!(
            reason.contains(expected_reason),
            "{expected_reason:?} not in {reason:?}"
        );
        match next(&mut link).await {
            HubEvent::Rejected { reasons } => assert!(
                reasons.iter().any(|r| r.contains(expected_reason)),
                "{expected_reason:?} not in {reasons:?}"
            ),
            other => panic!("expected Rejected, got {other:?}"),
        }
    }
    assert!(!link.is_connected());
}

#[tokio::test]
async fn negotiates_capabilities_by_plugin_type() {
    let hub = start_hub(HubConfig {
        heartbeat_interval_ms: 1_000,
        ..config()
    })
    .await;
    let both = [Capability::Acks, Capability::Credits];

    let mut link = hub.hub.expect(expected("sink", PluginType::Sink));
    let mut asked = with_caps(sink_init("sink", TOKEN), &both);
    asked.max_unacked = 5;
    let (_sink, _, response) = connected(&hub.hub, &mut link, asked).await;
    // A sink produces nothing, so no credits; its window as asked.
    assert_eq!(response.capabilities, [Capability::Acks as i32]);
    assert_eq!(
        (response.max_unacked, response.heartbeat_interval_ms),
        (5, 1_000)
    );

    let mut link = hub.hub.expect(expected("src", PluginType::Source));
    let (mut source, _, response) = connected(
        &hub.hub,
        &mut link,
        with_caps(init(PbPluginType::Source, "src", TOKEN), &both),
    )
    .await;
    assert_eq!(
        response.capabilities,
        [Capability::Acks as i32, Capability::Credits as i32]
    );
    assert_eq!(response.max_unacked, 0, "a source doesn't consume");
    // The initial credit follows InitializeResponse.
    let credit: Credit = source.recv_msg().await;
    assert_eq!(credit.events, 4);

    let mut link = hub.hub.expect(expected("plain", PluginType::Transform));
    let (_plain, _, response) = connected(
        &hub.hub,
        &mut link,
        init(PbPluginType::Transform, "plain", TOKEN),
    )
    .await;
    assert!(response.capabilities.is_empty());
}

#[tokio::test]
async fn bad_first_frames_are_closed_without_reply() {
    let hub = start_hub(HubConfig {
        max_handshake_bytes: 1024,
        ..config()
    })
    .await;
    let mut link = hub.hub.expect(expected("sink", PluginType::Sink));

    // Not an Initialize.
    let mut plugin = FakePlugin::connect(&hub.hub).await;
    plugin.send(&LogEvent::default()).await;
    assert!(plugin.recv().await.is_none());

    // A hub -> plugin code.
    let mut plugin = FakePlugin::connect(&hub.hub).await;
    plugin
        .send_raw(&header(MsgCode::InitializeResponse), &[])
        .await;
    assert!(plugin.recv().await.is_none());

    // Garbage instead of a frame (and the old text-header framing).
    for garbage in [
        &[10u8, 0, 0, 0, 2, 0, 0, 0, 1, 2, 3, 4, 5, 6][..],
        &b"\x21\0\0\0\x1d\0\0\0Version: 1.0.0\r\nMsg-Code: 3\r\n"[..],
    ] {
        let mut plugin = FakePlugin::connect(&hub.hub).await;
        plugin.stream.write_all(garbage).await.unwrap();
        assert!(plugin.recv().await.is_none());
    }

    // Too large for a handshake.
    let mut plugin = FakePlugin::connect(&hub.hub).await;
    let mut body = sink_init("sink", TOKEN).encode_to_vec();
    body.resize(4096, 0);
    plugin.send_raw(&header(MsgCode::Initialize), &body).await;
    assert!(plugin.recv().await.is_none());

    // Silent: closed after the handshake timeout.
    let mut plugin = FakePlugin::connect(&hub.hub).await;
    let started = std::time::Instant::now();
    assert!(plugin.recv().await.is_none());
    assert!(started.elapsed() >= Duration::from_millis(250));

    assert_quiet(&mut link).await;
}

#[tokio::test]
async fn connections_over_the_pending_limit_are_closed_at_once() {
    let hub = start_hub(HubConfig {
        max_pending_connections: 2,
        handshake_timeout_ms: 10_000,
        ..config()
    })
    .await;
    let mut link = hub.hub.expect(expected("sink", PluginType::Sink));
    let closed_at_once = |mut plugin: FakePlugin| async move {
        let started = std::time::Instant::now();
        assert!(plugin.recv().await.is_none());
        // Long before the handshake timeout.
        assert!(started.elapsed() < Duration::from_secs(2));
    };

    // Two connections that never send anything take both slots (connections
    // are admitted in the order they arrive).
    let mut idle = FakePlugin::connect(&hub.hub).await;
    let _idle_too = FakePlugin::connect(&hub.hub).await;
    closed_at_once(FakePlugin::connect(&hub.hub).await).await;

    // Closing one frees its slot, once the hub has seen it close: a real
    // plugin gets in.
    idle.stream.shutdown().await.unwrap();
    let mut plugin = tokio::time::timeout(WAIT, async {
        loop {
            let mut plugin = FakePlugin::connect(&hub.hub).await;
            plugin.send(&sink_init("sink", TOKEN)).await;
            if let Some(frame) = plugin.recv().await {
                assert_eq!(frame.code(), MsgCode::InitializeResponse);
                break plugin;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the freed slot was never reused");
    assert!(matches!(next(&mut link).await, HubEvent::Connected { .. }));

    // Past its handshake, the plugin holds no slot: one more idle connection
    // fits next to the remaining one, a third doesn't.
    let _idle_again = FakePlugin::connect(&hub.hub).await;
    closed_at_once(FakePlugin::connect(&hub.hub).await).await;

    // The accepted plugin is unaffected.
    plugin.send(&Ping::default()).await;
    let _: Pong = plugin.recv_msg().await;
}

// --- running ---

#[tokio::test]
async fn source_events_reach_the_link_and_oversized_ones_are_nacked() {
    let hub = start_hub(config()).await;
    let mut node = expected("src", PluginType::Source);
    node.max_event_bytes = Some(64);
    let mut link = hub.hub.expect(node);
    let (mut plugin, conn_id, _) = connected(
        &hub.hub,
        &mut link,
        with_caps(
            init(PbPluginType::Source, "src", TOKEN),
            &[Capability::Acks],
        ),
    )
    .await;

    plugin.send_event(text_payload(&"x".repeat(200)), 0).await; // over the node's limit
    let nack: Nack = plugin.recv_msg().await;
    assert_eq!((nack.seq, nack.retry), (1, false));
    assert!(nack.reason.contains("too large"), "{}", nack.reason);

    plugin.send_event(text_payload("small"), 0).await;
    let body_len = Event {
        payload: Some(text_payload("small")),
    }
    .encoded_len();
    match next(&mut link).await {
        HubEvent::Event {
            conn_id: id,
            seq,
            event,
            size,
            ..
        } => {
            assert_eq!((id, seq, size), (conn_id, 2, body_len));
            assert_eq!(event.payload().unwrap(), text_payload("small"));
            assert_eq!(event.metadata, None, "a source's event starts a trace");
        }
        other => panic!("expected the small event, got {other:?}"),
    }
    // The director's verdict goes back as ACK / NACK.
    let sender = link.sender();
    sender.routed(conn_id, 2, Routed::Accepted).await;
    let ack: Ack = plugin.recv_msg().await;
    assert_eq!((ack.up_to, ack.seqs), (0, vec![2]));

    // Sources don't receive events.
    assert!(matches!(
        sender.send_event(&data("x", None)).await,
        Err(HubError::Invalid(_))
    ));
}

/// A plugin's `traceparent` becomes its new trace's id and parent; one that
/// can't be read is ignored.
#[tokio::test]
async fn a_callers_trace_goes_on() {
    crate::modules::telemetry::traces::testing::install();
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("src", PluginType::Source));
    let (mut plugin, _, _) = connected(
        &hub.hub,
        &mut link,
        init(PbPluginType::Source, "src", TOKEN),
    )
    .await;
    let body = Event {
        payload: Some(text_payload("x")),
    }
    .encode_to_vec();
    for (seq, traceparent) in [
        (1, "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"),
        (2, "nonsense"),
    ] {
        let header = FrameHeader {
            code: MsgCode::Event as i32,
            seq,
            traceparent: traceparent.into(),
            ..Default::default()
        };
        plugin.send_raw(&header, &body).await;
        let HubEvent::Event { event, .. } = next(&mut link).await else {
            panic!("expected an event");
        };
        if seq == 2 {
            assert_eq!(event.metadata, None);
            continue;
        }
        let meta = event.metadata.unwrap();
        let trace = ulid::Ulid::from_string(&meta.trace_id).unwrap();
        assert_eq!(trace.0, 0x0af7651916cd43dd8448eb211c80319c);
        assert_eq!(
            (meta.parent_span_id, meta.sampled, meta.hops),
            (0xb7ad6b7169203331, true, 0)
        );
    }
}

#[tokio::test]
async fn credits_are_enforced_and_returned() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("src", PluginType::Source));
    let (mut plugin, conn_id, _) = connected(
        &hub.hub,
        &mut link,
        with_caps(
            init(PbPluginType::Source, "src", TOKEN),
            &[Capability::Credits],
        ),
    )
    .await;
    let credit: Credit = plugin.recv_msg().await;
    assert_eq!(credit.events, 4);
    for _ in 0..4 {
        plugin.send_event(text_payload("e"), 0).await;
    }
    let sender = link.sender();
    for seq in 1..=4 {
        assert!(matches!(next(&mut link).await, HubEvent::Event { .. }));
        // Routing done: the credit comes back (in batches of a quarter).
        sender.routed(conn_id, seq, Routed::Accepted).await;
        let credit: Credit = plugin.recv_msg().await;
        assert_eq!(credit.events, 1, "the window is 4, so one at a time");
    }
    // 4 granted on top of the first 4: 8 events in total are fine, a 9th isn't.
    for _ in 0..4 {
        plugin.send_event(text_payload("e"), 0).await;
    }
    plugin.send_event(text_payload("one too many"), 0).await;
    plugin.expect_closed().await;
    for _ in 0..4 {
        assert!(matches!(next(&mut link).await, HubEvent::Event { .. }));
    }
    match next(&mut link).await {
        HubEvent::Disconnected { reason, .. } => {
            assert!(reason.contains("without credit"), "{reason}")
        }
        other => panic!("expected Disconnected, got {other:?}"),
    }
}

/// The body length of an event carrying `text`.
fn body_len(text: &str) -> u64 {
    Event {
        payload: Some(text_payload(text)),
    }
    .encode_to_vec()
    .len() as u64
}

#[tokio::test]
async fn byte_credit_may_be_overdrawn_once_then_is_enforced() {
    let hub = start_hub(HubConfig {
        max_event_bytes: 64,
        credit_bytes: 100,
        ..config()
    })
    .await;
    let mut link = hub.hub.expect(expected("src", PluginType::Source));
    let (mut plugin, conn_id, response) = connected(
        &hub.hub,
        &mut link,
        with_caps(
            init(PbPluginType::Source, "src", TOKEN),
            &[Capability::Credits, Capability::CreditBytes],
        ),
    )
    .await;
    assert_eq!(
        response.capabilities,
        [Capability::Credits as i32, Capability::CreditBytes as i32]
    );
    let credit: Credit = plugin.recv_msg().await;
    assert_eq!((credit.events, credit.bytes), (4, 100));
    // 60 + 60 bytes: the second overdraws the balance (40 left), which is
    // allowed once.
    let text = "x".repeat(usize::try_from(60 - body_len("")).unwrap());
    assert_eq!(body_len(&text), 60);
    plugin.send_event(text_payload(&text), 0).await;
    plugin.send_event(text_payload(&text), 0).await;
    let sender = link.sender();
    for seq in 1..=2 {
        assert!(matches!(next(&mut link).await, HubEvent::Event { .. }));
        sender.routed(conn_id, seq, Routed::Accepted).await;
    }
    // Back: 120 bytes (a quarter of the window came back, and none was
    // left), in two grants with the events' credit.
    let mut bytes = 0;
    while bytes < 120 {
        let credit: Credit = plugin.recv_msg().await;
        bytes += credit.bytes;
    }
    assert_eq!(bytes, 120);
    // The balance is 100 again: 60 + 60 go, then nothing more.
    plugin.send_event(text_payload(&text), 0).await;
    plugin.send_event(text_payload(&text), 0).await;
    plugin.send_event(text_payload("one too many"), 0).await;
    plugin.expect_closed().await;
    for _ in 0..2 {
        assert!(matches!(next(&mut link).await, HubEvent::Event { .. }));
    }
    match next(&mut link).await {
        HubEvent::Disconnected { reason, .. } => {
            assert!(reason.contains("byte balance"), "{reason}")
        }
        other => panic!("expected Disconnected, got {other:?}"),
    }
}

#[tokio::test]
async fn a_byte_window_is_never_below_the_event_size_limit() {
    let hub = start_hub(HubConfig {
        max_event_bytes: 4096,
        credit_bytes: 100,
        ..config()
    })
    .await;
    let mut link = hub.hub.expect(expected("src", PluginType::Source));
    let (mut plugin, _, _) = connected(
        &hub.hub,
        &mut link,
        with_caps(
            init(PbPluginType::Source, "src", TOKEN),
            &[Capability::Credits, Capability::CreditBytes],
        ),
    )
    .await;
    let credit: Credit = plugin.recv_msg().await;
    assert_eq!(credit.bytes, 4096);
}

#[tokio::test]
async fn node_flow_limits_apply_and_a_change_reconnects() {
    let hub = start_hub(HubConfig {
        max_unacked_bytes: 10_000,
        max_event_bytes: 1000,
        ..config()
    })
    .await;
    let node = |flow| ExpectedNode {
        flow,
        ..expected("t", PluginType::Transform)
    };
    let mut link = hub.hub.expect(node(super::Flow {
        credit_window: Some(2),
        credit_bytes: Some(5000),
        max_unacked_bytes: Some(3000),
    }));
    let mut asked = with_caps(
        init(PbPluginType::Transform, "t", TOKEN),
        &[
            Capability::Acks,
            Capability::Credits,
            Capability::CreditBytes,
        ],
    );
    asked.max_unacked_bytes = 4000;
    let (mut plugin, _, response) = connected(&hub.hub, &mut link, asked.clone()).await;
    // The lowest of the plugin's, the node's and the hub's.
    assert_eq!(response.max_unacked_bytes, 3000);
    let credit: Credit = plugin.recv_msg().await;
    assert_eq!((credit.events, credit.bytes), (2, 5000));

    // New limits: the connection made under the old ones ends.
    link.sender().set_flow(super::Flow::default());
    plugin.expect_closed().await;
    let (mut plugin, _, response) = connected(&hub.hub, &mut link, asked).await;
    // The plugin's, within the hub's bound.
    assert_eq!(response.max_unacked_bytes, 4000);
    let credit: Credit = plugin.recv_msg().await;
    assert_eq!(credit.events, 4);

    // Without CREDIT_BYTES, bytes aren't counted; a plugin asking for no
    // byte window gets the hub's bound.
    let mut link = hub.hub.expect(expected("s", PluginType::Sink));
    let (_, _, response) = connected(
        &hub.hub,
        &mut link,
        with_caps(sink_init("s", TOKEN), &[Capability::Acks]),
    )
    .await;
    assert_eq!(response.max_unacked_bytes, 10_000);
}

#[tokio::test]
async fn consumer_acks_reach_the_link() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("sink", PluginType::Sink));
    let (mut plugin, conn_id, _) = connected(
        &hub.hub,
        &mut link,
        with_caps(sink_init("sink", TOKEN), &[Capability::Acks]),
    )
    .await;
    plugin
        .send(&Ack {
            up_to: 3,
            seqs: vec![5],
        })
        .await;
    plugin
        .send(&Nack {
            seq: 4,
            reason: "busy".into(),
            retry: true,
        })
        .await;
    assert_eq!(
        next(&mut link).await,
        HubEvent::Acked {
            conn_id,
            up_to: 3,
            seqs: vec![5]
        }
    );
    assert_eq!(
        next(&mut link).await,
        HubEvent::Nacked {
            conn_id,
            seq: 4,
            reason: "busy".into(),
            retry: true
        }
    );
}

#[tokio::test]
async fn protocol_violations_close_the_connection() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("sink", PluginType::Sink));

    let mut seq_gap = FrameHeader {
        code: MsgCode::Event as i32,
        seq: 3,
        ..Default::default()
    };
    let cases: Vec<(&str, FrameHeader, Vec<u8>)> = vec![
        // A sink never sends events.
        ("Event from a SINK", header(MsgCode::Event), vec![]),
        ("Credit from a SINK", header(MsgCode::Credit), vec![]),
        (
            "Initialize from a SINK",
            header(MsgCode::Initialize),
            vec![],
        ),
        // Acks need the capability.
        (
            "Ack without the ACKS capability",
            header(MsgCode::Ack),
            vec![],
        ),
        // A body that doesn't decode.
        ("undecodable Exit", header(MsgCode::Exit), vec![0xff, 0xff]),
    ];
    for (expected_reason, frame_header, body) in cases {
        let (mut plugin, conn_id) = connected_sink(&hub.hub, &mut link).await;
        plugin.send_raw(&frame_header, &body).await;
        plugin.expect_closed().await;
        match next(&mut link).await {
            HubEvent::Disconnected {
                conn_id: id,
                reason,
            } => {
                assert_eq!(id, conn_id);
                assert!(
                    reason.contains(expected_reason),
                    "{expected_reason:?}: {reason}"
                );
            }
            other => panic!("expected Disconnected, got {other:?}"),
        }
    }

    // A producer's seqs must count up from 1.
    let mut link = hub.hub.expect(expected("src", PluginType::Source));
    let (mut plugin, _, _) = connected(
        &hub.hub,
        &mut link,
        init(PbPluginType::Source, "src", TOKEN),
    )
    .await;
    seq_gap.seq = 2;
    plugin.send_raw(&seq_gap, &[]).await;
    plugin.expect_closed().await;
    match next(&mut link).await {
        HubEvent::Disconnected { reason, .. } => {
            assert!(reason.contains("event seq 2, expected 1"), "{reason}")
        }
        other => panic!("expected Disconnected, got {other:?}"),
    }
}

#[tokio::test]
async fn heartbeats_ping_answer_and_time_out() {
    let hub = start_hub(HubConfig {
        heartbeat_interval_ms: 100,
        ..config()
    })
    .await;
    let mut link = hub.hub.expect(expected("sink", PluginType::Sink));
    let (mut plugin, _) = connected_sink(&hub.hub, &mut link).await;

    // The plugin's ping is answered.
    plugin.send(&Ping { nonce: 7 }).await;
    loop {
        let frame = plugin.recv().await.unwrap();
        match frame.code() {
            MsgCode::Pong => {
                assert_eq!(frame.decode::<Pong>().unwrap().nonce, 7);
                break;
            }
            MsgCode::Ping => {} // the hub's own
            other => panic!("unexpected {other:?}"),
        }
    }
    // The hub pings; answering keeps the connection alive.
    let started = std::time::Instant::now();
    while started.elapsed() < Duration::from_millis(500) {
        let ping: Ping = plugin.recv_msg().await;
        plugin.send(&Pong { nonce: ping.nonce }).await;
    }
    assert!(link.is_connected());
    // Silence for three intervals: the hub gives up.
    let silent = std::time::Instant::now();
    match next(&mut link).await {
        HubEvent::Disconnected { reason, .. } => {
            assert!(
                reason.contains("nothing from the plugin for 300 ms"),
                "{reason}"
            );
            assert!(silent.elapsed() >= Duration::from_millis(250));
            assert_eq!(link.sender().link_report().connections.timed_out, 1);
        }
        other => panic!("expected Disconnected, got {other:?}"),
    }
}

/// Waits (up to `WAIT`) until `ok` holds.
async fn eventually(what: &str, ok: impl Fn() -> bool) {
    let started = std::time::Instant::now();
    while !ok() {
        assert!(started.elapsed() < WAIT, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn heartbeat_round_trips_and_connections_are_counted() {
    let hub = start_hub(HubConfig {
        heartbeat_interval_ms: 50,
        ..config()
    })
    .await;
    let mut link = hub.hub.expect(expected("sink", PluginType::Sink));
    let sender = link.sender();
    let report = || sender.link_report();

    // Declarations that don't match: rejected, counted for the node.
    let mut wrong = FakePlugin::connect(&hub.hub).await;
    wrong.send(&init(PbPluginType::Source, "sink", TOKEN)).await;
    wrong.expect_shutdown().await;
    assert!(matches!(next(&mut link).await, HubEvent::Rejected { .. }));
    // An unknown instance: a failed handshake, counted for the hub.
    let mut stranger = FakePlugin::connect(&hub.hub).await;
    stranger.send(&sink_init("nobody", TOKEN)).await;
    stranger.expect_shutdown().await;

    let (mut plugin, _) = connected_sink(&hub.hub, &mut link).await;
    let connections = hub.hub.connections();
    assert_eq!((connections.connected, connections.pending), (1, 0));
    assert_eq!(
        (connections.failed_handshakes, connections.refused_busy),
        (1, 0)
    );

    // One ping answered right, one with a nonce the hub never sent.
    let ping: Ping = plugin.recv_msg().await;
    plugin.send(&Pong { nonce: ping.nonce }).await;
    let ping: Ping = plugin.recv_msg().await;
    plugin
        .send(&Pong {
            nonce: ping.nonce + 1000,
        })
        .await;
    eventually("the answers", || {
        let h = report().heartbeats;
        h.answered == 1 && h.unexpected == 1
    })
    .await;
    assert!(report().heartbeats.last_rtt_ms.is_some());
    // Pings left unanswered (while other frames keep the connection alive)
    // are missed after three intervals.
    let silent = async {
        loop {
            plugin.send(&LogEvent::default()).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let _ = tokio::time::timeout(Duration::from_millis(400), silent).await;
    assert!(report().heartbeats.missed >= 1, "{:?}", report());
    assert!(link.is_connected());

    // A newer connection replaces it; closing that one is a loss.
    let (mut newer, _) = connected_sink(&hub.hub, &mut link).await;
    newer.stream.shutdown().await.unwrap();
    assert!(matches!(
        next(&mut link).await,
        HubEvent::Disconnected { .. }
    ));
    let c = report().connections;
    assert_eq!((c.accepted, c.rejected, c.replaced), (2, 1, 1));
    assert_eq!(
        (
            c.closed_by_plugin,
            c.timed_out,
            c.io_errors,
            c.protocol_violations
        ),
        (1, 0, 0, 0)
    );
    eventually("the hub to see it close", || {
        hub.hub.connections().connected == 0
    })
    .await;
}

#[tokio::test]
async fn transform_outputs_carry_their_inputs_metadata() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("t", PluginType::Transform));
    let (mut plugin, _, _) = connected(
        &hub.hub,
        &mut link,
        with_caps(
            init(PbPluginType::Transform, "t", TOKEN),
            &[Capability::Acks],
        ),
    )
    .await;
    let meta = |id: &str| EventMetadata {
        event_id: id.into(),
        trace_id: format!("trace-{id}"),
        hops: 2,
        ..Default::default()
    };
    let sender = link.sender();
    for id in ["a", "b"] {
        sender.send_event(&data(id, Some(meta(id)))).await.unwrap();
        plugin.recv().await.unwrap();
    }
    // Output for input 2, then 1 (after acking it: an accumulator), then for
    // none, then for an input that was never sent.
    plugin.send_event(text_payload("B"), 2).await;
    plugin
        .send(&Ack {
            up_to: 1,
            seqs: vec![],
        })
        .await;
    plugin.send_event(text_payload("A"), 1).await;
    plugin.send_event(text_payload("new"), 0).await;
    plugin.send_event(text_payload("unknown"), 99).await;
    let mut seen = vec![];
    while seen.len() < 4 {
        match next(&mut link).await {
            HubEvent::Event { event, .. } => seen.push(event.metadata.map(|m| m.event_id)),
            HubEvent::Acked { .. } => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(seen, [Some("b".into()), Some("a".into()), None, None]);
}

#[tokio::test]
async fn newest_connection_wins() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("sink", PluginType::Sink));
    let (mut first, first_id) = connected_sink(&hub.hub, &mut link).await;
    let (mut second, second_id) = connected_sink(&hub.hub, &mut link).await;
    assert_ne!(first_id, second_id);

    first.expect_closed().await;
    // The hub closed the old one itself: no Disconnected for it.
    assert_quiet(&mut link).await;
    assert_eq!(link.sender().connection().map(|c| c.0), Some(second_id));
    link.shutdown("").await.unwrap();
    let _: Shutdown = second.recv_msg().await;
}

#[tokio::test]
async fn dropping_or_replacing_the_link_closes_the_connection() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("sink", PluginType::Sink));
    let (mut plugin, _) = connected_sink(&hub.hub, &mut link).await;
    drop(link);
    plugin.expect_closed().await;

    // No longer expected.
    let mut plugin = FakePlugin::connect(&hub.hub).await;
    plugin.send(&sink_init("sink", TOKEN)).await;
    plugin.expect_shutdown().await;

    let mut old = hub.hub.expect(expected("sink", PluginType::Sink));
    let (mut plugin, _) = connected_sink(&hub.hub, &mut old).await;
    let mut new = hub.hub.expect(expected("sink", PluginType::Sink));
    plugin.expect_closed().await;
    assert!(old.recv().await.is_none(), "the replaced link is closed");
    // Dropping the replaced link must not remove the new expectation.
    drop(old);
    connected_sink(&hub.hub, &mut new).await;
}

#[tokio::test]
async fn renewing_the_token_closes_the_connection_and_refuses_the_old_token() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("sink", PluginType::Sink));
    let sender = link.sender();
    let (mut plugin, _) = connected_sink(&hub.hub, &mut link).await;

    link.renew_token("the-next-launch-token".into());
    plugin.expect_closed().await;
    assert!(!sender.is_connected());

    let mut stale = FakePlugin::connect(&hub.hub).await;
    stale.send(&sink_init("sink", TOKEN)).await;
    stale.expect_shutdown().await;

    let (mut fresh, _, _) = connected(
        &hub.hub,
        &mut link,
        sink_init("sink", "the-next-launch-token"),
    )
    .await;
    // The sender cloned before the renewal still reaches the plugin.
    sender.shutdown("").await.unwrap();
    let _: Shutdown = fresh.recv_msg().await;
}

#[tokio::test]
async fn nodes_sharing_a_remote_id_are_told_apart_by_token() {
    let hub = start_hub(config()).await;
    let shared = |node_id: &str, token: &str| ExpectedNode {
        instance_id: "gateway-1".into(),
        auth: NodeAuth::local(token.into()),
        ..expected(node_id, PluginType::Sink)
    };
    let mut first = hub.hub.expect(shared("node-a", "token-for-node-a-0123"));
    let mut second = hub.hub.expect(shared("node-b", "token-for-node-b-0123"));

    let mut open = vec![]; // keeps the connections up for the test
    for (token, link) in [
        ("token-for-node-b-0123", &mut second),
        ("token-for-node-a-0123", &mut first),
    ] {
        let (plugin, _, _) = connected(&hub.hub, link, sink_init("gateway-1", token)).await;
        open.push(plugin);
    }
    assert!(first.is_connected() && second.is_connected());

    // The node id itself isn't what a remote plugin sends.
    let mut by_node_id = FakePlugin::connect(&hub.hub).await;
    by_node_id
        .send(&sink_init("node-a", "token-for-node-a-0123"))
        .await;
    by_node_id.expect_shutdown().await;
    let mut wrong_token = FakePlugin::connect(&hub.hub).await;
    wrong_token
        .send(&sink_init("gateway-1", "token-for-nobody-0123"))
        .await;
    wrong_token.expect_shutdown().await;
}

#[tokio::test]
async fn stopping_the_hub_closes_connections() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("sink", PluginType::Sink));
    let (mut plugin, _) = connected_sink(&hub.hub, &mut link).await;
    hub.stop.cancel();
    plugin.expect_closed().await;
}

#[test]
fn spec_example_frame_is_what_the_hub_writes() {
    // docs/protocol.md, section 4: a Ping with nonce 1.
    let frame = encode_frame(&header(MsgCode::Ping), &Ping { nonce: 1 }.encode_to_vec());
    assert_eq!(frame, [9, 0, 0, 0, 2, 2, 0, 0, 0, 0x08, 0x0b, 0x08, 0x01]);
}

// --- the real SDK, in a child process ---

const CHILD_TEST: &str = "modules::hub::tests::sdk_transform_child";
const PORT_ENV: &str = "FLWRS_HUB_TEST_PORT";
const EXPECT_ENV: &str = "FLWRS_HUB_TEST_EXPECT";

/// Upper-cases the `text` field.
struct Upper;

impl flwrs_plugin::transform::plugin::Transform for Upper {
    fn initialize(
        &mut self,
        id: String,
        _: flwrs_plugin::schema::protocol::log_level::Enum,
        _: flwrs_plugin::transform::local_sink::LocalSink,
    ) -> Result<
        flwrs_plugin::plugin::core::InitializeRequest,
        flwrs_plugin::plugin::error::InitializeError,
    > {
        use flwrs_plugin::plugin::core::{FieldDefinition, InitializeRequest, SchemaDefinition};
        let schema = SchemaDefinition::new().add_field(
            FieldDefinition::new()
                .with_key("text".into())
                .with_type(field_type::Enum::String),
        );
        Ok(InitializeRequest::new()
            .with_id(id)
            .with_version("1.0.0".into())
            .with_in_schema(schema.clone())
            .with_out_schema(schema))
    }

    fn shutdown(&mut self) -> Result<(), flwrs_plugin::plugin::error::ShutdownError> {
        Ok(())
    }

    fn version(&self) -> String {
        "1.0.0".into()
    }

    fn process_event(
        &mut self,
        mut event: InboundEvent,
    ) -> Result<Vec<PluginPayload>, flwrs_plugin::plugin::error::TransformError> {
        for field in &mut event.payload.fields {
            if let Some(FieldValue {
                value: Some(Value::String(s)),
            }) = &mut field.value
            {
                *s = s.to_uppercase();
            }
        }
        Ok(vec![event.payload])
    }
}

/// Runs only as a child of the tests below (it's ignored otherwise): a
/// transform plugin built on the SDK, connecting to the parent's hub.
#[tokio::test]
#[ignore = "runs as a child process of the hub SDK tests"]
async fn sdk_transform_child() {
    let (Ok(port), Ok(expect)) = (std::env::var(PORT_ENV), std::env::var(EXPECT_ENV)) else {
        return;
    };
    use flwrs_plugin::transform::runner::{TransformRunner, TransformRunnerConfig};
    let mut runner = TransformRunner::initialize(
        Upper,
        TransformRunnerConfig::new(
            "upper".into(),
            flwrs_plugin::schema::protocol::log_level::Enum::Info,
            // The token comes from FLWRS_TOKEN.
            flwrs_plugin::plugin::core::ConnectionConfig::new("127.0.0.1", port.parse().unwrap())
                .with_reconnect(flwrs_plugin::plugin::core::ReconnectPolicy {
                    initial_delay: Duration::from_millis(50),
                    max_delay: Duration::from_millis(200),
                }),
        ),
    )
    .await
    .unwrap();
    let result = runner.run().await;
    match expect.as_str() {
        "ok" => result.unwrap(),
        "rejected" => assert!(matches!(
            result,
            Err(flwrs_plugin::plugin::error::Error::Rejected)
        )),
        other => panic!("unknown expectation {other}"),
    }
}

pub(super) fn spawn_child(hub: &Hub, token: &str, expect: &str) -> tokio::process::Child {
    spawn_child_with(hub.local_addr().port(), token, expect, &[])
}

/// The SDK child, connecting to `port`, with extra environment variables.
pub(super) fn spawn_child_with(
    port: u16,
    token: &str,
    expect: &str,
    env: &[(&str, String)],
) -> tokio::process::Child {
    tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([CHILD_TEST, "--exact", "--ignored", "--test-threads=1"])
        .envs(env.iter().map(|(k, v)| (*k, v.as_str())))
        .env(PORT_ENV, port.to_string())
        .env(EXPECT_ENV, expect)
        .env("FLWRS_TOKEN", token)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

pub(super) async fn child_succeeded(mut child: tokio::process::Child) {
    let status = tokio::time::timeout(WAIT, child.wait())
        .await
        .expect("plugin process didn't exit")
        .unwrap();
    assert!(status.success(), "plugin process failed: {status}");
}

#[tokio::test]
async fn sdk_plugin_round_trip_reconnect_and_shutdown() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("upper", PluginType::Transform));
    let child = spawn_child(&hub.hub, TOKEN, "ok");

    let HubEvent::Connected {
        conn_id: first,
        negotiated,
        ..
    } = next(&mut link).await
    else {
        panic!("expected Connected");
    };
    assert!(negotiated.acks && negotiated.credits);
    let metadata = EventMetadata {
        event_id: "e1".into(),
        trace_id: "t1".into(),
        hops: 3,
        origin_node_id: "src".into(),
        create_time: None,
        partition_key: b"k".to_vec(),
        partition_hash: Some(7),
        sampled: true,
        parent_span_id: 5,
        enqueue_time: Some(crate::modules::director::running::now()),
    };
    let sender = link.sender();
    sender
        .send_event(&data("hello", Some(metadata.clone())))
        .await
        .unwrap();
    // The output (with the input's metadata, from the hub's memory), then
    // the input's ack.
    match next(&mut link).await {
        HubEvent::Event {
            conn_id,
            seq,
            event,
            ..
        } => {
            assert_eq!(event.payload().unwrap(), text_payload("HELLO"));
            assert_eq!(
                event.metadata,
                Some(metadata.clone()),
                "the input's metadata"
            );
            sender.routed(conn_id, seq, Routed::Accepted).await;
        }
        other => panic!("expected the transformed event, got {other:?}"),
    }
    assert_eq!(
        next(&mut link).await,
        HubEvent::Acked {
            conn_id: first,
            up_to: 0,
            seqs: vec![1]
        }
    );

    // The hub drops the connection; the plugin reconnects and re-initializes.
    link.disconnect();
    let HubEvent::Connected {
        conn_id: second, ..
    } = next(&mut link).await
    else {
        panic!("expected a second Connected");
    };
    assert_ne!(first, second);
    sender
        .send_event(&data("again", Some(metadata)))
        .await
        .unwrap();
    assert!(matches!(next(&mut link).await, HubEvent::Event { .. }));
    assert!(matches!(next(&mut link).await, HubEvent::Acked { .. }));

    link.shutdown("").await.unwrap();
    match next(&mut link).await {
        HubEvent::Exit { conn_id, exit } => {
            assert_eq!(conn_id, second);
            assert_eq!(exit.code, exit_code::Enum::Ok as i32);
        }
        other => panic!("expected Exit, got {other:?}"),
    }
    child_succeeded(child).await;
}

#[tokio::test]
async fn sdk_plugin_with_wrong_token_is_rejected_and_stops() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("upper", PluginType::Transform));
    let child = spawn_child(&hub.hub, "not-the-right-token", "rejected");
    child_succeeded(child).await;
    assert_quiet(&mut link).await;
}

#[tokio::test]
async fn sdk_plugin_with_wrong_schema_is_rejected_and_stops() {
    let hub = start_hub(config()).await;
    let mut node = expected("upper", PluginType::Transform);
    node.out_schema = Some(text_schema("other"));
    let mut link = hub.hub.expect(node);
    let child = spawn_child(&hub.hub, TOKEN, "rejected");
    match next(&mut link).await {
        HubEvent::Rejected { reasons } => {
            assert_eq!(
                reasons,
                [
                    "out.other: missing from plugin",
                    "out.text: not in manifest"
                ]
            )
        }
        other => panic!("expected Rejected, got {other:?}"),
    }
    child_succeeded(child).await;
}

// --- live feed ---

fn live_source() -> Initialize {
    with_caps(
        init(PbPluginType::Source, "src", TOKEN),
        &[Capability::LiveFeed],
    )
}

fn live_frame(channel: &str, data: &[u8], seq: u64) -> LiveFeed {
    LiveFeed {
        channel: channel.into(),
        media_type: "application/json".into(),
        data: data.to_vec(),
        seq,
        capture_time: None,
    }
}

/// Waits until the hub lists `channel` for the node.
async fn announced(hub: &Hub, node: &str, channel: &str) {
    let live = hub.live();
    tokio::time::timeout(WAIT, async {
        while !live.channels(node).iter().any(|c| c.channel == channel) {
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the channel was never announced");
}

#[tokio::test]
async fn the_live_feed_is_negotiated_only_when_offered() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("src", PluginType::Source));
    let (_plugin, _, response) = connected(&hub.hub, &mut link, live_source()).await;
    assert_eq!(response.capabilities, [Capability::LiveFeed as i32]);

    let mut other = hub.hub.expect(expected("plain", PluginType::Source));
    let (_plain, _, response) = connected(
        &hub.hub,
        &mut other,
        init(PbPluginType::Source, "plain", TOKEN),
    )
    .await;
    assert!(response.capabilities.is_empty());
}

#[tokio::test]
async fn control_follows_viewers_and_a_reconnect() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("src", PluginType::Source));
    let (mut plugin, _, _) = connected(&hub.hub, &mut link, live_source()).await;
    plugin.send(&live_frame("stats", b"", 0)).await;
    announced(&hub.hub, "src", "stats").await;

    let live = hub.hub.live();
    let mut viewer = live.subscribe("src", "stats").unwrap();
    let second = live.subscribe("src", "stats").unwrap();
    let control: LiveFeedControl = plugin.recv_msg().await;
    assert_eq!(control.channels, ["stats"]);
    drop(second); // one still watches: nothing to say

    plugin.send(&live_frame("stats", b"{}", 7)).await;
    let frame = tokio::time::timeout(WAIT, viewer.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((frame.seq, &frame.data[..]), (7, &b"{}"[..]));

    // A new connection is told what's watched, right after the handshake.
    drop(plugin);
    assert!(matches!(
        next(&mut link).await,
        HubEvent::Disconnected { .. }
    ));
    let (mut plugin, _, _) = connected(&hub.hub, &mut link, live_source()).await;
    let control: LiveFeedControl = plugin.recv_msg().await;
    assert_eq!(control.channels, ["stats"]);
    plugin.send(&live_frame("stats", b"[1]", 8)).await;
    let frame = tokio::time::timeout(WAIT, viewer.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(frame.seq, 8, "the viewer carries on");

    drop(viewer);
    let control: LiveFeedControl = plugin.recv_msg().await;
    assert!(control.channels.is_empty());
}

#[tokio::test]
async fn nothing_is_said_to_a_new_connection_when_nobody_watches() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("src", PluginType::Source));
    let (mut plugin, _, _) = connected(&hub.hub, &mut link, live_source()).await;
    plugin.send(&Ping { nonce: 5 }).await;
    let pong: Pong = plugin.recv_msg().await; // the first frame after the response
    assert_eq!(pong.nonce, 5);
}

#[tokio::test]
async fn a_live_feed_without_the_capability_is_a_violation() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("src", PluginType::Source));
    let (mut plugin, _, _) = connected(
        &hub.hub,
        &mut link,
        init(PbPluginType::Source, "src", TOKEN),
    )
    .await;
    plugin.send(&live_frame("stats", b"{}", 1)).await;
    match next(&mut link).await {
        HubEvent::Disconnected { reason, .. } => {
            assert!(reason.contains("LIVE_FEED"), "{reason}");
        }
        other => panic!("expected Disconnected, got {other:?}"),
    }
    assert!(hub.hub.live().channels("src").is_empty());
}

#[tokio::test]
async fn a_bad_channel_name_is_a_violation() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("src", PluginType::Source));
    let (mut plugin, _, _) = connected(&hub.hub, &mut link, live_source()).await;
    plugin.send(&live_frame("not valid", b"{}", 1)).await;
    match next(&mut link).await {
        HubEvent::Disconnected { reason, .. } => assert!(reason.contains("channel"), "{reason}"),
        other => panic!("expected Disconnected, got {other:?}"),
    }
}

#[tokio::test]
async fn oversized_live_frames_are_dropped_and_the_connection_stays() {
    let hub = start_hub(HubConfig {
        max_live_feed_bytes: 64,
        max_event_bytes: 1024,
        ..config()
    })
    .await;
    let mut link = hub.hub.expect(expected("src", PluginType::Source));
    let (mut plugin, _, _) = connected(&hub.hub, &mut link, live_source()).await;
    plugin.send(&live_frame("stats", b"", 0)).await;
    announced(&hub.hub, "src", "stats").await;
    let mut viewer = hub.hub.live().subscribe("src", "stats").unwrap();
    let _: LiveFeedControl = plugin.recv_msg().await;

    // Over the live limit, then over the event limit as well.
    plugin.send(&live_frame("stats", &[b'x'; 200], 1)).await;
    plugin.send(&live_frame("stats", &[b'x'; 4096], 2)).await;
    plugin.send(&live_frame("stats", b"{}", 3)).await;
    let frame = tokio::time::timeout(WAIT, viewer.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(frame.seq, 3, "the large ones were dropped");
    assert!(link.is_connected());
}

#[tokio::test]
async fn a_viewer_that_never_reads_holds_up_no_events() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("src", PluginType::Source));
    let mut init = live_source();
    init.capabilities.push(Capability::Credits as i32);
    let (mut plugin, conn_id, _) = connected(&hub.hub, &mut link, init).await;
    let credit: Credit = plugin.recv_msg().await;
    assert_eq!(credit.events, 4);
    plugin.send(&live_frame("preview", b"", 0)).await;
    announced(&hub.hub, "src", "preview").await;
    let viewer = hub.hub.live().subscribe("src", "preview").unwrap();
    let _: LiveFeedControl = plugin.recv_msg().await;

    for seq in 1..=500 {
        plugin
            .send(&live_frame("preview", &[b'x'; 1024], seq))
            .await;
    }
    let seq = plugin.send_event(text_payload("still flows"), 0).await;
    match next(&mut link).await {
        HubEvent::Event {
            conn_id: id,
            seq: got,
            ..
        } => assert_eq!((id, got), (conn_id, seq)),
        other => panic!("expected the event, got {other:?}"),
    }
    drop(viewer);
}

/// Runs only as a child of the test below: a source on the SDK that publishes
/// to its live feed while it's watched.
#[tokio::test]
#[ignore = "runs as a child process of the hub SDK tests"]
async fn sdk_live_feed_child() {
    use flwrs_plugin::plugin::core::{
        ConnectionConfig, FieldDefinition, InitializeRequest, SchemaDefinition,
    };
    use flwrs_plugin::plugin::error::{InitializeError, ShutdownError, SourceError};
    use flwrs_plugin::plugin::live::LiveFeedPublisher;
    use flwrs_plugin::schema::protocol::log_level::Enum as Level;
    use flwrs_plugin::source::local_sink::LocalSink;
    use flwrs_plugin::source::plugin::Source;
    use flwrs_plugin::source::runner::{SourceRunner, SourceRunnerConfig};

    struct Live(LiveFeedPublisher);
    impl Source for Live {
        fn initialize(
            &mut self,
            id: String,
            _: Level,
            _: LocalSink,
        ) -> Result<InitializeRequest, InitializeError> {
            let schema = SchemaDefinition::new().add_field(
                FieldDefinition::new()
                    .with_key("text".into())
                    .with_type(field_type::Enum::String),
            );
            Ok(InitializeRequest::new()
                .with_id(id)
                .with_version("1.0.0".into())
                .with_out_schema(schema)
                .with_live_feed(self.0.clone()))
        }
        fn shutdown(&mut self) -> Result<(), ShutdownError> {
            Ok(())
        }
        fn version(&self) -> String {
            "1.0.0".into()
        }
        async fn run(&self) -> Result<(), SourceError> {
            loop {
                if self.0.is_watched("stats") {
                    self.0.publish(
                        "stats",
                        br#"{"fps":5}"#.to_vec(),
                        Some(std::time::SystemTime::now()),
                    );
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }

    let Ok(port) = std::env::var(PORT_ENV) else {
        return;
    };
    let live = LiveFeedPublisher::new();
    live.announce("stats", "application/json").unwrap();
    let mut runner = SourceRunner::initialize(
        Live(live),
        SourceRunnerConfig {
            plugin_id: "live".into(),
            log_level: Level::Info,
            hub_connection: ConnectionConfig::new("127.0.0.1", port.parse().unwrap()),
        },
    )
    .await
    .unwrap();
    runner.run().await.unwrap();
}

#[tokio::test]
async fn a_real_sdk_plugin_feeds_a_viewer() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("live", PluginType::Source));
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "modules::hub::tests::sdk_live_feed_child",
            "--exact",
            "--ignored",
            "--test-threads=1",
        ])
        .env(PORT_ENV, hub.hub.local_addr().port().to_string())
        .env("FLWRS_TOKEN", TOKEN)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let HubEvent::Connected { negotiated, .. } = next(&mut link).await else {
        panic!("expected Connected");
    };
    assert!(negotiated.live_feed);
    announced(&hub.hub, "live", "stats").await;
    assert_eq!(
        hub.hub.live().channels("live")[0].media_type,
        "application/json"
    );

    let mut viewer = hub.hub.live().subscribe("live", "stats").unwrap();
    let frame = tokio::time::timeout(WAIT, viewer.next())
        .await
        .expect("no frame from the plugin")
        .unwrap();
    assert_eq!(&frame.data[..], br#"{"fps":5}"#);
    assert!(frame.capture_time.is_some());
    drop(viewer);

    link.shutdown("done").await.unwrap();
    let status = tokio::time::timeout(WAIT, child.wait())
        .await
        .expect("plugin process didn't exit")
        .unwrap();
    assert!(status.success(), "plugin process failed: {status}");
}

mod event_log {
    use super::*;
    use crate::modules::hub::event_log::{EventLogError, EventLogInfo};
    use flwrs_plugin::schema::protocol::{
        EventLogCancel, EventLogEntry, EventLogFeatures, EventLogQuery, EventLogResult,
    };

    fn log_sink() -> Initialize {
        let mut init = with_caps(
            init(PbPluginType::Sink, "dbg", TOKEN),
            &[Capability::EventLog],
        );
        init.event_log = Some(EventLogFeatures { text_search: true });
        init
    }

    fn entries(seqs: &[u64]) -> Vec<EventLogEntry> {
        seqs.iter()
            .map(|s| EventLogEntry {
                log_seq: *s,
                ..Default::default()
            })
            .collect()
    }

    fn query(follow: bool) -> EventLogQuery {
        EventLogQuery {
            limit: 10,
            newest_first: true,
            follow,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn queries_go_to_the_plugin_and_results_come_back() {
        let hub = start_hub(config()).await;
        let mut link = hub.hub.expect(expected("dbg", PluginType::Sink));
        let logs = hub.hub.event_logs();
        assert_eq!(
            logs.query("dbg", query(false)).err(),
            Some(EventLogError::NoLog)
        );
        let (mut plugin, _, response) = connected(&hub.hub, &mut link, log_sink()).await;
        assert_eq!(response.capabilities, [Capability::EventLog as i32]);
        assert_eq!(logs.info("dbg"), Some(EventLogInfo { text_search: true }));
        assert_eq!(link.sender().event_log(), logs.info("dbg"));

        // A page.
        let mut open = logs.query("dbg", query(false)).unwrap();
        let asked: EventLogQuery = plugin.recv_msg().await;
        assert!(asked.query_id > 0 && asked.limit == 10 && !asked.follow);
        plugin
            .send(&EventLogResult {
                query_id: asked.query_id,
                log_id: "L".into(),
                entries: entries(&[3, 2]),
                more: true,
                done: true,
                ..Default::default()
            })
            .await;
        let page = open.page().await.unwrap();
        assert_eq!((page.entries.len(), page.more, page.done), (2, true, true));
        assert_eq!(open.next().await, Ok(None));
        drop(open); // done: nothing to cancel

        // A follow: updates until it's dropped, which cancels it.
        let mut open = logs.query("dbg", query(true)).unwrap();
        let asked: EventLogQuery = plugin.recv_msg().await;
        assert!(asked.follow);
        for (seqs, done) in [(vec![3], false), (vec![4], false)] {
            plugin
                .send(&EventLogResult {
                    query_id: asked.query_id,
                    log_id: "L".into(),
                    entries: entries(&seqs),
                    done,
                    ..Default::default()
                })
                .await;
        }
        assert_eq!(open.page().await.unwrap().entries[0].log_seq, 3);
        let update = open.next().await.unwrap().unwrap();
        assert_eq!(update.entries[0].log_seq, 4);
        drop(open);
        let cancel: EventLogCancel = plugin.recv_msg().await;
        assert_eq!(cancel.query_id, asked.query_id);
        // A late result for it is ignored.
        plugin
            .send(&EventLogResult {
                query_id: asked.query_id,
                done: true,
                ..Default::default()
            })
            .await;

        // Errors end a query; a lost connection ends the rest.
        let mut failing = logs.query("dbg", query(false)).unwrap();
        let asked: EventLogQuery = plugin.recv_msg().await;
        plugin
            .send(&EventLogResult {
                query_id: asked.query_id,
                error: "no text search".into(),
                done: true,
                ..Default::default()
            })
            .await;
        assert_eq!(
            failing.page().await.err(),
            Some(EventLogError::Failed("no text search".into()))
        );
        let mut open = logs.query("dbg", query(true)).unwrap();
        let _: EventLogQuery = plugin.recv_msg().await;
        drop(plugin);
        assert!(matches!(
            next(&mut link).await,
            HubEvent::Disconnected { .. }
        ));
        assert_eq!(open.next().await, Err(EventLogError::Ended));
        assert_eq!(logs.info("dbg"), None);
    }

    #[tokio::test]
    async fn a_result_without_the_capability_is_a_violation() {
        let hub = start_hub(config()).await;
        let mut link = hub.hub.expect(expected("dbg", PluginType::Sink));
        let (mut plugin, _, _) =
            connected(&hub.hub, &mut link, init(PbPluginType::Sink, "dbg", TOKEN)).await;
        plugin
            .send(&EventLogResult {
                query_id: 1,
                done: true,
                ..Default::default()
            })
            .await;
        plugin.expect_closed().await;
    }
}

mod reservations {
    use super::*;
    use crate::modules::reservations::{NodeDeclared, Resource, ResourceType};
    use flwrs_plugin::plugin::reservations::{location, path};
    use flwrs_plugin::schema::protocol::{Release, Reserve, ReserveResult};

    fn reserving_sink(id: &str) -> Initialize {
        with_caps(sink_init(id, TOKEN), &[Capability::Reservations])
    }

    #[tokio::test]
    async fn requests_are_granted_refused_and_released() {
        let hub = start_hub(config()).await;
        let reservations = hub.hub.reservations();
        // Another scene's node holds a bucket prefix.
        let held = Resource {
            resource_type: ResourceType::Location,
            class: None,
            key: "s3://b/in".into(),
        };
        reservations
            .declare_scene(
                "other",
                &std::collections::BTreeMap::from([(
                    "m".to_string(),
                    NodeDeclared {
                        declared: vec![crate::modules::reservations::Declared {
                            resource: held.clone(),
                            field: "bucket".into(),
                        }],
                        fresh: true,
                    },
                )]),
            )
            .await
            .unwrap();
        let mut link = hub.hub.expect(expected("sink", PluginType::Sink));
        let (mut plugin, _, response) =
            connected(&hub.hub, &mut link, reserving_sink("sink")).await;
        assert_eq!(response.capabilities, [Capability::Reservations as i32]);

        // Inside the held prefix: refused, with who holds it.
        plugin
            .send(&Reserve {
                request_id: 1,
                resources: vec![location("s3://b/in/x"), location("s3://b/out")],
            })
            .await;
        let refused: ReserveResult = plugin.recv_msg().await;
        assert_eq!(refused.request_id, 1);
        assert!(!refused.granted);
        assert_eq!(refused.conflicts.len(), 1);
        assert_eq!(refused.conflicts[0].node_id, "m");
        assert_eq!(refused.conflicts[0].scene_id, "other");
        assert!(reservations.of("scene-1", "sink").requested.is_empty());

        // Elsewhere: granted; a relative path lands in the node's folder.
        plugin
            .send(&Reserve {
                request_id: 2,
                resources: vec![location("S3://b/out/"), path("work")],
            })
            .await;
        let granted: ReserveResult = plugin.recv_msg().await;
        assert!(granted.granted, "{granted:?}");
        let mine = reservations.of("scene-1", "sink").requested;
        assert_eq!(mine.len(), 2);
        assert_eq!(mine[0].key, "s3://b/out");
        assert!(
            std::path::Path::new(&mine[1].key).ends_with("sink/work"),
            "{}",
            mine[1].key
        );

        // A malformed one: an error, nothing taken.
        plugin
            .send(&Reserve {
                request_id: 3,
                resources: vec![location("not a url")],
            })
            .await;
        let bad: ReserveResult = plugin.recv_msg().await;
        assert!(!bad.granted && !bad.error.is_empty());

        // Released one, then all (no answer).
        plugin
            .send(&Release {
                resources: vec![location("s3://b/out")],
            })
            .await;
        eventually("one released", || {
            reservations.of("scene-1", "sink").requested.len() == 1
        })
        .await;
        plugin.send(&Release { resources: vec![] }).await;
        eventually("all released", || {
            reservations.of("scene-1", "sink").requested.is_empty()
        })
        .await;
    }

    #[tokio::test]
    async fn a_reservation_without_the_capability_is_a_violation() {
        let hub = start_hub(config()).await;
        let mut link = hub.hub.expect(expected("sink", PluginType::Sink));
        let (mut plugin, _) = connected_sink(&hub.hub, &mut link).await;
        plugin
            .send(&Reserve {
                request_id: 1,
                resources: vec![location("s3://b")],
            })
            .await;
        match next(&mut link).await {
            HubEvent::Disconnected { reason, .. } => {
                assert!(reason.contains("RESERVATIONS"), "{reason}")
            }
            other => panic!("expected Disconnected, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn remote_nodes_reserve_only_locations() {
        let hub = start_hub(config()).await;
        let reservations = hub.hub.reservations();
        let mut link = hub.hub.expect(ExpectedNode {
            scope: crate::modules::reservations::Scope::Remote,
            ..expected("sink", PluginType::Sink)
        });
        let (mut plugin, _, _) = connected(&hub.hub, &mut link, reserving_sink("sink")).await;
        plugin
            .send(&Reserve {
                request_id: 1,
                resources: vec![path("/data"), location("s3://b")],
            })
            .await;
        let granted: ReserveResult = plugin.recv_msg().await;
        assert!(granted.granted);
        let mine = reservations.of("scene-1", "sink").requested;
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].resource_type, ResourceType::Location);
    }
}

mod state {
    use super::*;
    use crate::modules::plugin_state::{Limits, NodeKey, NodeState};
    use flwrs_plugin::schema::protocol::{
        StateChange, StateCommit, StateGet, StateResult, state_status::Enum as Status,
    };
    use std::sync::Arc;

    fn stateful_sink(id: &str) -> Initialize {
        with_caps(sink_init(id, TOKEN), &[Capability::State])
    }

    fn node_state(
        store: Arc<dyn crate::modules::plugin_state::StateStore>,
        fence: Option<i64>,
    ) -> Arc<NodeState> {
        Arc::new(NodeState::new(
            store,
            NodeKey {
                plugin_id: "counter".into(),
                scene_id: "scene".into(),
                node_id: "sink".into(),
            },
            fence,
            Limits {
                max_keys: 100,
                max_bytes: 10_000,
            },
        ))
    }

    fn commit(request_id: u64, key: &str, value: &str, outbox: &str) -> StateCommit {
        StateCommit {
            request_id,
            changes: vec![StateChange {
                key: key.into(),
                value: value.as_bytes().to_vec(),
                delete: false,
                ttl_ms: 0,
            }],
            outbox_id: outbox.into(),
            outbox_data: format!("out:{value}").into_bytes(),
            slot: None,
        }
    }

    #[tokio::test]
    async fn requests_are_answered_from_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::modules::plugin_state::sqlite_at(dir.path().to_path_buf());
        let hub = start_hub(config()).await;
        let mut link = hub.hub.expect(ExpectedNode {
            state: Some(node_state(store, None)),
            ..expected("sink", PluginType::Sink)
        });
        let (mut plugin, _, response) = connected(&hub.hub, &mut link, stateful_sink("sink")).await;
        assert_eq!(response.capabilities, [Capability::State as i32]);

        plugin.send(&commit(1, "count", "1", "event-1")).await;
        let result: StateResult = plugin.recv_msg().await;
        assert_eq!(result.request_id, 1);
        assert_eq!(result.status, Status::Ok as i32, "{}", result.message);
        assert_eq!((result.usage_keys, result.usage_bytes), (1, 6));

        // A redelivery's commit isn't applied: the recorded outputs come back.
        plugin.send(&commit(2, "count", "2", "event-1")).await;
        let result: StateResult = plugin.recv_msg().await;
        assert_eq!(result.status, Status::AlreadyApplied as i32);
        assert_eq!(result.outbox_data, b"out:1");

        plugin
            .send(&StateGet {
                request_id: 3,
                keys: vec!["count".into(), "missing".into()],
                slot: None,
            })
            .await;
        let result: StateResult = plugin.recv_msg().await;
        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].value, b"1");

        // A key that's too long is refused; the connection stays.
        plugin.send(&commit(4, &"k".repeat(2000), "x", "")).await;
        let result: StateResult = plugin.recv_msg().await;
        assert_eq!(result.status, Status::Refused as i32);
    }

    #[tokio::test]
    async fn requests_naming_a_slot_are_fenced_by_it() {
        use crate::modules::hub::slots::SceneSlots;
        use flwrs_plugin::schema::protocol::SlotClaim;
        let dir = tempfile::tempdir().unwrap();
        let store = crate::modules::plugin_state::sqlite_at(dir.path().to_path_buf());
        let hub = start_hub(config()).await;
        let scene = SceneSlots::new();
        scene.claim(4, 0, 2, 7);
        let mut link = hub.hub.expect(ExpectedNode {
            // Cluster mode: the node's fence set (its slots fence each).
            state: Some(node_state(store.clone(), Some(7))),
            slots: Some(scene.clone()),
            filter_key: Default::default(),
            ..expected("sink", PluginType::Sink)
        });
        let (mut plugin, _, _) = connected(
            &hub.hub,
            &mut link,
            with_caps(
                sink_init("sink", TOKEN),
                &[Capability::State, Capability::Slots],
            ),
        )
        .await;
        let _: SlotClaim = plugin.recv_msg().await;
        let in_slot = |id, slot| StateCommit {
            slot: Some(slot),
            ..commit(id, &format!("k{slot}"), "1", "")
        };
        plugin.send(&in_slot(1, 1)).await;
        let result: StateResult = plugin.recv_msg().await;
        assert_eq!(result.status, Status::Ok as i32, "{}", result.message);
        // A slot not held here: refused before the store sees it.
        plugin.send(&in_slot(2, 3)).await;
        let result: StateResult = plugin.recv_msg().await;
        assert_eq!(result.status, Status::NotHeld as i32);
        // Slot 1's fence raised elsewhere: this instance's commits in it are
        // fenced (and the plugin stopped).
        let key = NodeKey {
            plugin_id: "counter".into(),
            scene_id: "scene".into(),
            node_id: "sink".into(),
        };
        store.claim_slots(&key, &[(1, 9)]).await.unwrap();
        plugin.send(&in_slot(3, 1)).await;
        let result: StateResult = plugin.recv_msg().await;
        assert_eq!(result.status, Status::Fenced as i32, "{}", result.message);
    }

    #[tokio::test]
    async fn state_is_off_for_a_node_that_keeps_none_on_the_server() {
        let hub = start_hub(config()).await;
        let mut link = hub.hub.expect(expected("sink", PluginType::Sink));
        let (mut plugin, _, response) = connected(&hub.hub, &mut link, stateful_sink("sink")).await;
        assert!(response.capabilities.is_empty());
        // Asking anyway is a protocol violation: the connection closes.
        plugin
            .send(&StateGet {
                request_id: 1,
                keys: vec!["k".into()],
                slot: None,
            })
            .await;
        assert!(plugin.recv().await.is_none());
    }

    #[tokio::test]
    async fn a_fenced_node_is_told_and_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::modules::plugin_state::sqlite_at(dir.path().to_path_buf());
        // Another instance took the scene over at epoch 2.
        store
            .claim(
                &NodeKey {
                    plugin_id: "counter".into(),
                    scene_id: "scene".into(),
                    node_id: "sink".into(),
                },
                2,
            )
            .await
            .unwrap();
        let hub = start_hub(config()).await;
        let mut link = hub.hub.expect(ExpectedNode {
            state: Some(node_state(store, Some(1))),
            ..expected("sink", PluginType::Sink)
        });
        let (mut plugin, _, _) = connected(&hub.hub, &mut link, stateful_sink("sink")).await;
        plugin.send(&commit(1, "count", "1", "")).await;
        let result: StateResult = plugin.recv_msg().await;
        assert_eq!(result.status, Status::Fenced as i32);
        // Counted for telemetry (process-wide: other tests may add to it).
        assert!(crate::modules::cluster::fenced_state_commits() >= 1);
        let shutdown: Shutdown = plugin.recv_msg().await;
        assert!(shutdown.reason.contains("epoch 2"), "{}", shutdown.reason);
    }
}

// --- slots ---

#[tokio::test]
async fn slots_are_claimed_stamped_and_released() {
    use crate::modules::hub::slots::SceneSlots;
    use flwrs_plugin::schema::protocol::{SlotClaim, SlotRange, SlotRelease, SlotReleased};
    let hub = start_hub(config()).await;
    let scene = SceneSlots::new();
    scene.claim(4, 0, 2, 5);
    let mut expected = expected("t", PluginType::Transform);
    expected.slots = Some(scene.clone());
    let mut link = hub.hub.expect(expected);
    let (mut plugin, _, response) = connected(
        &hub.hub,
        &mut link,
        with_caps(
            init(PbPluginType::Transform, "t", TOKEN),
            &[Capability::Acks, Capability::Slots],
        ),
    )
    .await;
    assert!(response.capabilities.contains(&(Capability::Slots as i32)));
    // What it holds comes with the acceptance, before any event.
    let claim: SlotClaim = plugin.recv_msg().await;
    assert_eq!(
        (claim.slots, claim.epoch, claim.ranges),
        (4, 5, vec![SlotRange { from: 0, to: 2 }])
    );
    let keyed = |hash: u64| {
        data(
            "x",
            Some(EventMetadata {
                trace_id: "t".into(),
                partition_hash: Some(hash),
                ..Default::default()
            }),
        )
    };
    let sender = link.sender();
    sender.send_event(&keyed(5)).await.unwrap();
    let frame = plugin.recv().await.unwrap();
    assert_eq!((frame.header.slot, frame.header.slot_epoch), (Some(1), 5));
    // A new slot: claimed before its first event.
    scene.claim(4, 2, 3, 6);
    sender.send_event(&keyed(2)).await.unwrap();
    let claim: SlotClaim = plugin.recv_msg().await;
    assert_eq!(
        (claim.epoch, claim.ranges),
        (6, vec![SlotRange { from: 2, to: 3 }])
    );
    let frame = plugin.recv().await.unwrap();
    assert_eq!((frame.header.slot, frame.header.slot_epoch), (Some(2), 6));
    // New traces in a slot it names: refused unless held here.
    let named = |seq: u64, slot: u32| FrameHeader {
        code: MsgCode::Event as i32,
        seq,
        slot: Some(slot),
        ..Default::default()
    };
    let body = Event {
        payload: Some(text_payload("timer")),
    }
    .encode_to_vec();
    plugin.send_raw(&named(1, 3), &body).await;
    let nack: Nack = plugin.recv_msg().await;
    assert_eq!((nack.seq, nack.retry), (1, false));
    plugin.send_raw(&named(2, 1), &body).await;
    match next(&mut link).await {
        HubEvent::Event { event, .. } => {
            assert_eq!(event.metadata.and_then(|m| m.partition_hash), Some(1));
        }
        other => panic!("unexpected {other:?}"),
    }
    // A handover: released once the plugin says so.
    scene.start_release(0, 2);
    let releasing = tokio::spawn({
        let sender = sender.clone();
        async move { sender.slots_released(0, 2).await }
    });
    let release: SlotRelease = plugin.recv_msg().await;
    assert_eq!(release.ranges, vec![SlotRange { from: 0, to: 2 }]);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!releasing.is_finished(), "waits for the plugin");
    plugin
        .send(&SlotReleased {
            request_id: release.request_id,
        })
        .await;
    tokio::time::timeout(WAIT, releasing)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn slots_are_offered_only_to_nodes_of_scenes_holding_them() {
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("t", PluginType::Transform));
    let (_plugin, _, response) = connected(
        &hub.hub,
        &mut link,
        with_caps(
            init(PbPluginType::Transform, "t", TOKEN),
            &[Capability::Slots],
        ),
    )
    .await;
    assert!(!response.capabilities.contains(&(Capability::Slots as i32)));
}

// --- blobs (BLOB_REF) ---

#[tokio::test]
async fn blobs_are_written_sent_as_events_and_read_back() {
    use flwrs_plugin::schema::payload::{BlobRef, blob_ref::Access};
    use flwrs_plugin::schema::protocol::{
        BlobCreate, BlobCreated, BlobData, BlobRead, BlobWrite, BlobWritten,
    };
    let _store = crate::modules::blobs::testing::store();
    let hub = start_hub(config()).await;
    let mut node = expected("src", PluginType::Source);
    node.max_event_bytes = Some(64);
    node.blob_fallback = true;
    let mut link = hub.hub.expect(node);
    let (mut plugin, _, response) = connected(
        &hub.hub,
        &mut link,
        with_caps(
            init(PbPluginType::Source, "src", TOKEN),
            &[Capability::Acks, Capability::BlobRef],
        ),
    )
    .await;
    // The plugin learns its limit and that it may fall back to blobs.
    assert!(
        response
            .capabilities
            .contains(&(Capability::BlobRef as i32))
    );
    assert_eq!(
        (response.max_event_bytes, response.blob_fallback),
        (64, true)
    );

    // An event too large to send whole, written to a blob through the hub.
    let body = Event {
        payload: Some(text_payload(&"x".repeat(500))),
    }
    .encode_to_vec();
    plugin
        .send(&BlobCreate {
            request_id: 7,
            size: body.len() as u64,
            ..Default::default()
        })
        .await;
    let created: BlobCreated = plugin.recv_msg().await;
    assert_eq!((created.request_id, created.error.as_str()), (7, ""));
    let blob = created.blob.unwrap();
    for (i, part) in body.chunks(200).enumerate() {
        plugin
            .send(&BlobWrite {
                blob_id: blob.id.clone(),
                offset: (i * 200) as u64,
                data: part.to_vec(),
                last: (i + 1) * 200 >= body.len(),
            })
            .await;
    }
    let written: BlobWritten = plugin.recv_msg().await;
    assert_eq!(written.error, "");

    let header = |seq| FrameHeader {
        code: MsgCode::Event as i32,
        seq,
        blob: true,
        ..Default::default()
    };
    plugin.send_raw(&header(1), &blob.encode_to_vec()).await;
    let event = match next(&mut link).await {
        HubEvent::Event { event, size, .. } => {
            assert!(event.blob);
            assert_eq!(size, event.body.len(), "counted as the reference");
            event
        }
        other => panic!("expected the blob event, got {other:?}"),
    };
    assert_eq!(
        event.payload_of().await.unwrap(),
        text_payload(&"x".repeat(500))
    );
    // A reference to no blob is refused for good.
    let missing = BlobRef {
        id: "20200101-01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        size: 3,
        ..Default::default()
    };
    plugin.send_raw(&header(2), &missing.encode_to_vec()).await;
    let nack: Nack = plugin.recv_msg().await;
    assert_eq!((nack.seq, nack.retry), (2, false));
    // So is the one it just sent, named again (a blob is sent once), and a
    // blob another connection made.
    plugin.send_raw(&header(3), &blob.encode_to_vec()).await;
    let nack: Nack = plugin.recv_msg().await;
    assert_eq!((nack.seq, nack.retry), (3, false));
    assert!(nack.reason.contains("didn't create"), "{}", nack.reason);
    let other = crate::modules::blobs::get()
        .unwrap()
        .put(b"abc".to_vec(), "")
        .await
        .unwrap();
    plugin.send_raw(&header(4), &other.encode_to_vec()).await;
    let nack: Nack = plugin.recv_msg().await;
    assert_eq!((nack.seq, nack.retry), (4, false));
    crate::modules::blobs::get()
        .unwrap()
        .delete(&other.id)
        .await;

    // A sink without BLOB_REF can't take it: the deliverer dead-letters it.
    let mut sink_link = hub.hub.expect(expected("sink", PluginType::Sink));
    let (sink, _) = connected_sink(&hub.hub, &mut sink_link).await;
    let sender = sink_link.sender();
    assert!(matches!(
        sender.send_event(&event).await,
        Err(HubError::Invalid(e)) if e.contains("BLOB_REF")
    ));
    drop(sink);
    assert!(matches!(
        next(&mut sink_link).await,
        HubEvent::Disconnected { .. }
    ));

    // One with it gets the reference, with a path (a local plugin), and can
    // read it through the hub too.
    let (mut sink, _, _) = connected(
        &hub.hub,
        &mut sink_link,
        with_caps(sink_init("sink", TOKEN), &[Capability::BlobRef]),
    )
    .await;
    sender.send_event(&event).await.unwrap();
    let frame = sink.recv().await.unwrap();
    assert!(frame.header.blob);
    let got = BlobRef::decode(frame.body.clone()).unwrap();
    assert_eq!(
        (got.id.as_str(), got.size),
        (blob.id.as_str(), body.len() as u64)
    );
    let Some(Access::Path(path)) = &got.access else {
        panic!("{got:?}")
    };
    assert_eq!(std::fs::read(path).unwrap(), body);
    sink.send(&BlobRead {
        request_id: 1,
        blob_id: got.id.clone(),
        offset: 10,
        max_bytes: 5,
    })
    .await;
    let data: BlobData = sink.recv_msg().await;
    assert_eq!((data.data.as_slice(), data.eof), (&body[10..15], false));

    // Delivered: the blob goes.
    crate::modules::blobs::get().unwrap().delete(&got.id).await;
    sink.send(&BlobRead {
        request_id: 2,
        blob_id: got.id,
        ..Default::default()
    })
    .await;
    let data: BlobData = sink.recv_msg().await;
    assert!(data.error.contains("gone"), "{}", data.error);
}

#[tokio::test]
async fn blob_messages_need_the_capability() {
    let _store = crate::modules::blobs::testing::store();
    let hub = start_hub(config()).await;
    let mut link = hub.hub.expect(expected("src", PluginType::Source));
    let (mut plugin, _, response) = connected(
        &hub.hub,
        &mut link,
        init(PbPluginType::Source, "src", TOKEN),
    )
    .await;
    assert!(!response.blob_fallback);
    plugin
        .send(&flwrs_plugin::schema::protocol::BlobCreate {
            request_id: 1,
            size: 3,
            ..Default::default()
        })
        .await;
    // A protocol violation: closed.
    plugin.expect_closed().await;
}

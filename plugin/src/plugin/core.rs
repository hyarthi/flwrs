use crate::plugin::event_log::EventLog;
use crate::plugin::fence::Fence;
use crate::plugin::frame::PROTOCOL_VERSION;
use crate::plugin::live::LiveFeedPublisher;
use crate::plugin::msg_client::{Connector, HubClient};
use crate::plugin::reservations::Reservations;
use crate::plugin::slots::Slots;
use crate::plugin::state::State;
use crate::plugin::trace::TraceContext;
use crate::schema::payload::PluginPayload;
use crate::schema::payload::{
    FieldDefinition as PbFieldDefinition, SchemaDefinition as PbSchemaDefinition,
    field_type::Enum as FieldType,
};
use crate::schema::protocol::{
    EventMetadata, Initialize, capability::Enum as Capability, plugin_type::Enum as PluginType,
};
use prost::alloc::boxed::Box as PbBox;
use std::time::Duration;

/// A data event received from the hub.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct InboundEvent {
    /// The hub's sequence number for this event on this connection.
    pub seq: u64,
    /// Delivery attempt: 1 for the first; higher means it may be a duplicate.
    pub attempt: u32,
    /// The hub's routing metadata (event id, trace id, hops, …).
    pub metadata: Option<EventMetadata>,
    pub payload: PluginPayload,
    /// With `SLOTS`: the slot it belongs to (`None` without the capability).
    pub slot: Option<u32>,
    /// With `SLOTS`: the epoch the slot is held at here.
    pub slot_epoch: u64,
    /// The connection it arrived on (seq numbers are per connection).
    pub(crate) conn_id: u64,
    /// Sent as a blob (`BLOB_REF`): the runner reads it into `payload`
    /// before the plugin sees the event.
    pub(crate) blob: Option<Box<crate::schema::payload::BlobRef>>,
    /// Its trace is recorded: the span it's handled in.
    pub(crate) trace: Option<Box<TraceContext>>,
}

impl InboundEvent {
    /// The span this event is handled in, if its trace is recorded: for work
    /// on it in another task ([`trace::start_in`](crate::plugin::trace::start_in)).
    pub fn trace(&self) -> Option<&TraceContext> {
        self.trace.as_deref()
    }

    /// Tests: an event of a recorded trace.
    #[doc(hidden)]
    pub fn traced(mut self, context: TraceContext) -> Self {
        self.trace = Some(Box::new(context));
        self
    }

    /// A reference to this event, for a transform that emits an output for it
    /// later (an accumulator), through `LocalSink::emit_linked`.
    pub fn input_ref(&self) -> InputRef {
        InputRef {
            conn_id: self.conn_id,
            seq: self.seq,
        }
    }
}

/// Why an emitted event wasn't confirmed by the hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unconfirmed {
    /// The hub answered with a NACK; `retry`: it may take the event if it's
    /// sent again later.
    Refused { reason: String, retry: bool },
    /// The connection to the hub was lost before an answer came.
    Lost,
}

impl std::fmt::Display for Unconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unconfirmed::Refused { reason, .. } => f.write_str(reason),
            Unconfirmed::Lost => f.write_str("the connection to the hub was lost"),
        }
    }
}

impl std::error::Error for Unconfirmed {}

/// Which input an output belongs to (see [`InboundEvent::input_ref`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputRef {
    pub(crate) conn_id: u64,
    pub(crate) seq: u64,
}

pub struct InitializeRequest {
    id: String,
    version: String,
    in_schema: SchemaDefinition,
    out_schema: SchemaDefinition,
    live_feed: Option<LiveFeedPublisher>,
    event_log: Option<EventLog>,
    reservations: Option<Reservations>,
    state: Option<State>,
    fence: Option<Fence>,
    slots: Option<Slots>,
    blobs: crate::plugin::blob::Blobs,
}

impl InitializeRequest {
    pub fn new() -> Self {
        Self {
            id: String::new(),
            version: String::new(),
            in_schema: SchemaDefinition::new(),
            out_schema: SchemaDefinition::new(),
            live_feed: None,
            event_log: None,
            reservations: None,
            state: None,
            fence: None,
            slots: None,
            blobs: crate::plugin::blob::Blobs::new(),
        }
    }

    /// The plugin's blobs (capability `BLOB_REF`, always offered): reading
    /// and making blobs for `BLOB_REF` fields. The runners use it for blob
    /// events on their own.
    pub fn blobs(&self) -> crate::plugin::blob::Blobs {
        self.blobs.clone()
    }

    pub fn with_id(mut self, id: String) -> Self {
        self.id = id;
        self
    }

    pub fn with_version(mut self, version: String) -> Self {
        self.version = version;
        self
    }

    /// Sets both the input and output schema. Use this for sinks (input) and
    /// sources (output); transforms should set each side explicitly.
    pub fn with_schema(mut self, schema: SchemaDefinition) -> Self {
        self.in_schema = schema.clone();
        self.out_schema = schema;
        self
    }

    /// Schema of payloads the plugin accepts (sinks, transforms).
    pub fn with_in_schema(mut self, schema: SchemaDefinition) -> Self {
        self.in_schema = schema;
        self
    }

    /// Schema of payloads the plugin produces (sources, transforms).
    pub fn with_out_schema(mut self, schema: SchemaDefinition) -> Self {
        self.out_schema = schema;
        self
    }

    /// Offers the `LIVE_FEED` capability, with `publisher` as the plugin's
    /// handle to it (it's cheap to clone: keep one where the work happens).
    pub fn with_live_feed(mut self, publisher: LiveFeedPublisher) -> Self {
        self.live_feed = Some(publisher);
        self
    }

    /// The publisher the runner connects to the hub client.
    pub(crate) fn live_feed(&self) -> Option<LiveFeedPublisher> {
        self.live_feed.clone()
    }

    /// Offers the `EVENT_LOG` capability: the hub may read `log`.
    pub fn with_event_log(mut self, log: EventLog) -> Self {
        self.event_log = Some(log);
        self
    }

    /// The event log the runner connects to the hub client.
    pub(crate) fn event_log(&self) -> Option<EventLog> {
        self.event_log.clone()
    }

    /// Offers the `RESERVATIONS` capability: the plugin reserves resources
    /// through `reservations` while it runs.
    pub fn with_reservations(mut self, reservations: Reservations) -> Self {
        self.reservations = Some(reservations);
        self
    }

    /// The reservations handle the runner connects to the hub client.
    pub(crate) fn reservations(&self) -> Option<Reservations> {
        self.reservations.clone()
    }

    /// Offers the `STATE` capability: the node's state kept by the hub,
    /// through `state`, when the node is set to keep it there.
    pub fn with_state(mut self, state: State) -> Self {
        self.state = Some(state);
        self
    }

    /// Follows the node's ownership epoch (`InitializeResponse.fence`) in
    /// `fence`: for a plugin fencing a durable store of its own.
    pub fn with_fence(mut self, fence: Fence) -> Self {
        self.fence = Some(fence);
        self
    }

    /// Offers the `SLOTS` capability: the hub names the slots the plugin
    /// handles here, kept in `slots`; the runner calls the plugin's
    /// `claim_slots` / `release_slots` hooks.
    pub fn with_slots(mut self, slots: Slots) -> Self {
        self.slots = Some(slots);
        self
    }

    /// The slots handle the runner connects to the hub client.
    pub(crate) fn slots(&self) -> Option<Slots> {
        self.slots.clone()
    }

    /// The fence the runner connects to the hub client.
    pub(crate) fn fence(&self) -> Option<Fence> {
        self.fence.clone()
    }

    /// The state handle the runner connects to the hub client.
    pub(crate) fn state(&self) -> Option<State> {
        self.state.clone()
    }
}

impl Default for InitializeRequest {
    fn default() -> Self {
        Self::new()
    }
}

impl InitializeRequest {
    /// The protocol message for a plugin of `plugin_type`. The runner fills in
    /// the token and the consumer window. Only the schemas the type uses are
    /// sent: `in` for sinks and transforms, `out` for sources and transforms.
    pub(crate) fn into_initialize(self, plugin_type: PluginType) -> Initialize {
        let (in_schema, out_schema) = match plugin_type {
            PluginType::Sink => (Some(self.in_schema.into()), None),
            PluginType::Source => (None, Some(self.out_schema.into())),
            _ => (Some(self.in_schema.into()), Some(self.out_schema.into())),
        };
        let mut capabilities = vec![
            Capability::Acks as i32,
            Capability::Credits as i32,
            Capability::CreditBytes as i32,
            Capability::Redirect as i32,
            Capability::BlobRef as i32,
            Capability::Tracing as i32,
        ];
        if self.live_feed.is_some() {
            capabilities.push(Capability::LiveFeed as i32);
        }
        if self.reservations.is_some() {
            capabilities.push(Capability::Reservations as i32);
        }
        if self.slots.is_some() {
            capabilities.push(Capability::Slots as i32);
        }
        let state = self.state.as_ref().map(|state| {
            capabilities.push(Capability::State as i32);
            state.options()
        });
        let event_log = self.event_log.as_ref().map(|log| {
            capabilities.push(Capability::EventLog as i32);
            log.features()
        });
        Initialize {
            instance_id: self.id,
            plugin_version: self.version,
            plugin_type: plugin_type as i32,
            token: String::new(),
            in_schema,
            out_schema,
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
            capabilities,
            max_unacked: 0,
            max_unacked_bytes: 0,
            event_log,
            state,
        }
    }
}

#[derive(Clone, Default)]
pub struct SchemaDefinition {
    fields: Vec<FieldDefinition>,
}

impl SchemaDefinition {
    pub fn new() -> Self {
        Self { fields: Vec::new() }
    }

    pub fn add_field(mut self, field: FieldDefinition) -> Self {
        self.fields.push(field);
        self
    }

    pub fn with_fields(mut self, fields: Vec<FieldDefinition>) -> Self {
        self.fields = fields;
        self
    }

    pub fn remove_field(mut self, idx: usize) -> Self {
        self.fields.remove(idx);
        self
    }
}

impl From<SchemaDefinition> for PbSchemaDefinition {
    fn from(schema: SchemaDefinition) -> Self {
        PbSchemaDefinition {
            fields: schema
                .fields
                .into_iter()
                .map(|field| field.into())
                .collect(),
        }
    }
}

#[derive(Clone)]
pub struct FieldDefinition {
    key: String,
    description: Option<String>,
    type_: FieldType,
    nested_type_definition: Option<Box<FieldDefinition>>,
    object_fields: Option<Vec<FieldDefinition>>,
    content_type: Option<String>,
}

impl FieldDefinition {
    pub fn new() -> Self {
        Self {
            key: String::new(),
            description: None,
            type_: FieldType::Undefined,
            nested_type_definition: None,
            object_fields: None,
            content_type: None,
        }
    }

    pub fn with_key(mut self, key: String) -> Self {
        self.key = key;
        self
    }

    pub fn with_description(mut self, description: String) -> Self {
        self.description = Some(description);
        self
    }

    pub fn with_type(mut self, type_: FieldType) -> Self {
        self.type_ = type_;
        self
    }

    pub fn with_nested_type_definition(mut self, definition: FieldDefinition) -> Self {
        self.nested_type_definition = Some(Box::new(definition));
        self
    }

    pub fn with_object_fields(mut self, fields: Vec<FieldDefinition>) -> Self {
        self.object_fields = Some(fields);
        self
    }

    /// BYTES only: the media type of the bytes, e.g. `image/jpeg`.
    pub fn with_content_type(mut self, content_type: impl Into<String>) -> Self {
        self.content_type = Some(content_type.into());
        self
    }
}

impl From<FieldDefinition> for PbFieldDefinition {
    fn from(field: FieldDefinition) -> Self {
        PbFieldDefinition {
            key: field.key,
            r#type: field.type_ as i32,
            description: field.description.unwrap_or_default(),
            nested_type_definition: field
                .nested_type_definition
                .map(|t| PbBox::new((*t).into())),
            object_fields: field
                .object_fields
                .unwrap_or_default()
                .into_iter()
                .map(Into::into)
                .collect(),
            content_type: field.content_type.unwrap_or_default(),
        }
    }
}

impl From<PbFieldDefinition> for FieldDefinition {
    /// A protobuf definition (e.g. parsed from JSON with
    /// `schema::rules::parse_json`) as a builder.
    fn from(field: PbFieldDefinition) -> Self {
        let type_ = field.r#type();
        Self {
            key: field.key,
            description: Some(field.description).filter(|d| !d.is_empty()),
            type_,
            nested_type_definition: field
                .nested_type_definition
                .map(|t| Box::new(FieldDefinition::from(*t))),
            object_fields: Some(field.object_fields)
                .filter(|f| !f.is_empty())
                .map(|f| f.into_iter().map(Into::into).collect()),
            content_type: Some(field.content_type).filter(|c| !c.is_empty()),
        }
    }
}

impl From<PbSchemaDefinition> for SchemaDefinition {
    /// A protobuf schema (e.g. one a node's settings carry, parsed with
    /// `schema::rules::parse_json`) as a builder, to declare in `Initialize`.
    fn from(schema: PbSchemaDefinition) -> Self {
        Self {
            fields: schema.fields.into_iter().map(Into::into).collect(),
        }
    }
}

impl Default for FieldDefinition {
    fn default() -> Self {
        Self::new()
    }
}

/// Environment variable a plugin reads its connection token from.
pub const TOKEN_ENV: &str = "FLWRS_TOKEN";

/// The bootstrap arguments the server passes to every local plugin (as
/// `--<name> <value>`), so a node's launch args can't set them.
pub const BOOTSTRAP_ARGS: [&str; 5] = ["id", "host", "port", "log-level", "token"];

/// Longest wait between reconnect attempts that the protocol allows. The hub's
/// reconnect timeout is set above this, so a reconnecting plugin isn't killed.
pub const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);

/// How to reach the hub and authenticate to it.
#[derive(Clone, Debug)]
pub struct ConnectionConfig {
    /// The hub: one host, or several separated by commas (the hubs of a
    /// cluster, tried in turn; see [`ConnectionConfig::hubs`]).
    pub host: String,
    /// The hub's port: one for every host, or one per host (commas).
    pub port: HubPorts,
    /// Connection token. If `None`, the runner reads [`TOKEN_ENV`]. Prefer the
    /// environment over a command-line argument: arguments show up in `ps`.
    pub token: Option<String>,
    pub reconnect: ReconnectPolicy,
    /// Connect to the hub's TLS listener. `None` = from the `FLWRS_TLS_*`
    /// environment variables, if `FLWRS_TLS_CA` is set; else plain TCP.
    #[cfg(feature = "tls")]
    pub tls: Option<crate::plugin::tls::TlsSettings>,
}

impl ConnectionConfig {
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self::with_ports(host, HubPorts::One(port))
    }

    /// Several hubs: `host` and `port` as [`hub_list`] takes them.
    pub fn with_ports(host: impl Into<String>, port: HubPorts) -> Self {
        Self {
            host: host.into(),
            port,
            token: None,
            reconnect: ReconnectPolicy::default(),
            #[cfg(feature = "tls")]
            tls: None,
        }
    }

    /// Connect over TLS (see [`crate::plugin::tls::TlsSettings`]).
    #[cfg(feature = "tls")]
    pub fn with_tls(mut self, tls: crate::plugin::tls::TlsSettings) -> Self {
        self.tls = Some(tls);
        self
    }

    pub fn with_token(mut self, token: Option<String>) -> Self {
        self.token = token;
        self
    }

    pub fn with_reconnect(mut self, reconnect: ReconnectPolicy) -> Self {
        self.reconnect = reconnect;
        self
    }

    /// The configured hubs, in order.
    pub fn hubs(&self) -> Result<Vec<(String, u16)>, String> {
        hub_list(&self.host, &self.port)
    }

    /// The connection a runner for `plugin_type` uses.
    pub(crate) fn client(
        &self,
        plugin_type: PluginType,
    ) -> Result<std::sync::Arc<HubClient>, crate::plugin::error::Error> {
        let hubs = self
            .hubs()
            .map_err(|e| crate::plugin::error::Error::IOError(io_invalid(e)))?;
        #[cfg(feature = "tls")]
        let connector = match self
            .tls
            .clone()
            .or_else(crate::plugin::tls::TlsSettings::from_env)
        {
            Some(settings) => Connector::Tls(std::sync::Arc::new(
                crate::plugin::tls::ClientTls::new(&settings, &hubs[0].0)?,
            )),
            None => Connector::Plain,
        };
        #[cfg(not(feature = "tls"))]
        let connector = Connector::Plain;
        Ok(HubClient::new(hubs, plugin_type, connector))
    }

    /// The configured token, else [`TOKEN_ENV`], else empty (the hub will
    /// reject the connection).
    pub(crate) fn resolved_token(&self) -> String {
        self.token
            .clone()
            .or_else(|| std::env::var(TOKEN_ENV).ok())
            .unwrap_or_default()
    }
}

/// Backoff between attempts to (re)connect to the hub: starts at
/// `initial_delay`, doubles after each failed attempt up to `max_delay`
/// (capped at [`MAX_RECONNECT_DELAY`]), with ±10 % jitter. It resets once the
/// hub has accepted the plugin (`InitializeResponse`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReconnectPolicy {
    pub initial_delay: Duration,
    pub max_delay: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            initial_delay: Duration::from_secs(1),
            max_delay: MAX_RECONNECT_DELAY,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protobuf_schemas_round_trip_through_the_builder() {
        let pb = crate::schema::rules::parse_json(
            r#"{"fields": [
                {"key": "text", "type": "STRING", "description": "a text"},
                {"key": "raw", "type": "BYTES", "content_type": "image/png"},
                {"key": "doc", "type": "OBJECT", "object_fields": [{"key": "n", "type": "U64"}]},
                {"key": "tags", "type": "MAP", "nested_type_definition": {"type": "STRING"}}
            ]}"#,
        )
        .unwrap();
        let back: PbSchemaDefinition = SchemaDefinition::from(pb.clone()).into();
        assert_eq!(back, pb);
    }
}

/// The hub's port(s) in a [`ConnectionConfig`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubPorts {
    /// The same port on every host.
    One(u16),
    /// One per host, in order.
    Each(Vec<u16>),
}

impl std::str::FromStr for HubPorts {
    type Err = String;

    /// `7400`, or `7400,7401,…` (a port per host).
    fn from_str(text: &str) -> Result<Self, String> {
        let ports = text
            .split(',')
            .map(|p| {
                p.trim()
                    .parse::<u16>()
                    .map_err(|_| format!("{:?} isn't a port", p.trim()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(match ports.as_slice() {
            [port] => HubPorts::One(*port),
            _ => HubPorts::Each(ports),
        })
    }
}

impl From<u16> for HubPorts {
    fn from(port: u16) -> Self {
        HubPorts::One(port)
    }
}

/// The hubs `--host` and `--port` name: hosts separated by commas (IPv6
/// addresses as they are or in brackets), and one port for all of them or
/// one per host.
pub fn hub_list(hosts: &str, ports: &HubPorts) -> Result<Vec<(String, u16)>, String> {
    let hosts: Vec<String> = hosts
        .split(',')
        .map(|h| {
            let h = h.trim();
            h.strip_prefix('[')
                .and_then(|h| h.strip_suffix(']'))
                .unwrap_or(h)
                .to_string()
        })
        .collect();
    if let Some(blank) = hosts.iter().position(String::is_empty) {
        return Err(format!("host {} of --host is empty", blank + 1));
    }
    match ports {
        HubPorts::One(0) => Err("the hub's port can't be 0".into()),
        HubPorts::One(port) => Ok(hosts.into_iter().map(|h| (h, *port)).collect()),
        HubPorts::Each(each) if each.len() != hosts.len() => Err(format!(
            "{} hosts and {} ports: give one port, or one per host",
            hosts.len(),
            each.len()
        )),
        HubPorts::Each(each) if each.contains(&0) => Err("the hub's port can't be 0".into()),
        HubPorts::Each(each) => Ok(hosts.into_iter().zip(each.iter().copied()).collect()),
    }
}

fn io_invalid(what: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, what)
}

//! What the orchestrator asks for: the load generator's set-up (a scenario's
//! `[load]`, placeholders filled in) and its phases.

use serde::{Deserialize, Serialize};

/// The set-up: where to listen, what to send to, what to receive from.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    /// The address receivers and the broker listen on.
    #[serde(default = "any_host")]
    pub bind_host: String,
    /// An embedded MQTT broker (MQTT 5 and 3.1.1 listeners).
    #[serde(default)]
    pub broker: bool,
    #[serde(default)]
    pub receivers: Vec<Receiver>,
    pub injector: Option<Injector>,
    #[serde(default)]
    pub payload: Payload,
    /// How many times each event is expected to arrive (fan-out × subscribers).
    #[serde(default = "one")]
    pub copies: u32,
    /// Events are told apart by their id (`bid`): loss and per-event latency.
    /// Off for sinks fed by aggregations or sources that make their own events:
    /// arrivals are counted by when they arrive.
    #[serde(default = "yes")]
    pub correlate: bool,
    /// The target's clock minus this one's, in nanoseconds: for events that
    /// carry the target's time (a ticker's `tick_time`).
    #[serde(default)]
    pub clock_offset_ns: i64,
    /// An event not complete after this long is given up (closed loop).
    #[serde(default = "give_up")]
    pub timeout_ms: u64,
}

fn any_host() -> String {
    "0.0.0.0".into()
}
fn one() -> u32 {
    1
}
fn yes() -> bool {
    true
}
fn give_up() -> u64 {
    10_000
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Receiver {
    /// An HTTP server: every request's body is an event (an HTTP sink's).
    Http,
    /// A WebSocket server: every message is an event (a WebSocket sink's);
    /// with `reply_id_path`, each is answered `{"<path>": <id>}`, the id read
    /// at the same dot path in the message.
    Ws {
        #[serde(default)]
        reply_id_path: Option<String>,
    },
    /// A subscriber on the embedded broker (an MQTT sink's messages).
    Mqtt { filter: String, qos: u8 },
    /// SSE subscribers (an HTTP push sink's).
    Sse { url: String, count: u32 },
    /// WebSocket subscribers (a WebSocket push sink's).
    WsClient { url: String, count: u32 },
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Injector {
    /// HTTP POSTs over keep-alive connections, one request at a time each,
    /// spread over the URLs (several replicas of a scene).
    Http {
        urls: Vec<String>,
        connections: u32,
        #[serde(default = "json")]
        content_type: String,
    },
    /// WebSocket text messages over connections spread over the URLs.
    Ws { urls: Vec<String>, connections: u32 },
    /// Publishes to the embedded broker: `topic` with `{key}` replaced by
    /// the event's device.
    Mqtt {
        topic: String,
        qos: u8,
        #[serde(default = "one")]
        connections: u32,
    },
}

fn json() -> String {
    "application/json".into()
}

/// The events sent: `{"bid", "bt", "device", "v", "readings"?, "pad"}`.
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields, default)]
pub struct Payload {
    /// Rough size of each event's JSON (padded up to it).
    pub bytes: usize,
    /// Devices the events cycle through (`d0` … ; keys for state and topics).
    pub keys: u32,
    /// Entries in a `readings` array of `{"t", "v"}` (0: no array).
    pub readings: u32,
}

impl Default for Payload {
    fn default() -> Self {
        Self {
            bytes: 100,
            keys: 1,
            readings: 0,
        }
    }
}

// No `deny_unknown_fields`: serde doesn't combine it with `flatten`.
#[derive(Debug, Deserialize, Serialize, Clone)]
/// A phase: `idle`, `steady` (nothing sent), `max_c<N>` (closed loop),
/// `rate_<R>` (open loop).
pub struct Phase {
    pub name: String,
    #[serde(flatten)]
    pub load: Load,
    pub warmup_s: f64,
    pub duration_s: f64,
    /// How long to wait for events still on their way after sending stops.
    pub drain_s: f64,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(tag = "model", rename_all = "snake_case")]
pub enum Load {
    /// At most `concurrency` events on their way at once, end to end.
    Closed { concurrency: u32 },
    /// `rate` events a second on a fixed schedule (latency from the schedule).
    Open { rate: f64 },
    /// Nothing sent: the idle cost, or what a source makes by itself.
    Idle,
}

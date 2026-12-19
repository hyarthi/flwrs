//! Scene tunnels: publish / subscribe between scenes, and within one. Two
//! **built-in** node types the director runs itself (no plugin process, no
//! hub connection):
//!
//! - a **tunnel sink** (`flwrs.tunnel-sink`, settings `broadcast_id` and
//!   `schema`) takes events like any sink and publishes each to every tunnel
//!   source with its broadcast id. Broadcast ids are unique server-wide: at
//!   most one sink per id among the saved scenes;
//! - a **tunnel source** (`flwrs.tunnel-source`, setting `broadcast_id`)
//!   emits its sink's events downstream, through its own out-edges. Any
//!   number per id, in any scene, the sink's own included. Its `schema` is a
//!   copy of its sink's, kept current by the server (so mappings, checks and
//!   the director type its output like any node's).
//!
//! How a sink's events reach its sources is the sink's `transport`:
//! `push` (the default: into each running source's queue, across instances
//! in a cluster) or `log` (appended to a log in a store, which each source
//! reads from its own position; `director/tunnel_log/`). A source keeps a
//! server-kept copy of its sink's transport too, and picks where it starts
//! reading a log (`start_from`).
//!
//! The built-ins are served by the plugin registry under reserved ids (a
//! package id can't contain a dot), so node validation, `check`, exports
//! and the editor treat them like plugins. What runs them is the director's
//! (`director/tunnel.rs`).

use crate::modules::builtin;
use crate::modules::plugin::service::Plugin;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::LazyLock;
use std::time::Duration;

/// A log's default retention, by age.
pub(crate) const DEFAULT_RETENTION: &str = "1d";
/// A log's default retention, by size (bytes).
pub(crate) const DEFAULT_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// The shortest retention a log may have.
const MIN_RETENTION: Duration = Duration::from_secs(60);
/// The smallest size limit a log may have.
const MIN_MAX_BYTES: u64 = 1024 * 1024;

/// How a tunnel sink's events reach its sources (a sink's `transport`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Transport {
    /// Into each subscribed source's queue.
    #[default]
    Push,
    /// Appended to a log each source reads from its own position.
    Log {
        /// The store holding it (`[stores]`); else `[director]
        /// tunnel_store`, else `[director] queue_store`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        store: Option<String>,
        /// Events older than this are dropped (`1d`, `12h`, …).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retention: Option<String>,
        /// The oldest events are dropped past this many bytes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u64>,
    },
}

/// A log's settings, resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogSettings {
    /// `None`: the default tunnel store.
    pub store: Option<String>,
    pub retention: Duration,
    pub max_bytes: u64,
}

impl Transport {
    /// A node's transport: a sink's own, a source's copy of its sink's
    /// (`push` when unset). `Err` for one that doesn't read.
    pub(crate) fn of(launch_args: &Value) -> Result<Self, String> {
        match launch_args.get("transport") {
            None | Some(Value::Null) => Ok(Self::Push),
            Some(v) => serde_json::from_value(v.clone()).map_err(|e| format!("transport: {e}")),
        }
    }

    /// A log's settings (`None` for push), or what's wrong with them.
    pub(crate) fn log(&self) -> Result<Option<LogSettings>, String> {
        let Self::Log {
            store,
            retention,
            max_bytes,
        } = self
        else {
            return Ok(None);
        };
        let retention = crate::modules::duration::parse_duration(
            retention.as_deref().unwrap_or(DEFAULT_RETENTION),
        )
        .map_err(|e| format!("transport.retention: {e}"))?;
        if retention < MIN_RETENTION {
            return Err("transport.retention: at least a minute".into());
        }
        let max_bytes = max_bytes.unwrap_or(DEFAULT_MAX_BYTES);
        if max_bytes < MIN_MAX_BYTES {
            return Err(format!(
                "transport.max_bytes: at least {MIN_MAX_BYTES} (1 MiB)"
            ));
        }
        Ok(Some(LogSettings {
            store: store.clone().filter(|s| !s.is_empty()),
            retention,
            max_bytes,
        }))
    }
}

/// Where a tunnel source starts reading a log it reads for the first time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StartFrom {
    /// Only what's appended from then on.
    #[default]
    Latest,
    /// Everything the log still keeps.
    Earliest,
}

impl StartFrom {
    pub(crate) fn of(launch_args: &Value) -> Self {
        launch_args
            .get("start_from")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }
}

pub(crate) const SINK: &str = "flwrs.tunnel-sink";
pub(crate) const SOURCE: &str = "flwrs.tunnel-source";

pub(crate) use crate::storage::TunnelNodeRow;

/// Whether `id` names a tunnel node type.
pub(crate) fn is_tunnel(id: &str) -> bool {
    id == SINK || id == SOURCE
}

/// The broadcast id in a tunnel node's `launch_args`.
pub(crate) fn broadcast_id(launch_args: &Value) -> Option<&str> {
    launch_args
        .get("broadcast_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// The payload schema in a tunnel node's `launch_args` (a sink's own, a
/// source's copy of its sink's).
pub(crate) fn schema(launch_args: &Value) -> Option<&Value> {
    launch_args.get("schema").filter(|v| !v.is_null())
}

fn broadcast_id_property(description: &str) -> Value {
    json!({
        "type": "string",
        "title": "Broadcast id",
        "description": description,
        "minLength": 1,
        "maxLength": 128,
        "pattern": "^[A-Za-z0-9._:/-]+$"
    })
}

fn transport_property(description: &str) -> Value {
    json!({
        "type": "object",
        "title": "Transport",
        "description": description,
        "oneOf": [
            {
                "type": "object",
                "title": "Push",
                "description": "Each event goes into every running tunnel source's queue (on other instances too, in a cluster, held there for a while if it can't be reached). Nothing is kept for sources that aren't running.",
                "additionalProperties": false,
                "required": ["type"],
                "properties": { "type": { "const": "push" } }
            },
            {
                "type": "object",
                "title": "Log",
                "description": "Each event is appended to a log in a store; each tunnel source reads it from its own position, so nothing is lost while a source is stopped, moves or its instance dies (within the retention).",
                "additionalProperties": false,
                "required": ["type"],
                "properties": {
                    "type": { "const": "log" },
                    "store": { "type": "string", "title": "Store", "description": "The store holding the log ([stores]); default [director] tunnel_store, else the queue store." },
                    "retention": { "type": "string", "title": "Retention", "description": "Events older than this are dropped (e.g. 1d, 12h; at least 1m).", "default": DEFAULT_RETENTION, "pattern": "^[0-9]+[smhdw]$" },
                    "max_bytes": { "type": "integer", "title": "Max bytes", "description": "The oldest events are dropped past this size.", "default": DEFAULT_MAX_BYTES, "minimum": MIN_MAX_BYTES }
                }
            }
        ]
    })
}

fn schema_property(description: &str) -> Value {
    json!({
        "type": "object",
        "title": "Payload schema",
        "description": description,
        "properties": { "fields": { "type": "array" } },
        "required": ["fields"]
    })
}

static TUNNELS: LazyLock<[Plugin; 2]> = LazyLock::new(|| {
    let sink_text = "Publishes the events it receives to every tunnel source with its broadcast id, in this scene or others.";
    let sink = builtin::record(
        SINK,
        "Tunnel sink",
        "SINK",
        sink_text,
        builtin::manifest(
            SINK,
            "Tunnel sink",
            "SINK",
            sink_text,
            json!({ "in": { "from_launch_args": "/schema" } }),
        ),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["broadcast_id", "schema"],
            "properties": {
                "broadcast_id": broadcast_id_property("Names the tunnel: unique on this server. Tunnel sources with the same id receive what this sink publishes."),
                "schema": schema_property("The events' shape: edges into this sink map to it, and edges after its tunnel sources start from it."),
                "transport": transport_property("How its events reach the tunnel sources: pushed into their queues (the default), or kept in a log they read."),
            }
        }),
        None,
    );
    let source_text = "Emits the events of the tunnel sink with its broadcast id (in this scene or another), through its own edges.";
    let source = builtin::record(
        SOURCE,
        "Tunnel source",
        "SOURCE",
        source_text,
        builtin::manifest(
            SOURCE,
            "Tunnel source",
            "SOURCE",
            source_text,
            json!({ "out": { "from_launch_args": "/schema", "default": "out.json" } }),
        ),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["broadcast_id"],
            "properties": {
                "broadcast_id": broadcast_id_property("The tunnel sink to receive from."),
                "schema": schema_property("A copy of the sink's payload schema, kept by the server (set when the node is saved, and when the sink's changes)."),
                "transport": transport_property("A copy of the sink's transport, kept by the server."),
                "start_from": {
                    "type": "string",
                    "title": "Start from",
                    "description": "With a log: where it starts reading the first time, the events appended from then on (latest) or everything the log still keeps (earliest). Afterwards it goes on from where it was, across restarts and moves.",
                    "enum": ["latest", "earliest"],
                    "default": "latest"
                },
            }
        }),
        // No sink (yet): nothing is typed.
        Some(json!({ "fields": [] }).to_string()),
    );
    [sink, source]
});

/// The tunnel node types' plugin records.
pub(crate) fn plugins() -> Vec<Plugin> {
    TUNNELS.to_vec()
}

/// A tunnel source whose sink's transport (its copy) is a log: it reads
/// the log and has no subscription queue.
pub(crate) fn reads_log(plugin_id: &str, launch_args: &Value) -> bool {
    plugin_id == SOURCE
        && Transport::of(launch_args)
            .and_then(|t| t.log())
            .is_ok_and(|l| l.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::builtin::builtin;
    use crate::modules::plugin::node_rules::{NodeRules, Side};

    #[test]
    fn the_builtins_read_like_plugins() {
        for plugin in plugins() {
            let manifest = plugin.parsed_manifest().expect("a manifest");
            assert_eq!(manifest.id, plugin.id);
            NodeRules::of(&plugin).expect("rules");
        }
        let fields = json!({"fields": [{"key": "t", "type": "F64"}]});
        let sink = NodeRules::of(&builtin(SINK).unwrap()).unwrap();
        let args = json!({"broadcast_id": "temps", "schema": fields});
        assert!(sink.validate_launch_args(&args).is_empty());
        assert_eq!(
            sink.node_schema(Side::In, &args)
                .unwrap()
                .unwrap()
                .fields
                .len(),
            1
        );
        assert!(
            sink.node_schema(Side::In, &json!({"broadcast_id": "x"}))
                .is_err()
        );

        let source = NodeRules::of(&builtin(SOURCE).unwrap()).unwrap();
        let bare = json!({"broadcast_id": "temps"});
        assert!(source.validate_launch_args(&bare).is_empty());
        let none = source.node_schema(Side::Out, &bare).unwrap().unwrap();
        assert!(none.fields.is_empty(), "no sink: nothing typed");
        assert_eq!(
            source
                .node_schema(Side::Out, &args)
                .unwrap()
                .unwrap()
                .fields
                .len(),
            1
        );
    }

    #[test]
    fn transports() {
        let sink = NodeRules::of(&builtin(SINK).unwrap()).unwrap();
        let fields = json!({"fields": []});
        let ok = |t: Value| {
            sink.validate_launch_args(
                &json!({"broadcast_id": "x", "schema": fields, "transport": t}),
            )
            .is_empty()
        };
        let errs = sink.validate_launch_args(
            &json!({"broadcast_id": "x", "schema": fields, "transport": {"type": "push"}}),
        );
        assert!(errs.is_empty(), "{errs:?}");
        assert!(ok(
            json!({"type": "log", "retention": "12h", "max_bytes": 2_000_000})
        ));
        assert!(!ok(json!({"type": "push", "store": "pg"})));
        assert!(!ok(json!({"type": "kafka"})));
        assert_eq!(Transport::of(&json!({})), Ok(Transport::Push));
        let log = Transport::of(&json!({"transport": {"type": "log", "store": "pg"}}))
            .unwrap()
            .log()
            .unwrap()
            .unwrap();
        assert_eq!(log.store.as_deref(), Some("pg"));
        assert_eq!(log.retention, Duration::from_secs(86_400));
        assert_eq!(log.max_bytes, DEFAULT_MAX_BYTES);
        let bad = |t: Value| Transport::of(&json!({"transport": t})).and_then(|t| t.log());
        assert!(bad(json!({"type": "log", "retention": "10s"})).is_err());
        assert!(bad(json!({"type": "log", "max_bytes": 10})).is_err());
        assert!(bad(json!({"type": "log", "extra": 1})).is_err());

        let source = NodeRules::of(&builtin(SOURCE).unwrap()).unwrap();
        assert!(
            source
                .validate_launch_args(&json!({"broadcast_id": "x", "start_from": "earliest"}))
                .is_empty()
        );
        assert_eq!(
            StartFrom::of(&json!({"start_from": "earliest"})),
            StartFrom::Earliest
        );
        assert_eq!(StartFrom::of(&json!({})), StartFrom::Latest);
    }

    #[test]
    fn broadcast_ids() {
        // Letters, digits and . _ - : / (typed), or a ULID (generated).
        let source = NodeRules::of(&builtin(SOURCE).unwrap()).unwrap();
        let problems = |id: &str| source.validate_launch_args(&json!({"broadcast_id": id}));
        assert!(problems("plant/line-1:temps").is_empty());
        assert!(problems("01J0ABCDEFGHJKMNPQRSTVWXYZ").is_empty());
        assert!(!problems("").is_empty());
        assert!(!problems("a b").is_empty());
        assert!(!is_tunnel("debug-sink") && is_tunnel(SINK));
    }
}

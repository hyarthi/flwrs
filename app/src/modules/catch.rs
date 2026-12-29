//! The error catch: a built-in source (`flwrs.error-catch`, `builtin.rs`)
//! that turns failures in its own scene into events. What the director
//! reports and how it's delivered is `director/catch.rs`; this is the node
//! type: its settings, its out schema and the event it emits.
//!
//! Settings (`launch_args`, all optional): `kinds` (which failures; default
//! [`DEFAULT_KINDS`]), `nodes` and `groups` (whose: node ids, scene group
//! ids; neither = every node of the scene), `include_payload` (the failed
//! event's payload as JSON text, default on) and `max_payload_bytes`.

use crate::modules::builtin;
use crate::modules::hub::wire::DataEvent;
use crate::modules::plugin::service::Plugin;
use flwrs_plugin::schema::payload::PluginPayload;
use flwrs_types::value::Value as V;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::LazyLock;

pub(crate) const CATCH: &str = "flwrs.error-catch";

/// A payload larger than this (as JSON) is cut, unless the node says otherwise.
pub(crate) const DEFAULT_MAX_PAYLOAD_BYTES: usize = 64 * 1024;

/// What can be caught.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    /// An event given up on: out of attempts, or a NACK without retry.
    DeadLetter,
    /// An edge's mapping failed on an event (it didn't reach the target).
    MappingError,
    /// A plugin's `ErrorEvent`.
    PluginError,
    /// An event dropped: a full queue, or over the hop limit.
    Dropped,
    /// An event not queued because the node was given its idempotency key
    /// before (`runtime.dedup`).
    Duplicate,
    /// A node reached `Failed`, or was restarted.
    NodeFailed,
}

impl Kind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Kind::DeadLetter => "dead_letter",
            Kind::MappingError => "mapping_error",
            Kind::PluginError => "plugin_error",
            Kind::Dropped => "dropped",
            Kind::Duplicate => "duplicate",
            Kind::NodeFailed => "node_failed",
        }
    }
}

/// Caught unless the node lists its own kinds (the
/// others are noisy: asked for by name).
pub(crate) const DEFAULT_KINDS: [Kind; 3] =
    [Kind::DeadLetter, Kind::MappingError, Kind::PluginError];

/// A catch node's settings.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    #[serde(default)]
    pub kinds: Option<BTreeSet<Kind>>,
    #[serde(default)]
    pub nodes: Vec<String>,
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default = "yes")]
    pub include_payload: bool,
    #[serde(default)]
    pub max_payload_bytes: Option<usize>,
}

fn yes() -> bool {
    true
}

impl Settings {
    /// A node's settings; the launch-args schema checked them on save, so a
    /// bad value only means the defaults.
    pub(crate) fn of(launch_args: &Value) -> Self {
        let args = if launch_args.is_null() {
            json!({})
        } else {
            launch_args.clone()
        };
        serde_json::from_value(args).unwrap_or(Self {
            kinds: None,
            nodes: vec![],
            groups: vec![],
            include_payload: true,
            max_payload_bytes: None,
        })
    }

    pub(crate) fn kinds(&self) -> BTreeSet<Kind> {
        self.kinds
            .clone()
            .unwrap_or_else(|| DEFAULT_KINDS.into_iter().collect())
    }

    pub(crate) fn max_payload_bytes(&self) -> usize {
        self.max_payload_bytes.unwrap_or(DEFAULT_MAX_PAYLOAD_BYTES)
    }
}

/// A failure, as the director reports it.
#[derive(Debug, Clone)]
pub(crate) struct Failure {
    pub kind: Kind,
    /// The node it happened at (for mappings and drops: the sending node).
    pub node_id: String,
    pub plugin_id: String,
    pub edge_id: Option<String>,
    pub target_node_id: Option<String>,
    pub message: String,
    /// More about it, as JSON (a plugin error's details).
    pub details: Option<Value>,
    /// The event it's about, with its metadata and attempt, if any.
    pub event: Option<DataEvent>,
    /// The catch event continues the failed event's trace (not for an event
    /// dropped over the hop limit: it would be dropped again).
    pub continue_trace: bool,
}

impl Failure {
    pub(crate) fn new(kind: Kind, node_id: &str, plugin_id: &str, message: String) -> Self {
        Self {
            kind,
            node_id: node_id.to_string(),
            plugin_id: plugin_id.to_string(),
            edge_id: None,
            target_node_id: None,
            message,
            details: None,
            event: None,
            continue_trace: true,
        }
    }

    /// An event its target had before.
    pub(crate) fn duplicate(
        node_id: &str,
        plugin_id: &str,
        edge_id: &str,
        target: &str,
        event: DataEvent,
    ) -> Self {
        Self {
            edge_id: Some(edge_id.to_string()),
            target_node_id: Some(target.to_string()),
            event: Some(event),
            ..Self::new(
                Kind::Duplicate,
                node_id,
                plugin_id,
                format!("node {target} had an event with the same key (runtime.dedup)"),
            )
        }
    }

    /// The catch node's event: its payload, and the metadata to route it
    /// with (the failed event's, to continue its trace; `None`: a new trace).
    pub(crate) fn to_event(&self, scene_id: &str, settings: &Settings) -> DataEvent {
        let mut fields: Vec<(String, V)> = vec![
            ("kind".into(), V::String(self.kind.as_str().into())),
            (
                "error_time".into(),
                V::DateTime(crate::modules::director::running::now()),
            ),
            ("scene_id".into(), V::String(scene_id.into())),
            ("node_id".into(), V::String(self.node_id.clone())),
            ("plugin_id".into(), V::String(self.plugin_id.clone())),
            ("message".into(), V::String(self.message.clone())),
        ];
        let mut text = |key: &str, value: &Option<String>| {
            if let Some(v) = value {
                fields.push((key.into(), V::String(v.clone())));
            }
        };
        text("edge_id", &self.edge_id);
        text("target_node_id", &self.target_node_id);
        text("details", &self.details.as_ref().map(Value::to_string));
        if let Some(event) = &self.event {
            if let Some(meta) = &event.metadata {
                for (key, value) in [
                    ("event_id", &meta.event_id),
                    ("trace_id", &meta.trace_id),
                    ("origin_node_id", &meta.origin_node_id),
                ] {
                    if !value.is_empty() {
                        fields.push((key.into(), V::String(value.clone())));
                    }
                }
                fields.push(("hops".into(), V::U32(meta.hops)));
            }
            fields.push(("attempt".into(), V::U32(event.attempt)));
            if settings.include_payload {
                let (json, truncated) = payload_json(event, settings.max_payload_bytes());
                fields.push(("payload".into(), V::String(json)));
                fields.push(("payload_truncated".into(), V::Bool(truncated)));
            }
        }
        let payload = V::Object(fields).into_payload().unwrap_or_default();
        let mut out = DataEvent::from_payload(payload);
        out.metadata = self
            .event
            .as_ref()
            .filter(|_| self.continue_trace)
            .and_then(|e| e.metadata.clone());
        out
    }
}

/// An event's payload as JSON text, cut to `max` bytes (on a character
/// boundary); whether it was cut.
fn payload_json(event: &DataEvent, max: usize) -> (String, bool) {
    let json = match event.payload() {
        Ok(payload) => match flwrs_types::json::to_json(&V::from_payload(&payload)) {
            Ok(json) => json.to_string(),
            Err(e) => return (format!("(not JSON: {e})"), false),
        },
        Err(e) => return (format!("(undecodable: {e})"), false),
    };
    if json.len() <= max {
        return (json, false);
    }
    let mut end = max;
    while !json.is_char_boundary(end) {
        end -= 1;
    }
    (json[..end].to_string(), true)
}

/// A plugin error's details as JSON.
pub(crate) fn details_json(fields: &[flwrs_plugin::schema::payload::Field]) -> Option<Value> {
    if fields.is_empty() {
        return None;
    }
    let value = V::from_payload(&PluginPayload {
        fields: fields.to_vec(),
    });
    flwrs_types::json::to_json(&value).ok()
}

/// The catch event's schema.
fn out_schema() -> Value {
    let field = |key: &str, t: &str, description: &str| json!({"key": key, "type": t, "description": description});
    json!({"fields": [
        field("kind", "STRING", "dead_letter, mapping_error, plugin_error, dropped, duplicate or node_failed"),
        field("error_time", "DATETIME", "When it was caught"),
        field("scene_id", "STRING", "The scene"),
        field("node_id", "STRING", "The node it happened at (for mappings and drops: the sending node)"),
        field("plugin_id", "STRING", "That node's plugin"),
        field("edge_id", "STRING", "Mapping errors and drops: the edge"),
        field("target_node_id", "STRING", "Mapping errors and drops: the receiving node"),
        field("message", "STRING", "What went wrong"),
        field("details", "STRING", "More about it, as JSON (a plugin error's details)"),
        field("event_id", "STRING", "The failed event's id"),
        field("trace_id", "STRING", "The failed event's trace (the catch event continues it)"),
        field("origin_node_id", "STRING", "Where the failed event's trace started"),
        field("hops", "U32", "The failed event's hop count"),
        field("attempt", "U32", "Delivery attempts of the failed event"),
        field("payload", "STRING", "The failed event's payload, as JSON (cut at max_payload_bytes)"),
        field("payload_truncated", "BOOL", "The payload was cut"),
    ]})
}

static PLUGIN: LazyLock<Plugin> = LazyLock::new(|| {
    let text = "Turns failures in its scene (dead letters, mapping errors, plugin errors, and optionally drops and node failures) into events.";
    let kinds = json!({
        "type": "string",
        "enum": ["dead_letter", "mapping_error", "plugin_error", "dropped", "duplicate", "node_failed"]
    });
    builtin::record(
        CATCH,
        "Error catch",
        "SOURCE",
        text,
        builtin::manifest(
            CATCH,
            "Error catch",
            "SOURCE",
            text,
            json!({ "out": "out.json" }),
        ),
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "kinds": {
                    "type": "array",
                    "title": "Kinds",
                    "description": "Which failures to catch. Default: dead_letter, mapping_error, plugin_error (dropped, duplicate and node_failed can be many).",
                    "items": kinds,
                    "uniqueItems": true
                },
                "nodes": {
                    "type": "array",
                    "title": "Nodes",
                    "description": "Only these nodes' failures (node ids). With groups too: either. Neither: every node of the scene.",
                    "items": { "type": "string", "minLength": 1 },
                    "uniqueItems": true
                },
                "groups": {
                    "type": "array",
                    "title": "Groups",
                    "description": "Only failures of these scene groups' members (group ids).",
                    "items": { "type": "string", "minLength": 1 },
                    "uniqueItems": true
                },
                "include_payload": {
                    "type": "boolean",
                    "title": "Include the payload",
                    "description": "The failed event's payload, as JSON text.",
                    "default": true
                },
                "max_payload_bytes": {
                    "type": "integer",
                    "title": "Payload size cap",
                    "description": "Longer payloads are cut (payload_truncated).",
                    "minimum": 0,
                    "maximum": 16777216,
                    "default": DEFAULT_MAX_PAYLOAD_BYTES
                }
            }
        }),
        Some(out_schema().to_string()),
    )
});

/// The catch node type's plugin record.
pub(crate) fn plugin() -> Plugin {
    PLUGIN.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::plugin::node_rules::{NodeRules, Side};

    #[test]
    fn the_catch_reads_like_a_plugin_and_builds_its_event() {
        let plugin = plugin();
        assert_eq!(plugin.parsed_manifest().unwrap().id, CATCH);
        let rules = NodeRules::of(&plugin).unwrap();
        assert!(rules.validate_launch_args(&json!({})).is_empty());
        assert!(
            rules
                .validate_launch_args(&json!({"kinds": ["dropped"], "nodes": ["a"]}))
                .is_empty()
        );
        assert!(
            !rules
                .validate_launch_args(&json!({"kinds": ["nope"]}))
                .is_empty()
        );
        let schema = rules.node_schema(Side::Out, &json!({})).unwrap().unwrap();

        let settings = Settings::of(&json!({"max_payload_bytes": 8}));
        assert_eq!(settings.kinds(), DEFAULT_KINDS.into_iter().collect());
        let failed = DataEvent::from_payload(
            V::Object(vec![("text".into(), V::String("hello world".into()))])
                .into_payload()
                .unwrap(),
        );
        let mut failure = Failure::new(Kind::DeadLetter, "n1", "p", "gave up".into());
        let mut failed = failed;
        failed.attempt = 1;
        failure.event = Some(failed);
        let event = failure.to_event("s1", &settings);
        let payload = event.payload().unwrap();
        // Every field it sets is in the schema, with its type.
        for f in &payload.fields {
            assert!(schema.fields.iter().any(|d| d.key == f.key), "{}", f.key);
        }
        let value = V::from_payload(&payload);
        let json = flwrs_types::json::to_json(&value).unwrap();
        assert_eq!(json["kind"], "dead_letter");
        assert_eq!(json["payload"], "{\"text\":");
        assert_eq!(json["payload_truncated"], true);
        assert_eq!(json["attempt"], 1);
    }
}

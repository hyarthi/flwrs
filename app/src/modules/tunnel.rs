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
//! The built-ins are served by the plugin registry under reserved ids (a
//! package id can't contain a dot), so node validation, `check`, exports
//! and the editor treat them like plugins. What runs them is the director's
//! (`director/tunnel.rs`).

use crate::modules::builtin;
use crate::modules::plugin::service::Plugin;
use serde_json::{Value, json};
use std::sync::LazyLock;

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

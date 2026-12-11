//! Node types built into the server: the scene tunnels (`tunnel.rs`) and
//! the error catch (`catch.rs`). The director runs them itself (no plugin
//! process, no hub connection: `Launch::Builtin`). The plugin registry
//! serves them first, under reserved ids (a package id can't contain a
//! dot), so node validation, `check`, exports and the editor treat them like
//! plugins; they can't be upgraded or deleted.

use crate::modules::plugin::service::Plugin;
use chrono::{DateTime, Local};
use serde_json::{Value, json};

/// Their version: the server's.
pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Their colour in the editor's palette ("Flow").
const COLOR: &str = "#5b7cfa";

/// Whether `id` names a built-in node type.
pub(crate) fn is_builtin(id: &str) -> bool {
    super::tunnel::is_tunnel(id) || id == super::catch::CATCH
}

/// The built-in plugin `id`.
pub(crate) fn builtin(id: &str) -> Option<Plugin> {
    builtins().into_iter().find(|p| p.id == id)
}

/// Every built-in plugin.
pub(crate) fn builtins() -> Vec<Plugin> {
    let mut all = super::tunnel::plugins();
    all.push(super::catch::plugin());
    all
}

pub(crate) fn manifest(
    id: &str,
    name: &str,
    plugin_type: &str,
    description: &str,
    schemas: Value,
) -> String {
    json!({
        "manifest_version": 2,
        "id": id,
        "name": name,
        "version": VERSION,
        "type": plugin_type,
        "description": description,
        "launch_args_schema": "launch_args.json",
        "payload_schemas": schemas,
        "ui": { "categories": ["Flow"], "color": COLOR }
    })
    .to_string()
}

pub(crate) fn record(
    id: &str,
    name: &str,
    plugin_type: &str,
    description: &str,
    manifest: String,
    launch_args: Value,
    out_schema: Option<String>,
) -> Plugin {
    let epoch: DateTime<Local> = DateTime::from(std::time::UNIX_EPOCH);
    Plugin {
        id: id.into(),
        name: name.into(),
        version: VERSION.into(),
        plugin_type: plugin_type.into(),
        description: Some(description.into()),
        manifest,
        launch_args_schema: Some(launch_args.to_string()),
        in_schema: None,
        out_schema,
        install_path: String::new(),
        archive_sha256: format!("builtin-{VERSION}"),
        create_time: epoch,
        update_time: epoch,
    }
}

//! Checks the serial plugins' package tests share: the package files kept in
//! step with the code. `FLWRS_UPDATE=1` rewrites a launch-args schema that
//! differs.

use super::args::{Part, launch_args_schema};
use flwrs_plugin::cli::Bootstrap;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;

pub fn read_json(dir: &Path, path: &str) -> Value {
    let text = std::fs::read_to_string(dir.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// `schema/launch_args.json` is what the kit builds for these parts.
pub fn launch_args_file_is_current(
    dir: &Path,
    title: &str,
    parts: &[Part],
    template: Option<&str>,
) {
    let built = launch_args_schema(title, parts, template);
    let path = dir.join("schema/launch_args.json");
    let on_disk: Option<Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok());
    if on_disk.as_ref() == Some(&built) {
        return;
    }
    if std::env::var_os("FLWRS_UPDATE").is_some() {
        let text = serde_json::to_string_pretty(&built).unwrap() + "\n";
        std::fs::write(&path, text).unwrap();
        return;
    }
    panic!("schema/launch_args.json is out of date: run the test with FLWRS_UPDATE=1");
}

/// Every non-bootstrap flag is a property, and every property a flag.
pub fn flags_match(schema: &Value, command: &clap::Command) {
    let from_schema: BTreeSet<String> = schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(|k| k.replace('_', "-"))
        .collect();
    let from_cli: BTreeSet<String> = command
        .get_arguments()
        .filter_map(|a| a.get_long().map(str::to_string))
        .filter(|l| !Bootstrap::NAMES.contains(&l.as_str()))
        .collect();
    assert_eq!(
        from_schema, from_cli,
        "every non-bootstrap CLI flag must be in the schema and vice versa"
    );
}

/// The manifest's version, type, executable and configurator.
pub fn manifest_matches(dir: &Path, name: &str, version: &str, plugin_type: &str) {
    let manifest = read_json(dir, "manifest.json");
    assert_eq!(
        manifest["version"], version,
        "bump manifest.json with Cargo.toml"
    );
    assert_eq!(manifest["type"], plugin_type);
    assert_eq!(manifest["executable"], format!("bin/{name}"));
    assert_eq!(
        manifest["configurator"]["executable"],
        format!("bin/{name}-config")
    );
}

/// The remote flavour is the same plugin, described for nodes that run
/// elsewhere: no program, no threads, no configurator program; its own id,
/// name and description.
pub fn remote_definition_follows(dir: &Path, id: &str, name: &str) {
    let mut local = read_json(dir, "manifest.json");
    let mut remote = read_json(dir, "manifest.remote.json");
    let obj = local.as_object_mut().unwrap();
    for key in ["executable", "threads", "runtime_defaults"] {
        obj.remove(key);
    }
    obj["configurator"]
        .as_object_mut()
        .unwrap()
        .remove("executable");
    obj.insert("id".into(), json!(id));
    obj.insert("name".into(), json!(name));
    obj.insert("launch".into(), json!("remote"));
    remote
        .as_object_mut()
        .unwrap()
        .insert("description".into(), local["description"].clone());
    assert_eq!(local, remote);
}

//! Plugin manifest (`manifest.json` at the root of a plugin package) and the
//! rules for a node's `launch_args`, which the manifest defines.
//!
//! The format is specified in `docs/plugin-spec.md` in the repository. The
//! server and `flwrs-trellis` share this code, so a package that passes
//! `flwrs-trellis package` passes the server's upload checks too.

use super::targets::{self, Capabilities, ProbeDecl, Target};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path};

pub const MANIFEST_FILE: &str = "manifest.json";
/// The newest manifest version; every version from 1 up to it is read.
pub const MANIFEST_VERSION: u32 = 3;
/// A package can't have a top-level entry with this name: it's the node
/// folder's `config/` (the files the server provides to a node).
pub const RESERVED_ENTRY: &str = "config";

/// Hub bootstrap arguments; a node's `launch_args` can't override them.
pub const RESERVED_ARGS: [&str; 5] = crate::plugin::core::BOOTSTRAP_ARGS;

#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum PluginType {
    Source,
    Sink,
    Transform,
}

impl PluginType {
    pub fn as_str(&self) -> &'static str {
        match self {
            PluginType::Source => "SOURCE",
            PluginType::Sink => "SINK",
            PluginType::Transform => "TRANSFORM",
        }
    }
}

/// How a node's `launch_args` JSON becomes command-line arguments.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LaunchArgsStyle {
    /// `{"http_timeout_seconds": 60, "verbose": true}` → `--http-timeout-seconds 60 --verbose`.
    #[default]
    Flags,
    /// `["a", "b"]` → `a b`, verbatim.
    Positional,
}

/// Where a payload schema comes from.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(untagged)]
pub enum SchemaSource {
    /// A file in the package.
    Path(String),
    /// The node's config (manifest version 2).
    FromLaunchArgs(FromLaunchArgs),
}

/// `{"from_launch_args": "/schemas/out", "default": "schema/out.json"}`: the
/// schema is the `SchemaDefinition` at a JSON pointer into the node's
/// `launch_args`; `default` (a file in the package) applies when it's absent.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FromLaunchArgs {
    pub from_launch_args: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

impl SchemaSource {
    /// The package file: the path, or the default of a per-node schema.
    pub fn file(&self) -> Option<&str> {
        match self {
            SchemaSource::Path(p) => Some(p),
            SchemaSource::FromLaunchArgs(f) => f.default.as_deref(),
        }
    }

    /// The JSON pointer of a per-node schema.
    pub fn pointer(&self) -> Option<&str> {
        match self {
            SchemaSource::Path(_) => None,
            SchemaSource::FromLaunchArgs(f) => Some(&f.from_launch_args),
        }
    }
}

#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PayloadSchemas {
    #[serde(rename = "in", default, skip_serializing_if = "Option::is_none")]
    pub input: Option<SchemaSource>,
    #[serde(rename = "out", default, skip_serializing_if = "Option::is_none")]
    pub output: Option<SchemaSource>,
}

/// How the plugin takes the number of cores to use (manifest versions 1 and 2): the
/// server delivers a node's `runtime.threads` (`n` ≥ 1: 1 = single-threaded)
/// this way, and nothing when it's unset or 0 (the plugin decides).
/// Runtimes differ (`--threads`, `GOMAXPROCS`, the JVM's
/// `-XX:ActiveProcessorCount`), so the plugin says which it reads.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Threads {
    pub via: ThreadsVia,
    /// The flag without `--` (`arg`), or the variable (`env`).
    pub name: String,
    /// The value, with `{n}` for the number (default `{n}`), e.g.
    /// `-XX:ActiveProcessorCount={n}`.
    #[serde(default = "default_threads_value")]
    pub value: String,
}

fn default_threads_value() -> String {
    "{n}".into()
}

#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ThreadsVia {
    Arg,
    Env,
}

impl Threads {
    /// The value for `n` cores.
    pub fn value_for(&self, n: u32) -> String {
        self.value.replace("{n}", &n.to_string())
    }

    fn validate(&self) -> Vec<String> {
        let mut errors = vec![];
        let ok = match self.via {
            ThreadsVia::Arg => {
                !self.name.is_empty()
                    && self
                        .name
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                    && !self.name.starts_with('-')
            }
            ThreadsVia::Env => {
                self.name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    && self
                        .name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
            }
        };
        if !ok {
            errors.push(format!(
                "threads.name {:?} isn't a valid {}",
                self.name,
                match self.via {
                    ThreadsVia::Arg => "flag name (lowercase letters, digits and dashes)",
                    ThreadsVia::Env => "environment variable name",
                }
            ));
        }
        if self.via == ThreadsVia::Arg && RESERVED_ARGS.contains(&self.name.as_str()) {
            errors.push(format!("threads.name: --{} is set by the hub", self.name));
        }
        if self.via == ThreadsVia::Env && self.name.to_ascii_uppercase().starts_with("FLWRS_") {
            errors.push(format!(
                "threads.name: FLWRS_* variables are the server's ({})",
                self.name
            ));
        }
        if !self.value.contains("{n}") {
            errors.push("threads.value must contain {n}".into());
        }
        errors
    }
}

/// Nodes picked by one of their settings (manifest `state.when`,
/// `shares_input`).
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SettingMatch {
    /// A JSON pointer into a node's launch args.
    pub setting: String,
    /// The values that match (as text: strings as they are, booleans and
    /// numbers written out).
    pub values: Vec<String>,
    /// A node that leaves the setting out matches too (its default is one
    /// of `values`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub or_unset: bool,
}

impl SettingMatch {
    /// Whether a node with these launch args matches.
    pub fn matches(&self, launch_args: &Value) -> bool {
        match launch_args.pointer(&self.setting) {
            None | Some(Value::Null) => self.or_unset,
            Some(value) => scalar_text(value).is_some_and(|text| self.values.contains(&text)),
        }
    }

    fn validate(&self, at: &str) -> Vec<String> {
        let mut errors = vec![];
        if !self.setting.starts_with('/') || self.setting.len() < 2 {
            errors.push(format!(
                "{at}.setting {:?} must be a JSON pointer into the launch args (\"/name\")",
                self.setting
            ));
        }
        if self.values.is_empty() {
            errors.push(format!("{at}.values: at least one"));
        }
        errors
    }
}

/// A setting's value as manifests write it: strings as they are, booleans
/// and numbers written out.
fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Whether a plugin's nodes keep state, and where (manifest `state`). Absent:
/// its nodes keep none worth moving.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StateDecl {
    /// A JSON pointer into a node's launch args: the setting that says where
    /// its state lives. Absent: always `default`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setting: Option<String>,
    /// The setting's values (as text: strings as they are, booleans and
    /// numbers written out) and where each keeps the state.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub values: BTreeMap<String, StateKind>,
    /// The setting unset, or a value not listed.
    #[serde(default)]
    pub default: StateKind,
    /// Only nodes with these settings keep state (none: every node).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<SettingMatch>,
    /// Once drained (its queue empty, nothing in flight), a node holds
    /// nothing a move would lose, even with local state.
    #[serde(default)]
    pub lossless_drain: bool,
}

/// Where a source's nodes run when a cluster runs their scene on several
/// instances at once (manifest `partitioning`; a node's `partition.run`
/// overrides it).
#[derive(Deserialize, Serialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Partitioning {
    /// On one instance (the default): a camera, a timer, a change stream:
    /// input that two copies would read twice.
    #[default]
    OneHost,
    /// On every instance, each getting its own share of the input from
    /// outside (servers behind a load balancer, a shared subscription).
    EveryHost,
    /// On every instance, each reading the same input and emitting only
    /// what belongs to its slots there (capability `SLOTS`, the node's key):
    /// a table, a folder.
    Filtered,
}

/// A kind of partition key a filtering source can tell its share by
/// (manifest `filter_keys`).
#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum FilterKey {
    /// Dot paths (`SlotClaim.key`): every filtering source.
    Fields,
    /// A template (`SlotClaim.key_template`): the Rust SDK's `key-template`
    /// feature, or an implementation of the protocol's rendering.
    Template,
}

impl Partitioning {
    pub fn as_str(self) -> &'static str {
        match self {
            Partitioning::OneHost => "one_host",
            Partitioning::EveryHost => "every_host",
            Partitioning::Filtered => "filtered",
        }
    }
}

/// Where a node's state lives.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum StateKind {
    /// Kept by the hub (capability `STATE`), in the server's state store.
    Server,
    /// In a durable store the plugin talks to itself (Redis, a database).
    Durable,
    /// In such a store, used safely by any number of a node's instances at
    /// once (each write atomic, none fenced): they all see the same state.
    Shared,
    /// On the machine the node runs on (its folder): lost when it moves.
    #[default]
    Local,
}

impl StateKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::Durable => "durable",
            Self::Shared => "shared",
            Self::Local => "local",
        }
    }
}

impl StateDecl {
    /// Where a node with these launch args keeps its state; `None`: it keeps
    /// none (`when`).
    pub fn kind_for(&self, launch_args: &Value) -> Option<StateKind> {
        if self.when.as_ref().is_some_and(|w| !w.matches(launch_args)) {
            return None;
        }
        Some(
            self.listed_value(launch_args)
                .map_or(self.default, |value| self.values[&value]),
        )
    }

    /// The setting's value (as text) when it's one of `values`.
    fn listed_value(&self, launch_args: &Value) -> Option<String> {
        let text = scalar_text(launch_args.pointer(self.setting.as_deref()?)?)?;
        self.values.contains_key(&text).then_some(text)
    }

    /// Whether settings going from `before` to `after` move the node's
    /// state somewhere else, so that it starts over (nothing is carried
    /// over): where they keep it, by name (the setting's value, else the
    /// kind), when they differ. Another kind is another place; so is
    /// another durable store (e.g. Redis → a database).
    pub fn moves(&self, before: &Value, after: &Value) -> Option<(String, String)> {
        let (old_kind, new_kind) = (self.kind_for(before)?, self.kind_for(after)?);
        let (old, new) = (self.listed_value(before), self.listed_value(after));
        let moved = old_kind != new_kind
            || (matches!(new_kind, StateKind::Durable | StateKind::Shared) && old != new);
        moved.then(|| {
            (
                old.unwrap_or_else(|| old_kind.as_str().into()),
                new.unwrap_or_else(|| new_kind.as_str().into()),
            )
        })
    }

    fn validate(&self) -> Vec<String> {
        let mut errors = vec![];
        match &self.setting {
            Some(p) if !p.starts_with('/') || p.len() < 2 => errors.push(format!(
                "state.setting {p:?} must be a JSON pointer into the launch args (\"/name\")"
            )),
            None if !self.values.is_empty() => {
                errors.push("state.values needs state.setting".into());
            }
            _ => {}
        }
        if let Some(when) = &self.when {
            errors.extend(when.validate("state.when"));
        }
        errors
    }
}

/// Where a plugin's nodes run (manifest `launch`, version 2). Absent = the
/// package has an executable, and its nodes may be local or remote.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PluginLaunch {
    /// A **remote plugin definition**: a plugin someone runs elsewhere, which
    /// the server only describes (type, schemas, settings, UI). No
    /// executable, platforms, threads or configurator program; its nodes must
    /// be remote.
    Remote,
}

/// A program in the package that fills some of a node's settings from its
/// other settings (manifest version 2), e.g. an out schema derived from an
/// OpenAPI document. The server runs it when a local node's settings change;
/// see `docs/plugin-spec.md` and [`crate::package::configure`]. A remote
/// plugin definition names only its `fields` (its nodes' endpoints run it).
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Configurator {
    /// Path of its executable, relative to the package root (empty for a
    /// remote plugin definition).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub executable: String,
    /// The top-level launch-args properties it sets.
    pub fields: Vec<String>,
    /// It also answers the read-only pre-flight check (`--mode preflight`):
    /// can this node run on this machine right now? Only plugins declaring
    /// it are ever run in that mode. Not for a remote plugin definition.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub preflight: bool,
    /// It also answers the read-only describe request (`--mode describe`):
    /// what its configured fields would say about the node's uploaded files,
    /// whatever state the other settings are in. Editors use it to propose
    /// settings. Not for a remote plugin definition.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub describe: bool,
    /// It's told the machines the node may run on (`machines` in every
    /// request: their capabilities), for warnings and pre-flight problems;
    /// configured values must not depend on them. Only plugins declaring it
    /// get them. Not for a remote plugin definition.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub machines: bool,
}

/// How the plugin is presented in a UI (manifest version 2).
#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Ui {
    /// SVG or PNG file in the package.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Free tags for grouping and filtering, e.g. `["Messaging", "IoT"]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<String>,
    /// `#RRGGBB`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Markdown file in the package: the help text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docs: Option<String>,
}

/// `manifest.json`. Unknown fields are refused, except top-level `x-*` ones
/// (kept in `extensions`; see [`Manifest::warnings`]).
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct Manifest {
    pub manifest_version: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(rename = "type")]
    pub plugin_type: PluginType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `remote`: a remote plugin definition (no executable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<PluginLaunch>,
    /// Path of the executable, relative to the package root, or with
    /// `targets` to the chosen target's folder (empty for a remote plugin
    /// definition).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub executable: String,
    /// `<os>-<arch>` platforms the executable runs on; `None` = any.
    /// Versions 1 and 2; version 3 packages name `targets` instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platforms: Option<Vec<String>>,
    /// Builds for different machines (version 3), in order of preference:
    /// the first one a machine meets is the one it runs. `None` = the
    /// programs run anywhere (or on `platforms`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<Target>>,
    /// Programs reporting what the plugin needs to know about a machine
    /// (version 3; see [`super::capabilities`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub probes: Vec<ProbeDecl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_args_schema: Option<String>,
    #[serde(default)]
    pub launch_args_style: LaunchArgsStyle,
    #[serde(default)]
    pub payload_schemas: PayloadSchemas,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_defaults: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui: Option<Ui>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configurator: Option<Configurator>,
    /// How the plugin takes the number of cores to use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threads: Option<Threads>,
    /// Whether its nodes keep state, and where (version 2 and up).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<StateDecl>,
    /// The plugin offers `SLOTS` (keeps per-slot state the hub can move):
    /// what lets its stateful nodes run in a scene spread over several
    /// instances (version 2 and up).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub slots: bool,
    /// A source: where its nodes run when their scene runs on several
    /// instances at once (version 2 and up; none: one instance).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partitioning: Option<Partitioning>,
    /// A source that runs on one instance unless told otherwise: the nodes
    /// that can take a share of the input each when they are run on several
    /// (version 2 and up; `partitioning: every_host` says it of all).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shares_input: Option<SettingMatch>,
    /// With `partitioning: filtered`: the kinds of key it can filter by
    /// (none: `fields`). A node keyed otherwise runs on one instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_keys: Option<Vec<FilterKey>>,
    /// Every other field. Only `x-*` ones are allowed (a warning); the rest
    /// are errors in [`Manifest::validate`].
    #[serde(flatten)]
    pub extensions: BTreeMap<String, Value>,
}

/// The platform this hub runs on, in manifest notation (`macos-aarch64`, `linux-x86_64`, …).
pub fn current_platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Where a package's programs come from on a machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fit {
    /// No targets: the programs are at their paths from the package root.
    Anywhere,
    /// The target at this index of `targets`: the first the machine meets.
    Target(usize),
}

/// Why a machine can't run a package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoFit(pub Vec<String>);

impl std::fmt::Display for NoFit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.join("; "))
    }
}

impl Manifest {
    /// The key kinds its filtering nodes can tell their share by.
    pub fn filter_keys(&self) -> Vec<FilterKey> {
        self.filter_keys
            .clone()
            .unwrap_or_else(|| vec![FilterKey::Fields])
    }

    /// Whether a source node with these launch args takes only a share of its
    /// input when several instances run it (so none is read twice).
    pub fn shares_input(&self, launch_args: &Value) -> bool {
        self.partitioning == Some(Partitioning::EveryHost)
            || self
                .shares_input
                .as_ref()
                .is_some_and(|s| s.matches(launch_args))
    }

    /// A remote plugin definition (`"launch": "remote"`): nothing to run here.
    pub fn is_remote_only(&self) -> bool {
        self.launch == Some(PluginLaunch::Remote)
    }

    /// Checks the manifest's own fields. File references are checked against
    /// the package contents separately. Returns every problem found.
    ///
    /// `runtime_defaults` is only checked to be an object here: its keys are
    /// the server's runtime settings, which the server checks itself.
    pub fn validate(&self) -> Vec<String> {
        let mut errors = vec![];
        if !(1..=MANIFEST_VERSION).contains(&self.manifest_version) {
            errors.push(format!(
                "manifest_version {} is not supported (1 to {MANIFEST_VERSION})",
                self.manifest_version
            ));
        }
        for key in self.extensions.keys().filter(|k| !k.starts_with("x-")) {
            errors.push(format!("unknown field {key:?}"));
        }
        if !is_valid_id(&self.id) {
            errors.push(format!(
                "id {:?} must match ^[a-z0-9][a-z0-9_-]{{0,63}}$",
                self.id
            ));
        }
        if self.name.trim().is_empty() {
            errors.push("name is empty".into());
        }
        if !is_semver(&self.version) {
            errors.push(format!(
                "version {:?} is not a semantic version (e.g. 1.2.3)",
                self.version
            ));
        }
        let v2 = self.manifest_version >= 2;
        let v3 = self.manifest_version >= 3;
        for (field, path) in self.file_references() {
            if let Err(e) = check_relative_path(&path) {
                errors.push(format!("{field} {path:?}: {e}"));
            }
        }
        if self.is_remote_only() {
            if !v2 {
                errors.push("launch needs manifest_version 2".into());
            }
            for (field, set) in [
                ("executable", !self.executable.is_empty()),
                ("platforms", self.platforms.is_some()),
                ("targets", self.targets.is_some()),
                ("probes", !self.probes.is_empty()),
                ("threads", self.threads.is_some()),
                (
                    "configurator.executable",
                    self.configurator
                        .as_ref()
                        .is_some_and(|c| !c.executable.is_empty()),
                ),
                (
                    "configurator.preflight",
                    self.configurator.as_ref().is_some_and(|c| c.preflight),
                ),
                (
                    "configurator.describe",
                    self.configurator.as_ref().is_some_and(|c| c.describe),
                ),
                (
                    "configurator.machines",
                    self.configurator.as_ref().is_some_and(|c| c.machines),
                ),
            ] {
                if set {
                    errors.push(format!(
                        "{field}: a remote plugin definition (launch \"remote\") runs nothing on this server"
                    ));
                }
            }
        } else {
            // Every target may name its own instead.
            let all_own = self
                .targets
                .as_ref()
                .is_some_and(|t| !t.is_empty() && t.iter().all(|t| t.executable.is_some()));
            if self.executable.is_empty() && !all_own {
                errors.push("executable is missing".into());
            }
            if let Some(c) = &self.configurator
                && c.executable.is_empty()
            {
                errors.push("configurator.executable is missing".into());
            }
        }
        if let Some(platforms) = &self.platforms {
            if self.targets.is_some() {
                errors.push(
                    "platforms: a package with targets names its platforms in their requires"
                        .into(),
                );
            } else if platforms.is_empty() {
                errors.push("platforms is empty (omit it for packages that run anywhere)".into());
            }
        }
        if let Some(targets) = &self.targets {
            if !v3 {
                errors.push("targets needs manifest_version 3".into());
            }
            errors.extend(validate_targets(targets));
            if self.configurator.is_none()
                && let Some(t) = targets.iter().find(|t| t.configurator.is_some())
            {
                errors.push(format!(
                    "targets: {:?} names a configurator, but the manifest has none",
                    t.key
                ));
            }
        }
        if !self.probes.is_empty() && !v3 {
            errors.push("probes needs manifest_version 3".into());
        }
        for (i, probe) in self.probes.iter().enumerate() {
            if probe.interval_s == Some(0) {
                errors.push(format!("probes[{i}].interval_s must be at least 1"));
            }
            let platform = targets::Requires {
                os: probe.os.clone(),
                arch: probe.arch.clone(),
                ..targets::Requires::default()
            };
            errors.extend(platform.validate(&format!("probes[{i}]")));
        }
        let (needs_in, needs_out) = match self.plugin_type {
            PluginType::Source => (false, true),
            PluginType::Sink => (true, false),
            PluginType::Transform => (true, true),
        };
        let schemas = &self.payload_schemas;
        for (name, source) in [("in", &schemas.input), ("out", &schemas.output)] {
            if let Some(SchemaSource::FromLaunchArgs(f)) = source {
                if !v2 {
                    errors.push(format!(
                        "payload_schemas.{name}.from_launch_args needs manifest_version 2"
                    ));
                }
                if self.launch_args_schema.is_none() {
                    errors.push(format!(
                        "payload_schemas.{name}.from_launch_args needs a launch_args_schema"
                    ));
                }
                if let Err(e) = parse_pointer(&f.from_launch_args) {
                    errors.push(format!(
                        "payload_schemas.{name}.from_launch_args {:?}: {e}",
                        f.from_launch_args
                    ));
                }
            }
        }
        if let Some(ui) = &self.ui {
            if !v2 {
                errors.push("ui needs manifest_version 2".into());
            }
            errors.extend(ui.validate());
        }
        for (name, needed, present) in [
            ("in", needs_in, schemas.input.is_some()),
            ("out", needs_out, schemas.output.is_some()),
        ] {
            if needed && !present {
                errors.push(format!(
                    "payload_schemas.{name} is required for a {}",
                    self.plugin_type.as_str()
                ));
            }
            if !needed && present {
                errors.push(format!(
                    "payload_schemas.{name} isn't used by a {}",
                    self.plugin_type.as_str()
                ));
            }
        }
        if let Some(configurator) = &self.configurator {
            if !v2 {
                errors.push("configurator needs manifest_version 2".into());
            }
            if self.launch_args_schema.is_none() {
                errors.push(
                    "configurator needs a launch_args_schema (its fields are launch args)".into(),
                );
            }
            if configurator.fields.is_empty() {
                errors.push("configurator.fields is empty".into());
            }
            let mut seen = HashSet::new();
            for field in &configurator.fields {
                if field.is_empty() || !seen.insert(field) {
                    errors.push(format!(
                        "configurator.fields: {field:?} is empty or listed twice"
                    ));
                }
            }
            if !configurator.executable.is_empty() && configurator.executable == self.executable {
                errors.push("configurator.executable must not be the plugin's executable".into());
            }
        }
        if let Some(threads) = &self.threads {
            errors.extend(threads.validate());
        }
        if let Some(state) = &self.state {
            if self.manifest_version < 2 {
                errors.push("state needs manifest_version 2 or later".into());
            }
            errors.extend(state.validate());
        }
        if self.partitioning.is_some() {
            if self.manifest_version < 2 {
                errors.push("partitioning needs manifest_version 2 or later".into());
            }
            if self.plugin_type != PluginType::Source {
                errors.push("partitioning is for sources".into());
            }
        }
        if let Some(shares) = &self.shares_input {
            if self.manifest_version < 2 {
                errors.push("shares_input needs manifest_version 2 or later".into());
            }
            if self.plugin_type != PluginType::Source
                || !matches!(self.partitioning, None | Some(Partitioning::OneHost))
            {
                errors.push(
                    "shares_input is for sources that run on one instance by default \
                     (partitioning: one_host)"
                        .into(),
                );
            }
            errors.extend(shares.validate("shares_input"));
        }
        if let Some(keys) = &self.filter_keys {
            if self.partitioning != Some(Partitioning::Filtered) {
                errors.push("filter_keys is for partitioning: filtered".into());
            }
            if keys.is_empty() {
                errors.push("filter_keys: at least one kind".into());
            }
        }
        if let Some(defaults) = &self.runtime_defaults
            && !defaults.is_object()
        {
            // The keys and their rules are the server's (a node's `config.runtime`);
            // it checks them on top of this, see `archive::read_package`'s `extra`.
            errors.push("runtime_defaults must be a JSON object".into());
        }
        errors
    }

    /// Problems that don't make the manifest invalid: `x-*` fields, which
    /// this server doesn't know and ignores.
    pub fn warnings(&self) -> Vec<String> {
        self.extensions
            .keys()
            .filter(|k| k.starts_with("x-"))
            .map(|k| format!("field {k:?} isn't known to this server and is ignored"))
            .collect()
    }

    /// Which of its programs a machine with `caps` runs: the first target
    /// it meets, or the package's own when it has no targets (versions 1 and
    /// 2: if `platforms` names the machine's).
    pub fn fit(&self, caps: &Capabilities) -> Result<Fit, NoFit> {
        if self.is_remote_only() {
            return Ok(Fit::Anywhere);
        }
        if let Some(targets) = &self.targets {
            let mut reasons = vec![];
            for (i, target) in targets.iter().enumerate() {
                let unmet = target.requires.unmet(caps);
                if unmet.is_empty() {
                    return Ok(Fit::Target(i));
                }
                reasons.push(format!("{}: needs {}", target.key, unmet.join(", ")));
            }
            return Err(NoFit(reasons));
        }
        let platform = caps.platform();
        match &self.platforms {
            Some(platforms) if !platforms.contains(&platform) => Err(NoFit(vec![format!(
                "package is built for {} but this hub runs on {platform}",
                platforms.join(", ")
            )])),
            _ => Ok(Fit::Anywhere),
        }
    }

    /// The folder (from the package root) that a fit's programs are in:
    /// `""` for the root.
    pub fn program_dir(&self, fit: &Fit) -> &str {
        match (fit, &self.targets) {
            (Fit::Target(i), Some(targets)) => targets.get(*i).map_or("", |t| t.dir.as_str()),
            _ => "",
        }
    }

    /// The target a fit names.
    pub fn target(&self, fit: &Fit) -> Option<&Target> {
        match (fit, &self.targets) {
            (Fit::Target(i), Some(targets)) => targets.get(*i),
            _ => None,
        }
    }

    /// The plugin's executable from the package root, on a machine the fit
    /// is for: the target's own, or the manifest's in the target's folder.
    pub fn executable_path(&self, fit: &Fit) -> String {
        match self.target(fit) {
            Some(t) => join(&t.dir, t.executable.as_deref().unwrap_or(&self.executable)),
            None => self.executable.clone(),
        }
    }

    /// The configurator's executable from the package root (as
    /// [`Self::executable_path`]); `None` without one.
    pub fn configurator_path(&self, fit: &Fit) -> Option<String> {
        let own = self
            .configurator
            .as_ref()
            .filter(|c| !c.executable.is_empty())?;
        Some(match self.target(fit) {
            Some(t) => join(&t.dir, t.configurator.as_deref().unwrap_or(&own.executable)),
            None => own.executable.clone(),
        })
    }

    /// Every program in the package from its root: each target's (or the
    /// root's) executable and configurator, and the probes. Extraction makes
    /// them executable.
    pub fn programs(&self) -> Vec<String> {
        let mut programs: Vec<String> = self
            .file_references()
            .into_iter()
            .filter(|(field, _)| is_program_field(field))
            .map(|(_, p)| p)
            .collect();
        programs.dedup();
        programs
    }

    /// Every path the manifest points to, from the package root, with the
    /// field it comes from (programs once per target).
    pub fn file_references(&self) -> Vec<(String, String)> {
        let mut refs: Vec<(String, String)> = vec![];
        let fits: Vec<(Fit, String)> = match &self.targets {
            Some(targets) => (0..targets.len())
                .map(|i| (Fit::Target(i), format!(" (target {})", targets[i].key)))
                .collect(),
            None => vec![(Fit::Anywhere, String::new())],
        };
        for (fit, label) in &fits {
            if !self.executable.is_empty()
                || self.target(fit).is_some_and(|t| t.executable.is_some())
            {
                refs.push((format!("executable{label}"), self.executable_path(fit)));
            }
            if let Some(path) = self.configurator_path(fit) {
                refs.push((format!("configurator.executable{label}"), path));
            }
        }
        for (i, p) in self.probes.iter().enumerate() {
            refs.push((format!("probes[{i}].executable"), p.executable.clone()));
        }
        refs.extend(
            self.data_references()
                .into_iter()
                .map(|(f, p)| (f.to_string(), p.to_string())),
        );
        refs
    }

    /// The files at the package root the manifest names (schemas, UI files).
    fn data_references(&self) -> Vec<(&'static str, &str)> {
        let mut refs: Vec<(&'static str, &str)> = vec![];
        if let Some(p) = &self.launch_args_schema {
            refs.push(("launch_args_schema", p.as_str()));
        }
        if let Some(p) = self.payload_schemas.input.as_ref().and_then(|s| s.file()) {
            refs.push(("payload_schemas.in", p));
        }
        if let Some(p) = self.payload_schemas.output.as_ref().and_then(|s| s.file()) {
            refs.push(("payload_schemas.out", p));
        }
        if let Some(ui) = &self.ui {
            if let Some(p) = &ui.icon {
                refs.push(("ui.icon", p));
            }
            if let Some(p) = &ui.docs {
                refs.push(("ui.docs", p));
            }
        }
        refs
    }
}

impl Ui {
    fn validate(&self) -> Vec<String> {
        let mut errors = vec![];
        let mut seen = HashSet::new();
        for c in &self.categories {
            if c.trim().is_empty() || c.chars().count() > 64 {
                errors.push(format!(
                    "ui.categories: {c:?} must be 1 to 64 characters, not blank"
                ));
            } else if !seen.insert(c.as_str()) {
                errors.push(format!("ui.categories: {c:?} is listed twice"));
            }
        }
        if let Some(color) = &self.color {
            let hex = color.strip_prefix('#').unwrap_or_default();
            if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                errors.push(format!("ui.color {color:?} must be #RRGGBB"));
            }
        }
        if let Some(icon) = &self.icon {
            let lower = icon.to_ascii_lowercase();
            if !(lower.ends_with(".svg") || lower.ends_with(".png")) {
                errors.push(format!("ui.icon {icon:?} must be an .svg or .png file"));
            }
        }
        errors
    }
}

/// Parses a JSON pointer (RFC 6901) into its reference tokens. The root
/// pointer `""` isn't allowed: a schema must be a field of the config.
pub fn parse_pointer(pointer: &str) -> Result<Vec<String>, &'static str> {
    let Some(rest) = pointer.strip_prefix('/') else {
        return Err("must be a JSON pointer starting with '/'");
    };
    let mut tokens = vec![];
    for raw in rest.split('/') {
        if raw.is_empty() {
            return Err("has an empty segment");
        }
        let mut token = String::with_capacity(raw.len());
        let mut chars = raw.chars();
        while let Some(c) = chars.next() {
            match c {
                '~' => match chars.next() {
                    Some('0') => token.push('~'),
                    Some('1') => token.push('/'),
                    _ => return Err("has '~' not followed by 0 or 1"),
                },
                c => token.push(c),
            }
        }
        tokens.push(token);
    }
    Ok(tokens)
}

pub fn is_valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

/// `MAJOR.MINOR.PATCH`, optionally followed by `-prerelease` and/or `+build`.
pub fn is_semver(version: &str) -> bool {
    let core = version.split(['-', '+']).next().unwrap_or_default();
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.bytes().all(|b| b.is_ascii_digit())
                && (p.len() == 1 || !p.starts_with('0'))
        })
        && !version.ends_with(['-', '+'])
}

/// A safe path inside the package: relative, no `..`, not empty.
pub fn check_relative_path(path: &str) -> Result<(), &'static str> {
    if path.is_empty() {
        return Err("is empty");
    }
    if path.contains('\\') {
        return Err("must use '/' as separator");
    }
    let p = Path::new(path);
    for component in p.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir => return Err("must not contain '..'"),
            Component::RootDir | Component::Prefix(_) => return Err("must be relative"),
        }
    }
    Ok(())
}

/// `dir/path` (`path` alone for the root).
/// Whether a [`Manifest::file_references`] field names a program (the
/// executable, the configurator's, a probe).
pub fn is_program_field(field: &str) -> bool {
    field.starts_with("executable")
        || field.starts_with("configurator.executable")
        || field.starts_with("probes[")
}

pub fn join(dir: &str, path: &str) -> String {
    let dir = dir.trim_end_matches('/');
    if dir.is_empty() || dir == "." {
        path.to_string()
    } else {
        format!("{dir}/{path}")
    }
}

fn validate_targets(targets: &[Target]) -> Vec<String> {
    let mut errors = vec![];
    if targets.is_empty() {
        errors.push("targets is empty (omit it for programs that run anywhere)".into());
    }
    let mut keys = HashSet::new();
    let mut dirs: Vec<(&str, Vec<String>)> = vec![];
    for (i, t) in targets.iter().enumerate() {
        let at = format!("targets[{i}]");
        if !targets::is_valid_key(&t.key) {
            errors.push(format!(
                "{at}.key {:?} must match ^[a-z0-9][a-z0-9_.-]{{0,63}}$",
                t.key
            ));
        } else if !keys.insert(t.key.as_str()) {
            errors.push(format!("{at}.key {:?} is used twice", t.key));
        }
        match check_relative_path(&t.dir) {
            Err(e) => errors.push(format!("{at}.dir {:?}: {e}", t.dir)),
            Ok(()) => {
                let parts: Vec<String> = Path::new(&t.dir)
                    .components()
                    .filter_map(|c| match c {
                        Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
                        _ => None,
                    })
                    .collect();
                if parts.is_empty() {
                    errors.push(format!("{at}.dir must be a folder below the package root"));
                } else if parts[0] == RESERVED_ENTRY {
                    errors.push(format!(
                        "{at}.dir: {RESERVED_ENTRY:?} is the node's own folder"
                    ));
                } else if let Some((other, _)) = dirs
                    .iter()
                    .find(|(_, o)| o.iter().zip(&parts).all(|(a, b)| a == b))
                {
                    errors.push(format!(
                        "{at}.dir {:?} overlaps the folder of target {other:?}",
                        t.dir
                    ));
                } else {
                    dirs.push((t.key.as_str(), parts));
                }
            }
        }
        errors.extend(t.requires.validate(&format!("{at}.requires")));
        for (field, path) in [
            ("executable", &t.executable),
            ("configurator", &t.configurator),
        ] {
            if let Some(path) = path
                && let Err(e) = check_relative_path(path)
            {
                errors.push(format!("{at}.{field} {path:?}: {e}"));
            }
        }
    }
    errors
}

/// Converts a node's `launch_args` into command-line arguments for `style`.
/// Returns every problem found (e.g. reserved or nested keys) as errors.
pub fn launch_args_to_argv(
    style: LaunchArgsStyle,
    args: &Value,
) -> Result<Vec<String>, Vec<String>> {
    if args.is_null() {
        return Ok(vec![]);
    }
    let mut argv = vec![];
    let mut errors = vec![];
    match style {
        LaunchArgsStyle::Flags => {
            let Some(map) = args.as_object() else {
                return Err(vec![
                    "launch_args must be a JSON object for launch_args_style \"flags\"".into(),
                ]);
            };
            for (key, value) in map {
                let name = key.replace('_', "-");
                if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    errors.push(format!(
                        "launch_args.{key}: key may only contain letters, digits, '_' and '-'"
                    ));
                    continue;
                }
                if RESERVED_ARGS.contains(&name.as_str()) {
                    errors.push(format!(
                        "launch_args.{key}: --{name} is set by the hub and can't be overridden"
                    ));
                    continue;
                }
                let flag = format!("--{name}");
                match value {
                    Value::Null | Value::Bool(false) => {}
                    Value::Bool(true) => argv.push(flag),
                    Value::Number(n) => argv.extend([flag, n.to_string()]),
                    Value::String(s) => argv.extend([flag, s.clone()]),
                    Value::Array(items) => {
                        for item in items {
                            match item {
                                Value::Number(n) => argv.extend([flag.clone(), n.to_string()]),
                                Value::String(s) => argv.extend([flag.clone(), s.clone()]),
                                _ => errors.push(format!(
                                    "launch_args.{key}: array items must be strings or numbers"
                                )),
                            }
                        }
                    }
                    Value::Object(_) => errors.push(format!(
                        "launch_args.{key}: nested objects aren't supported by launch_args_style \"flags\""
                    )),
                }
            }
        }
        LaunchArgsStyle::Positional => {
            let Some(items) = args.as_array() else {
                return Err(vec!["launch_args must be a JSON array of strings for launch_args_style \"positional\"".into()]);
            };
            for (i, item) in items.iter().enumerate() {
                let Some(s) = item.as_str() else {
                    errors.push(format!("launch_args[{i}]: must be a string"));
                    continue;
                };
                let flag = s
                    .trim_start_matches('-')
                    .split('=')
                    .next()
                    .unwrap_or_default();
                if s.starts_with("--") && RESERVED_ARGS.contains(&flag) {
                    errors.push(format!(
                        "launch_args[{i}]: --{flag} is set by the hub and can't be overridden"
                    ));
                    continue;
                }
                argv.push(s.to_string());
            }
        }
    }
    if errors.is_empty() {
        Ok(argv)
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn state_moves_between_places() {
        let decl: StateDecl = serde_json::from_value(json!({
            "setting": "/backend/type",
            "values": {"sqlite": "local", "redis": "durable", "database": "durable", "server": "server"},
            "default": "local"
        }))
        .unwrap();
        let on = |t: &str| json!({"backend": {"type": t}});
        assert_eq!(decl.kind_for(&on("redis")), Some(StateKind::Durable));
        assert_eq!(decl.kind_for(&json!({})), Some(StateKind::Local));
        assert_eq!(decl.kind_for(&on("other")), Some(StateKind::Local));
        assert_eq!(
            decl.moves(&on("sqlite"), &on("server")),
            Some(("sqlite".into(), "server".into()))
        );
        // Another durable store is another place.
        assert_eq!(
            decl.moves(&on("redis"), &on("database")),
            Some(("redis".into(), "database".into()))
        );
        assert_eq!(decl.moves(&on("database"), &on("database")), None);
        // Unset is the default: the same place as the value that names it.
        assert_eq!(decl.moves(&json!({}), &on("sqlite")), None);
        assert_eq!(
            decl.moves(&json!({}), &on("server")),
            Some(("local".into(), "server".into()))
        );
    }

    #[test]
    fn settings_say_which_nodes_keep_state_and_share_their_input() {
        let mut m = manifest(PluginType::Source);
        m.manifest_version = 2;
        m.payload_schemas = PayloadSchemas {
            input: None,
            output: Some(path("schema/out.json")),
        };
        m.partitioning = Some(Partitioning::OneHost);
        m.state = serde_json::from_value(json!({
            "when": {"setting": "/mode", "values": ["kv", "object"]},
            "setting": "/state/backend", "values": {"server": "server"}
        }))
        .unwrap();
        m.shares_input = serde_json::from_value(json!({
            "setting": "/mode", "values": ["core"], "or_unset": true
        }))
        .unwrap();
        assert_eq!(m.validate(), Vec::<String>::new());
        let state = m.state.clone().unwrap();
        let kv = json!({"mode": "kv"});
        assert_eq!(state.kind_for(&kv), Some(StateKind::Local));
        assert_eq!(state.kind_for(&json!({"mode": "core"})), None);
        assert_eq!(state.kind_for(&json!({})), None);
        // From keeping none to keeping some: nothing is left behind.
        assert_eq!(state.moves(&json!({}), &kv), None);
        assert!(m.shares_input(&json!({})));
        assert!(m.shares_input(&json!({"mode": "core"})));
        assert!(!m.shares_input(&kv));
        // Every host: always.
        m.partitioning = Some(Partitioning::EveryHost);
        assert!(m.shares_input(&kv));
        assert!(m.validate().iter().any(|e| e.contains("shares_input is")));
        m.partitioning = None;
        m.shares_input.as_mut().unwrap().values.clear();
        assert!(m.validate().iter().any(|e| e.contains("at least one")));
    }

    fn manifest(plugin_type: PluginType) -> Manifest {
        Manifest {
            manifest_version: 1,
            id: "http-sink".into(),
            name: "HTTP sink".into(),
            version: "0.1.0".into(),
            plugin_type,
            description: None,
            launch: None,
            executable: "bin/plugin".into(),
            platforms: None,
            targets: None,
            probes: vec![],
            launch_args_schema: None,
            launch_args_style: LaunchArgsStyle::Flags,
            payload_schemas: PayloadSchemas {
                input: Some(path("schema/in.json")),
                output: None,
            },
            runtime_defaults: None,
            ui: None,
            configurator: None,
            threads: None,
            state: None,
            slots: false,
            partitioning: None,
            shares_input: None,
            filter_keys: None,
            extensions: Default::default(),
        }
    }

    fn path(p: &str) -> SchemaSource {
        SchemaSource::Path(p.into())
    }

    #[test]
    fn remote_definitions_run_nothing_here() {
        let mut m = manifest(PluginType::Sink);
        m.manifest_version = 2;
        m.launch = Some(PluginLaunch::Remote);
        // Still a package's executable: refused.
        let errors = m.validate();
        assert!(
            errors.iter().any(|e| e.starts_with("executable:")),
            "{errors:?}"
        );
        m.executable = String::new();
        assert!(m.validate().is_empty());
        assert!(!m.file_references().iter().any(|(f, _)| *f == "executable"));
        // Fields for its nodes' endpoints, but no program.
        m.launch_args_schema = Some("schema/launch_args.json".into());
        m.configurator = Some(Configurator {
            executable: String::new(),
            fields: vec!["out_schema".into()],
            preflight: false,
            describe: false,
            machines: false,
        });
        assert!(m.validate().is_empty());
        m.configurator.as_mut().unwrap().preflight = true;
        assert!(
            m.validate()
                .iter()
                .any(|e| e.starts_with("configurator.preflight:"))
        );
        m.configurator.as_mut().unwrap().preflight = false;
        m.configurator.as_mut().unwrap().executable = "bin/config".into();
        m.platforms = Some(vec!["linux-x86_64".into()]);
        m.threads = Some(Threads {
            via: ThreadsVia::Env,
            name: "GOMAXPROCS".into(),
            value: "{n}".into(),
        });
        let errors = m.validate();
        for field in ["configurator.executable:", "platforms:", "threads:"] {
            assert!(
                errors.iter().any(|e| e.starts_with(field)),
                "{field} {errors:?}"
            );
        }
        m.manifest_version = 1;
        assert!(m.validate().iter().any(|e| e.contains("launch needs")));
        // A package without an executable.
        let mut m = manifest(PluginType::Sink);
        m.executable = String::new();
        assert_eq!(m.validate(), vec!["executable is missing"]);
        // The JSON form.
        let parsed: Manifest = serde_json::from_value(json!({
            "manifest_version": 2, "id": "far", "name": "Far", "version": "1.0.0",
            "type": "SOURCE", "launch": "remote", "payload_schemas": {"out": "out.json"}
        }))
        .unwrap();
        assert!(parsed.is_remote_only());
        assert!(parsed.validate().is_empty());
        assert!(
            !serde_json::to_value(&parsed)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("executable")
        );
    }

    #[test]
    fn valid_manifest_passes() {
        assert!(manifest(PluginType::Sink).validate().is_empty());
    }

    #[test]
    fn reports_invalid_fields() {
        let mut m = manifest(PluginType::Sink);
        m.manifest_version = 9;
        m.id = "Bad Id".into();
        m.name = " ".into();
        m.version = "1.0".into();
        m.executable = "../escape".into();
        m.platforms = Some(vec!["windows-x86_64".into()]);
        m.runtime_defaults = Some(json!([1]));
        let errors = m.validate();
        for fragment in [
            "manifest_version 9",
            "id \"Bad Id\"",
            "name is empty",
            "version \"1.0\"",
            "executable \"../escape\": must not contain '..'",
            "runtime_defaults must be a JSON object",
        ] {
            assert!(
                errors.iter().any(|e| e.contains(fragment)),
                "missing {fragment:?} in {errors:?}"
            );
        }
        assert_eq!(
            m.fit(&Capabilities::of_platform("linux", "x86_64"))
                .unwrap_err()
                .to_string(),
            "package is built for windows-x86_64 but this hub runs on linux-x86_64"
        );
        assert_eq!(
            m.fit(&Capabilities::of_platform("windows", "x86_64")),
            Ok(Fit::Anywhere)
        );
    }

    fn target(key: &str, dir: &str, requires: Value) -> Target {
        Target {
            key: key.into(),
            dir: dir.into(),
            requires: serde_json::from_value(requires).unwrap(),
            executable: None,
            configurator: None,
        }
    }

    #[test]
    fn version_3_targets() {
        let mut m = manifest(PluginType::Sink);
        m.manifest_version = 3;
        m.configurator = None;
        m.targets = Some(vec![
            target(
                "linux-gnu",
                "targets/linux-gnu",
                json!({"os": "linux", "arch": "x86_64", "libc": {"name": "glibc", "min": "2.35"}}),
            ),
            target(
                "linux-musl",
                "targets/linux-musl",
                json!({"os": "linux", "arch": "x86_64"}),
            ),
        ]);
        m.probes = vec![ProbeDecl {
            executable: "probes/gst.sh".into(),
            os: Some("linux".into()),
            arch: None,
            interval_s: None,
        }];
        assert!(m.validate().is_empty(), "{:?}", m.validate());

        let mut glibc = Capabilities::of_platform("linux", "x86_64");
        glibc.libc = Some(targets::Libc {
            name: "glibc".into(),
            version: Some("2.36".into()),
        });
        assert_eq!(m.fit(&glibc), Ok(Fit::Target(0)), "the first that fits");
        glibc.libc.as_mut().unwrap().version = Some("2.31".into());
        let fit = m.fit(&glibc).unwrap();
        assert_eq!(fit, Fit::Target(1), "an old glibc takes the fallback");
        assert_eq!(m.program_dir(&fit), "targets/linux-musl");
        let no = m
            .fit(&Capabilities::of_platform("macos", "aarch64"))
            .unwrap_err();
        assert_eq!(no.0.len(), 2);
        assert!(no.0[0].starts_with("linux-gnu: needs os linux"), "{no}");

        assert_eq!(
            m.programs(),
            [
                "targets/linux-gnu/bin/plugin",
                "targets/linux-musl/bin/plugin",
                "probes/gst.sh"
            ]
        );
        let refs: Vec<String> = m.file_references().into_iter().map(|(_, p)| p).collect();
        assert!(refs.contains(&"targets/linux-musl/bin/plugin".to_string()));
        assert!(!refs.contains(&"bin/plugin".to_string()));

        // Their own rules.
        let mut bad = m.clone();
        bad.platforms = Some(vec!["linux-x86_64".into()]);
        bad.targets = Some(vec![
            target("Linux", "config/x", json!({})),
            target("b", "targets", json!({"libc": {"name": "bionic"}})),
            target("c", "targets/c", json!({})),
            target("c", "", json!({})),
        ]);
        bad.probes[0].interval_s = Some(0);
        let errors = bad.validate();
        for fragment in [
            "platforms: a package with targets names its platforms in their requires",
            "targets[0].key \"Linux\"",
            "targets[0].dir: \"config\"",
            "targets[1].requires.libc.name",
            "targets[2].dir \"targets/c\" overlaps the folder of target \"b\"",
            "targets[3].key \"c\" is used twice",
            "targets[3].dir \"\": is empty",
            "probes[0].interval_s",
        ] {
            assert!(
                errors.iter().any(|e| e.contains(fragment)),
                "missing {fragment:?} in {errors:?}"
            );
        }
        let mut old = m.clone();
        old.manifest_version = 2;
        let errors = old.validate();
        assert!(errors.contains(&"targets needs manifest_version 3".to_string()));
        assert!(errors.contains(&"probes needs manifest_version 3".to_string()));
        let mut remote = m;
        remote.launch = Some(PluginLaunch::Remote);
        remote.executable.clear();
        let errors = remote.validate();
        assert!(
            errors
                .iter()
                .any(|e| e.starts_with("targets: a remote plugin definition"))
        );
        assert!(
            errors
                .iter()
                .any(|e| e.starts_with("probes: a remote plugin definition"))
        );
    }

    #[test]
    fn payload_schemas_follow_the_type() {
        let mut source = manifest(PluginType::Source);
        let errors = source.validate();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("payload_schemas.out is required for a SOURCE"))
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains("payload_schemas.in isn't used by a SOURCE"))
        );
        source.payload_schemas = PayloadSchemas {
            input: None,
            output: Some(path("o.json")),
        };
        assert!(source.validate().is_empty());

        let mut transform = manifest(PluginType::Transform);
        assert!(
            transform
                .validate()
                .iter()
                .any(|e| e.contains("payload_schemas.out is required"))
        );
        transform.payload_schemas.output = Some(path("o.json"));
        assert!(transform.validate().is_empty());
    }

    #[test]
    fn manifest_json_is_strict() {
        let ok = json!({"manifest_version": 1, "id": "a", "name": "A", "version": "1.0.0",
                        "type": "SINK", "executable": "a", "payload_schemas": {"in": "i.json"}});
        assert!(serde_json::from_value::<Manifest>(ok).is_ok());
        let typo = json!({"manifest_version": 1, "id": "a", "name": "A", "version": "1.0.0",
                          "type": "SINK", "executabel": "a", "payload_schemas": {"in": "i.json"}});
        let m: Manifest = serde_json::from_value(typo).unwrap();
        assert_eq!(
            m.validate(),
            ["unknown field \"executabel\"", "executable is missing"]
        );
        let bad_type = json!({"manifest_version": 1, "id": "a", "name": "A", "version": "1.0.0",
                              "type": "sink", "executable": "a"});
        assert!(serde_json::from_value::<Manifest>(bad_type).is_err());
        // unknown top-level fields: x-* is a warning, anything else an error
        let extra = json!({"manifest_version": 2, "id": "a", "name": "A", "version": "1.0.0",
                           "type": "SINK", "executable": "a", "payload_schemas": {"in": "i.json"},
                           "x-vendor": {"a": 1}, "executabel": "a"});
        let m: Manifest = serde_json::from_value(extra).unwrap();
        let errors = m.validate();
        assert_eq!(errors, ["unknown field \"executabel\""]);
        assert!(m.warnings()[0].contains("x-vendor"), "{:?}", m.warnings());
        // nested objects stay strict
        let nested = json!({"manifest_version": 2, "id": "a", "name": "A", "version": "1.0.0",
                            "type": "SINK", "executable": "a", "payload_schemas": {"in": "i.json"},
                            "ui": {"icons": "a.svg"}});
        assert!(serde_json::from_value::<Manifest>(nested).is_err());
    }

    #[test]
    fn version_2_fields() {
        let v2 = json!({"manifest_version": 2, "id": "a", "name": "A", "version": "1.0.0",
                        "type": "TRANSFORM", "executable": "bin/a",
                        "launch_args_schema": "schema/launch_args.json",
                        "payload_schemas": {
                            "in": {"from_launch_args": "/schemas/in"},
                            "out": {"from_launch_args": "/schemas/out", "default": "schema/out.json"}
                        },
                        "ui": {"icon": "ui/a.svg", "categories": ["Transform", "Scripting"],
                               "color": "#4f7cff", "docs": "README.md"}});
        let m: Manifest = serde_json::from_value(v2).unwrap();
        assert!(m.validate().is_empty(), "{:?}", m.validate());
        let refs: Vec<_> = m.file_references().into_iter().map(|(_, p)| p).collect();
        assert_eq!(
            refs,
            [
                "bin/a",
                "schema/launch_args.json",
                "schema/out.json",
                "ui/a.svg",
                "README.md"
            ]
        );
        assert_eq!(
            m.payload_schemas.input.as_ref().unwrap().pointer(),
            Some("/schemas/in")
        );

        let mut v1 = m.clone();
        v1.manifest_version = 1;
        let errors = v1.validate();
        assert!(errors.iter().any(|e| e.contains("payload_schemas.in.from_launch_args needs manifest_version 2")));
        assert!(
            errors.iter().any(|e| e == "ui needs manifest_version 2"),
            "{errors:?}"
        );

        let mut bad = m.clone();
        bad.launch_args_schema = None;
        bad.payload_schemas.input = Some(SchemaSource::FromLaunchArgs(FromLaunchArgs {
            from_launch_args: "schemas".into(),
            default: None,
        }));
        bad.ui = Some(Ui {
            icon: Some("a.gif".into()),
            categories: vec!["A".into(), "A".into(), " ".into()],
            color: Some("blue".into()),
            docs: None,
        });
        let errors = bad.validate();
        for fragment in [
            "needs a launch_args_schema",
            "must be a JSON pointer",
            "ui.icon \"a.gif\"",
            "\"A\" is listed twice",
            "\" \" must be 1 to 64",
            "ui.color \"blue\"",
        ] {
            assert!(
                errors.iter().any(|e| e.contains(fragment)),
                "missing {fragment:?} in {errors:?}"
            );
        }
    }

    #[test]
    fn json_pointers() {
        assert_eq!(parse_pointer("/a/b").unwrap(), ["a", "b"]);
        assert_eq!(parse_pointer("/a~1b/c~0d").unwrap(), ["a/b", "c~d"]);
        for bad in ["", "a", "/", "/a//b", "/a~2"] {
            assert!(parse_pointer(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn ids_and_versions() {
        for ok in ["a", "http-sink", "x_1", "0abc"] {
            assert!(is_valid_id(ok), "{ok}");
        }
        for bad in ["", "-a", "_a", "A", "a.b", "a/b", &"a".repeat(65)] {
            assert!(!is_valid_id(bad), "{bad}");
        }
        for ok in ["0.0.1", "1.2.3", "10.20.30", "1.0.0-rc.1", "1.0.0+build.5"] {
            assert!(is_semver(ok), "{ok}");
        }
        for bad in ["1.0", "1.0.0.0", "01.0.0", "1.x.0", "1.0.0-", ""] {
            assert!(!is_semver(bad), "{bad}");
        }
    }

    #[test]
    fn flags_conversion() {
        let argv = launch_args_to_argv(
            LaunchArgsStyle::Flags,
            &json!({"http_timeout_seconds": 60, "verbose": true, "quiet": false,
                    "name": "x y", "tag": ["a", 1], "unset": null}),
        )
        .unwrap();
        // serde_json orders object keys alphabetically
        assert_eq!(
            argv,
            [
                "--http-timeout-seconds",
                "60",
                "--name",
                "x y",
                "--tag",
                "a",
                "--tag",
                "1",
                "--verbose"
            ]
        );
        let errors = launch_args_to_argv(
            LaunchArgsStyle::Flags,
            &json!({"port": 1, "log_level": "debug", "nested": {"a": 1}, "bad key": 1, "list": [true]}),
        )
        .unwrap_err();
        assert_eq!(errors.len(), 5, "{errors:?}");
        assert!(launch_args_to_argv(LaunchArgsStyle::Flags, &json!([1])).is_err());
    }

    #[test]
    fn positional_conversion() {
        assert_eq!(
            launch_args_to_argv(LaunchArgsStyle::Positional, &json!(["run", "--fast"])).unwrap(),
            ["run", "--fast"]
        );
        let errors = launch_args_to_argv(
            LaunchArgsStyle::Positional,
            &json!(["--host=evil", "--id", 3]),
        )
        .unwrap_err();
        assert_eq!(errors.len(), 3, "{errors:?}");
    }
}

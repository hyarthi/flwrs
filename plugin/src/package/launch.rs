//! How a node's `launch_args` reach its plugin: the launch-args schema's
//! annotations ([`LaunchSpec`]), their checks, and the launch plan
//! ([`LaunchSpec::plan`]: command-line arguments, environment variables and
//! the files the server writes to the node's `config/` folder).
//!
//! The contract is specified in `docs/plugin-spec.md`. Manifest version 2
//! reads these keywords of the launch-args JSON Schema:
//!
//! - `writeOnly: true` on a top-level property: a secret (delivered by `env`
//!   or `file`, never on the command line).
//! - `x-flwrs-launch` on a top-level property: `{"via": "arg" | "env" | "file",
//!   "alias"?, "file_name"?, "source"?: "upload"}`. An upload field is a
//!   string (one file's name) or an array of strings (a list of files).
//! - `x-flwrs-code` on a string property: `{"language", "params", "definitions"?, "signature"?}`.
//! - UI hints: `x-flwrs-group`, `x-flwrs-order`, `x-flwrs-advanced`, `x-flwrs-widget`.
//! - `x-flwrs-platforms` on any property: the platforms it applies to (`macos`,
//!   `linux-aarch64`, ...). Editors hide it elsewhere, and a value set there
//!   is a scene-check warning; it's never refused.
//! - `x-flwrs-template` on a property: a file in the package that an editor
//!   fills an empty field with (a starting point, e.g. a sample API document
//!   or script): its text for a property that may be a string, else the JSON
//!   value it holds. Never applied by the server.
//! - `x-flwrs-listen: true` on a top-level string property: an address the
//!   plugin listens on (`host:port`), so a server can warn when two nodes
//!   would bind the same one.
//! - `x-flwrs-resource` on a top-level property: `{"type", "class"?,
//!   "field"?, "when"?, "default"?}`: the setting names something its node
//!   holds exclusively (a device, a local path, a remote location), so a
//!   server can reserve it for the node and refuse two nodes holding it.
//!   `x-flwrs-device` (`{"kind", …}`) is the shorthand for a device.
//!
//! Version 1 manifests ignore them; their `launch_args` all go on the command
//! line, as before.

use super::manifest::{
    LaunchArgsStyle, Manifest, RESERVED_ARGS, SchemaSource, check_relative_path,
    launch_args_to_argv, parse_pointer,
};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// The longest command line a node may have, in UTF-16 units as Windows
/// counts it (its limit is 32 767), checked on every platform so a scene runs
/// anywhere.
pub const MAX_COMMAND_LINE: usize = 30_000;
/// The longest value of one environment variable (same reasoning).
pub const MAX_ENV_VALUE: usize = 30_000;
/// The node folder's subfolder for the files the server provides.
pub const CONFIG_DIR: &str = "config";
/// What a file path counts as in the command-line limit when the node's
/// folder isn't known (Windows' classic `MAX_PATH`).
const PATH_ALLOWANCE: usize = 260;
/// Room kept for the executable and the bootstrap arguments.
const BOOTSTRAP_ALLOWANCE: usize = 512;

/// Environment variables a plugin's field can't be delivered in: the
/// server's own (`FLWRS_*`) and ones that change how programs are found,
/// loaded or run.
const RESERVED_ENV: &[&str] = &[
    "PATH",
    "PATHEXT",
    "HOME",
    "USERPROFILE",
    "PWD",
    "SHELL",
    "USER",
    "USERNAME",
    "LOGNAME",
    "TMPDIR",
    "TMP",
    "TEMP",
    "IFS",
    "ENV",
    "BASH_ENV",
    "COMSPEC",
    "SYSTEMROOT",
    "WINDIR",
    "NODE_OPTIONS",
    "PYTHONPATH",
    "PYTHONSTARTUP",
    "PYTHONHOME",
    "PERL5LIB",
    "PERL5OPT",
    "RUBYOPT",
    "RUBYLIB",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "CLASSPATH",
];
const RESERVED_ENV_PREFIXES: &[&str] = &["FLWRS_", "LD_", "DYLD_"];

/// The UI hints a server knows; other `x-flwrs-*` keywords are warnings.
const HINTS: &[&str] = &[
    "x-flwrs-group",
    "x-flwrs-order",
    "x-flwrs-advanced",
    "x-flwrs-widget",
    "x-flwrs-platforms",
    "x-flwrs-requires",
];
const WIDGETS: &[&str] = &["duration", "cron", "file-path", "code"];

/// How a field reaches the plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    /// `--<flag> <value>` (`true` → `--<flag>`; `false` and `null` → nothing).
    Arg,
    /// An environment variable.
    Env,
    /// A file in the node's `config/` folder; the plugin gets `--<flag> <path>`.
    File,
    /// Not delivered: a setting only the plugin's configurator (and editors)
    /// read, e.g. a preset's form whose configurator writes the settings
    /// the plugin does take.
    None,
}

/// A top-level property of the launch-args schema and how it's delivered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchField {
    pub name: String,
    pub via: Via,
    /// The flag without `--` (`Arg`, `File`) or the variable's name (`Env`).
    pub target: String,
    /// The name in `config/` (`File`, not for uploads).
    pub file_name: Option<String>,
    /// The value names a file uploaded to the node (`File`): a string, or
    /// with `upload_list` an array of names.
    pub upload: bool,
    /// An upload field holding a list of names (`"type": "array"` of strings).
    pub upload_list: bool,
    /// `writeOnly: true`.
    pub secret: bool,
}

impl LaunchField {
    /// The upload names `value` holds (an upload field's value; nothing for
    /// other fields, or values of the wrong shape).
    pub fn upload_names<'v>(&self, value: &'v Value) -> Vec<&'v str> {
        match value {
            _ if !self.upload => vec![],
            Value::String(name) => vec![name.as_str()],
            Value::Array(names) => names.iter().filter_map(Value::as_str).collect(),
            _ => vec![],
        }
    }
}

/// A code field (`x-flwrs-code`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeField {
    /// JSON pointer of the field in `launch_args`.
    pub pointer: String,
    pub language: String,
    /// The names the code is called with (it's a function body).
    pub params: Vec<String>,
    /// A file in the package with type definitions for an editor.
    pub definitions: Option<String>,
    pub signature: Option<String>,
}

/// A field holding a graph (`x-flwrs-graph`): an editor draws it with the
/// node types its catalog lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphField {
    /// JSON pointer of the property in the launch args.
    pub pointer: String,
    /// The catalog's path in the package.
    pub catalog: String,
}

/// A field with a template (`x-flwrs-template`): a package file an editor
/// fills the empty field with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TemplateField {
    /// JSON pointer of the field in `launch_args`.
    pub pointer: String,
    /// The file's path in the package.
    pub path: String,
    /// The property may be a string: the file's text is the value. Else the
    /// file holds the value as JSON (the package check parses it).
    pub text: bool,
}

/// The launch rules of a plugin: its manifest's style plus, for manifest
/// version 2, what its launch-args schema declares.
#[derive(Clone, Debug)]
pub struct LaunchSpec {
    v2: bool,
    style: LaunchArgsStyle,
    fields: BTreeMap<String, LaunchField>,
    code: Vec<CodeField>,
    /// Code fields inside `$defs` entries (pointers into the schema).
    definition_code: Vec<CodeField>,
    templates: Vec<TemplateField>,
    graphs: Vec<GraphField>,
    listen: Vec<ListenField>,
    resources: Vec<ResourceField>,
    input_pointer: Option<String>,
    output_pointer: Option<String>,
    /// The fields the plugin's configurator sets.
    configured: Vec<String>,
}

/// An address the plugin listens on (`x-flwrs-listen`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenField {
    /// The top-level property.
    pub name: String,
    /// The schema's `default`: what the plugin binds when the node leaves it out.
    pub default: Option<String>,
}

/// What sort of thing a node reserves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResourceType {
    /// A device opened exclusively (a camera, a serial port), within a
    /// `class`; compared by name.
    Device,
    /// A file or folder on the machine the node runs on.
    Path,
    /// A remote place, as a URL (`s3://…`, `sftp://…`).
    Location,
}

impl ResourceType {
    pub const ALL: [ResourceType; 3] = [Self::Device, Self::Path, Self::Location];

    pub fn name(self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::Path => "path",
            Self::Location => "location",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.name() == name)
    }
}

/// A setting naming something its node holds exclusively
/// (`x-flwrs-resource`, or `x-flwrs-device`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceField {
    /// The top-level property.
    pub name: String,
    pub resource_type: ResourceType,
    /// Devices: what sort (`camera`); claims compare within a class.
    pub class: Option<String>,
    /// The key holding the value, when the property is an object; `None`:
    /// the property's own value. A value is a string, or an array of them
    /// (one claim each).
    pub field: Option<String>,
    /// For an object: the sibling values that make it claim anything (a
    /// `type` of `camera`). Any other value claims nothing.
    pub when: Map<String, Value>,
    /// What the node claims when it names nothing (the default camera).
    /// `None`: it claims nothing.
    pub default: Option<String>,
}

/// Something a node's settings claim, as the node names it (a path may be
/// relative: the server resolves it).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ResourceClaim {
    /// The top-level property it comes from.
    pub field: String,
    pub resource_type: ResourceType,
    /// Devices only.
    pub class: Option<String>,
    pub value: String,
}

/// A file the server writes to (or links into) the node's `config/` folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigFile {
    /// Its name in `config/`.
    pub name: String,
    pub content: ConfigContent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigContent {
    /// Written from the node's config.
    Data(Vec<u8>),
    /// A link to the node's uploaded file with this name.
    Upload(String),
}

/// What a launch needs besides the executable and the bootstrap arguments.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchPlan {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub files: Vec<ConfigFile>,
}

/// Schema problems: errors refuse the package, warnings don't.
#[derive(Debug, Default)]
pub struct SchemaReport {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl LaunchSpec {
    /// The launch rules of `manifest`, whose launch-args schema is `schema`.
    /// Errors and warnings are about the schema's annotations (and, for
    /// per-node payload schemas, the manifest's pointers into it).
    pub fn new(manifest: &Manifest, schema: Option<&Value>) -> (LaunchSpec, SchemaReport) {
        let mut report = SchemaReport::default();
        let v2 = manifest.manifest_version >= 2;
        let pointer =
            |s: &Option<SchemaSource>| s.as_ref().and_then(|s| s.pointer()).map(String::from);
        let mut spec = LaunchSpec {
            v2,
            style: manifest.launch_args_style,
            fields: BTreeMap::new(),
            code: vec![],
            definition_code: vec![],
            templates: vec![],
            graphs: vec![],
            listen: Vec::new(),
            resources: Vec::new(),
            input_pointer: pointer(&manifest.payload_schemas.input),
            output_pointer: pointer(&manifest.payload_schemas.output),
            configured: manifest
                .configurator
                .as_ref()
                .map(|c| c.fields.clone())
                .unwrap_or_default(),
        };
        let Some(schema) = schema.filter(|_| v2) else {
            return (spec, report);
        };
        walk(
            schema,
            "",
            Place::Root,
            &mut Found {
                code: &mut spec.code,
                definition_code: &mut spec.definition_code,
                templates: &mut spec.templates,
                graphs: &mut spec.graphs,
            },
            &mut report,
        );
        if let Some(props) = schema.get("properties").and_then(Value::as_object) {
            for (name, prop) in props {
                if prop.get("x-flwrs-listen") == Some(&Value::Bool(true)) {
                    spec.listen.push(ListenField {
                        name: name.clone(),
                        default: prop
                            .get("default")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    });
                }
                if let Some(value) = prop.get("x-flwrs-device")
                    && let Ok(device) = device_field(name, value)
                {
                    spec.resources.push(device);
                }
                if let Some(value) = prop.get("x-flwrs-resource")
                    && let Ok(resource) = resource_field(name, value)
                {
                    spec.resources.push(resource);
                }
            }
        }
        if spec.style == LaunchArgsStyle::Positional {
            if !spec.configured.is_empty() {
                report
                    .errors
                    .push("configurator needs launch_args_style \"flags\"".into());
            }
            if annotated(schema) {
                report.errors.push(
                    "launch_args_schema: x-flwrs-launch, x-flwrs-code and writeOnly need launch_args_style \"flags\""
                        .into(),
                );
            }
            return (spec, report);
        }
        if let Some(props) = schema.get("properties").and_then(Value::as_object) {
            for (name, prop) in props {
                match field(name, prop) {
                    Ok(f) => {
                        spec.fields.insert(name.clone(), f);
                    }
                    Err(errors) => report.errors.extend(errors),
                }
            }
        }
        check_unique(&spec.fields, &mut report.errors);
        // The thread count's flag or variable must not be a launch arg's.
        if let Some(threads) = &manifest.threads {
            let clash = spec.fields.values().any(|f| match threads.via {
                crate::package::ThreadsVia::Arg => {
                    !matches!(f.via, Via::Env | Via::None) && f.target == threads.name
                }
                crate::package::ThreadsVia::Env => f.via == Via::Env && f.target == threads.name,
            });
            if clash {
                report.errors.push(format!(
                    "threads.name {:?} is also a launch arg's {}",
                    threads.name,
                    match threads.via {
                        crate::package::ThreadsVia::Arg => "flag",
                        crate::package::ThreadsVia::Env => "environment variable",
                    }
                ));
            }
        }
        for name in &spec.configured {
            match spec.fields.get(name) {
                None => report.errors.push(format!(
                    "configurator.fields: {name:?} isn't a top-level property of the launch_args_schema"
                )),
                Some(f) if f.secret => report.errors.push(format!(
                    "configurator.fields: {name:?} is a secret (writeOnly): a configurator's output is stored and shown"
                )),
                Some(_) => {}
            }
        }
        for (label, ptr) in [
            ("payload_schemas.in", &spec.input_pointer),
            ("payload_schemas.out", &spec.output_pointer),
        ] {
            if let Some(ptr) = ptr
                && let Err(e) = check_schema_pointer(schema, ptr)
            {
                report
                    .errors
                    .push(format!("{label}.from_launch_args {ptr:?}: {e}"));
            }
        }
        (spec, report)
    }

    /// The rules of a plugin without a launch-args schema, `flags` style.
    pub fn flags() -> LaunchSpec {
        LaunchSpec {
            v2: false,
            style: LaunchArgsStyle::Flags,
            fields: BTreeMap::new(),
            code: vec![],
            definition_code: vec![],
            templates: vec![],
            graphs: vec![],
            listen: Vec::new(),
            resources: vec![],
            input_pointer: None,
            output_pointer: None,
            configured: vec![],
        }
    }

    /// The fields the plugin's configurator sets (empty without one).
    pub fn configured_fields(&self) -> &[String] {
        &self.configured
    }

    /// Whether `name` is set by the configurator.
    pub fn is_configured(&self, name: &str) -> bool {
        self.configured.iter().any(|c| c == name)
    }

    /// The field named `name`.
    pub fn field(&self, name: &str) -> Option<&LaunchField> {
        self.fields.get(name)
    }

    /// The declared fields with their delivery (manifest version 2).
    pub fn fields(&self) -> impl Iterator<Item = &LaunchField> {
        self.fields.values()
    }

    /// JSON pointers of the secret fields (`writeOnly`).
    pub fn secrets(&self) -> Vec<String> {
        self.fields
            .values()
            .filter(|f| f.secret)
            .map(|f| format!("/{}", escape(&f.name)))
            .collect()
    }

    pub fn code_fields(&self) -> &[CodeField] {
        &self.code
    }

    /// Code fields inside `$defs` entries: values a definition describes
    /// wherever it's used (a graph's node settings, say). Their `pointer` is
    /// into the schema (`/$defs/<name>/properties/<key>`), not into
    /// `launch_args`, so they're for editors, not for checking a node.
    pub fn definition_code_fields(&self) -> &[CodeField] {
        &self.definition_code
    }

    /// The properties holding addresses the plugin listens on.
    pub fn listen_fields(&self) -> &[ListenField] {
        &self.listen
    }

    /// The addresses a node's `launch_args` make the plugin listen on: each
    /// listen field's value, or its default when the node leaves it out.
    pub fn listen_addresses(&self, args: &Value) -> Vec<(String, String)> {
        self.listen
            .iter()
            .filter_map(|f| {
                let value = args
                    .get(&f.name)
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| f.default.clone())?;
                Some((f.name.clone(), value))
            })
            .collect()
    }

    /// The properties naming something their node holds exclusively.
    pub fn resource_fields(&self) -> &[ResourceField] {
        &self.resources
    }

    /// What a node's `launch_args` claim. An object setting claims only
    /// when its `when` values match; a setting left out claims nothing,
    /// unless it's a plain value with a `default`. Array values claim each
    /// of their strings.
    pub fn resource_claims(&self, args: &Value) -> Vec<ResourceClaim> {
        let mut out = vec![];
        for f in &self.resources {
            let value = args.get(&f.name);
            let named = match &f.field {
                None => value,
                Some(key) => {
                    let Some(object) = value.and_then(Value::as_object) else {
                        continue;
                    };
                    if !f.when.iter().all(|(k, v)| object.get(k) == Some(v)) {
                        continue;
                    }
                    object.get(key)
                }
            };
            let values: Vec<String> = match named {
                Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
                Some(Value::Array(items)) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect(),
                Some(Value::String(_)) | None | Some(Value::Null) => {
                    f.default.iter().cloned().collect()
                }
                Some(_) => vec![],
            };
            out.extend(values.into_iter().map(|value| ResourceClaim {
                field: f.name.clone(),
                resource_type: f.resource_type,
                class: f.class.clone(),
                value,
            }));
        }
        out
    }

    /// JSON pointers of the per-node payload schemas (`in`, `out`).
    pub fn schema_pointers(&self) -> (Option<&str>, Option<&str>) {
        (
            self.input_pointer.as_deref(),
            self.output_pointer.as_deref(),
        )
    }

    /// The fields with a template (`x-flwrs-template`).
    pub fn template_fields(&self) -> &[TemplateField] {
        &self.templates
    }

    /// The fields holding a graph (`x-flwrs-graph`).
    pub fn graph_fields(&self) -> &[GraphField] {
        &self.graphs
    }

    /// Package files the schema refers to (`x-flwrs-code.definitions`,
    /// `x-flwrs-template`, `x-flwrs-graph`).
    pub fn file_references(&self) -> Vec<(String, &str)> {
        let definitions = self
            .code
            .iter()
            .chain(&self.definition_code)
            .filter_map(|c| {
                let path = c.definitions.as_deref()?;
                Some((
                    format!("launch_args_schema {}: definitions", c.pointer),
                    path,
                ))
            });
        let templates = self.templates.iter().map(|t| {
            (
                format!("launch_args_schema {}: x-flwrs-template", t.pointer),
                t.path.as_str(),
            )
        });
        let graphs = self.graphs.iter().map(|g| {
            (
                format!("launch_args_schema {}: x-flwrs-graph", g.pointer),
                g.catalog.as_str(),
            )
        });
        definitions.chain(templates).chain(graphs).collect()
    }

    /// The launch plan for a node's `launch_args`; file arguments point into
    /// `config_dir` (the node's `config/` folder, absolute). Every problem is
    /// returned.
    pub fn plan(&self, args: &Value, config_dir: &Path) -> Result<LaunchPlan, Vec<String>> {
        if !self.v2 || self.style == LaunchArgsStyle::Positional {
            return launch_args_to_argv(self.style, args).map(|argv| LaunchPlan {
                argv,
                ..Default::default()
            });
        }
        let empty = Map::new();
        let map = match args {
            Value::Null => &empty,
            Value::Object(map) => map,
            _ => return Err(vec!["launch_args must be a JSON object".into()]),
        };
        let mut plan = LaunchPlan::default();
        let mut errors = vec![];
        let mut keys: Vec<&String> = map.keys().collect();
        keys.sort();
        for key in keys {
            let value = &map[key];
            if value.is_null() {
                continue;
            }
            let field = match self.fields.get(key) {
                Some(f) => f.clone(),
                None => match undeclared(key, value) {
                    Ok(f) => f,
                    Err(e) => {
                        errors.push(e);
                        continue;
                    }
                },
            };
            if let Err(e) = deliver(&field, value, config_dir, &mut plan) {
                errors.push(format!("launch_args/{key}: {e}"));
            }
        }
        let mut names = HashSet::new();
        for f in &plan.files {
            if !names.insert(f.name.as_str()) {
                errors.push(format!(
                    "launch_args deliver two files named {:?} in config/",
                    f.name
                ));
            }
        }
        if errors.is_empty() {
            Ok(plan)
        } else {
            Err(errors)
        }
    }

    /// Everything a node's `launch_args` must satisfy apart from the JSON
    /// Schema: the conversion rules and the size limits, checked as if the
    /// node folder's path were as long as Windows allows.
    pub fn check(&self, args: &Value) -> Vec<String> {
        let placeholder = PathBuf::from("x".repeat(PATH_ALLOWANCE - CONFIG_DIR.len() - 1));
        match self.plan(args, &placeholder.join(CONFIG_DIR)) {
            Err(errors) => errors,
            Ok(plan) => {
                let mut errors = vec![];
                let length = BOOTSTRAP_ALLOWANCE + command_line_length(&plan.argv);
                if length > MAX_COMMAND_LINE {
                    errors.push(format!(
                        "launch_args make a command line of about {length} characters; the limit is {MAX_COMMAND_LINE} (deliver long values with \"via\": \"file\")"
                    ));
                }
                for (name, value) in &plan.env {
                    let length = value.encode_utf16().count();
                    if length > MAX_ENV_VALUE {
                        errors.push(format!(
                            "launch_args: environment variable {name} would be {length} characters; the limit is {MAX_ENV_VALUE}"
                        ));
                    }
                }
                errors
            }
        }
    }
}

/// Validates a node's `launch_args` against the plugin's JSON Schema (if it
/// has one) and its launch rules ([`LaunchSpec::check`]).
pub fn validate_launch_args(
    schema: Option<&jsonschema::Validator>,
    spec: &LaunchSpec,
    args: &Value,
) -> Vec<String> {
    // Omitted launch_args means "no extra arguments": validate the style's
    // empty value, so schemas with required keys still catch the omission.
    let empty = match spec.style {
        LaunchArgsStyle::Flags => Value::Object(Map::new()),
        LaunchArgsStyle::Positional => Value::Array(vec![]),
    };
    let effective = if args.is_null() { &empty } else { args };
    let mut errors: Vec<String> = match schema {
        Some(validator) => validator
            .iter_errors(effective)
            .map(|e| {
                let at = e.instance_path().to_string();
                if at.is_empty() {
                    format!("launch_args: {e}")
                } else {
                    format!("launch_args{at}: {e}")
                }
            })
            .collect(),
        None => vec![],
    };
    errors.extend(spec.check(args));
    errors
}

/// The length of `argv` as one Windows command line (each argument quoted
/// the way Rust's `Command` does it, separated by spaces), in UTF-16 units.
pub fn command_line_length(argv: &[String]) -> usize {
    argv.iter().map(|a| quoted_length(a) + 1).sum()
}

fn quoted_length(arg: &str) -> usize {
    let units = arg.encode_utf16().count();
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return units;
    }
    // Surrounding quotes, plus a backslash before each quote and before each
    // run of backslashes that ends at a quote or at the closing quote.
    let mut extra = 2;
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                extra += backslashes + 1;
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
    }
    units + extra + backslashes
}

/// Where the walk is: the schema root, a property reached through a chain of
/// `properties` (with its depth: 1 = top level), or anywhere else.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Root,
    Property(usize),
    /// Inside a `$defs` entry: the entry itself (0), or a property at that
    /// depth below it. Code there describes values the launch args hold
    /// wherever the definition is used (e.g. a graph's node settings).
    Definition(usize),
    Other,
}

/// Checks the annotations' places and shapes everywhere in the schema, and
/// collects the code fields.
/// What `walk` collects.
struct Found<'a> {
    code: &'a mut Vec<CodeField>,
    definition_code: &'a mut Vec<CodeField>,
    templates: &'a mut Vec<TemplateField>,
    graphs: &'a mut Vec<GraphField>,
}

fn walk(node: &Value, pointer: &str, place: Place, found: &mut Found, report: &mut SchemaReport) {
    match node {
        Value::Array(items) => {
            for item in items {
                walk(item, pointer, Place::Other, found, report);
            }
        }
        Value::Object(map) => {
            let at = |p: &str| {
                if p.is_empty() {
                    "the schema root".to_string()
                } else {
                    format!("launch_args{p}")
                }
            };
            let in_definition = matches!(place, Place::Definition(d) if d > 0);
            let property = matches!(place, Place::Property(_)) || in_definition;
            for (key, value) in map {
                if key == "writeOnly" && value == &Value::Bool(true) && place != Place::Property(1)
                {
                    report.errors.push(format!(
                        "launch_args_schema at {}: writeOnly (a secret) is only allowed on top-level properties",
                        at(pointer)
                    ));
                }
                let Some(_) = key.strip_prefix("x-flwrs-") else {
                    continue;
                };
                match key.as_str() {
                    "x-flwrs-launch" if place != Place::Property(1) => report.errors.push(format!(
                        "launch_args_schema at {}: x-flwrs-launch is only allowed on top-level properties",
                        at(pointer)
                    )),
                    "x-flwrs-launch" => {} // read by `field`
                    "x-flwrs-listen" if place != Place::Property(1) => report.errors.push(format!(
                        "launch_args_schema at {}: x-flwrs-listen is only allowed on top-level properties",
                        at(pointer)
                    )),
                    "x-flwrs-listen" => {
                        if value != &Value::Bool(true) || map.get("type").and_then(Value::as_str) != Some("string") {
                            report.errors.push(format!(
                                "launch_args_schema at {}: x-flwrs-listen must be true, on a string property",
                                at(pointer)
                            ));
                        }
                    }
                    "x-flwrs-device" if place != Place::Property(1) => report.errors.push(format!(
                        "launch_args_schema at {}: x-flwrs-device is only allowed on top-level properties",
                        at(pointer)
                    )),
                    "x-flwrs-device" => {
                        if let Err(e) = device_field("", value) {
                            report.errors.push(format!(
                                "launch_args_schema at {}: x-flwrs-device: {e}",
                                at(pointer)
                            ));
                        }
                    }
                    "x-flwrs-resource" if place != Place::Property(1) => report.errors.push(format!(
                        "launch_args_schema at {}: x-flwrs-resource is only allowed on top-level properties",
                        at(pointer)
                    )),
                    "x-flwrs-resource" => {
                        if let Err(e) = resource_field("", value) {
                            report.errors.push(format!(
                                "launch_args_schema at {}: x-flwrs-resource: {e}",
                                at(pointer)
                            ));
                        }
                    }
                    "x-flwrs-code" if !property => report.errors.push(format!(
                        "launch_args_schema at {}: x-flwrs-code is only allowed on properties",
                        at(pointer)
                    )),
                    "x-flwrs-code" => match code_field(pointer, map, value) {
                        Ok(c) if in_definition => found.definition_code.push(c),
                        Ok(c) => found.code.push(c),
                        Err(e) => report
                            .errors
                            .push(format!("launch_args_schema at {}: x-flwrs-code: {e}", at(pointer))),
                    },
                    "x-flwrs-template" if !property => report.errors.push(format!(
                        "launch_args_schema at {}: x-flwrs-template is only allowed on properties",
                        at(pointer)
                    )),
                    "x-flwrs-template" => match template_field(pointer, map, value) {
                        Ok(t) => found.templates.push(t),
                        Err(e) => report.errors.push(format!(
                            "launch_args_schema at {}: x-flwrs-template: {e}",
                            at(pointer)
                        )),
                    },
                    "x-flwrs-graph" if place != Place::Property(1) => report.errors.push(format!(
                        "launch_args_schema at {}: x-flwrs-graph is only allowed on top-level properties",
                        at(pointer)
                    )),
                    "x-flwrs-graph" => match graph_field(pointer, map, value) {
                        Ok(g) => found.graphs.push(g),
                        Err(e) => report.errors.push(format!(
                            "launch_args_schema at {}: x-flwrs-graph: {e}",
                            at(pointer)
                        )),
                    },
                    hint if HINTS.contains(&hint) => {
                        if let Err(e) = check_hint(hint, value) {
                            report
                                .errors
                                .push(format!("launch_args_schema at {}: {hint}: {e}", at(pointer)));
                        }
                    }
                    other => report.warnings.push(format!(
                        "launch_args_schema at {}: {other} isn't known to this server and is ignored",
                        at(pointer)
                    )),
                }
            }
            for (key, value) in map {
                if key.starts_with("x-flwrs-") {
                    continue;
                }
                if key == "properties"
                    && matches!(place, Place::Root | Place::Property(_))
                    && let Value::Object(props) = value
                {
                    let depth = match place {
                        Place::Property(d) => d + 1,
                        _ => 1,
                    };
                    for (name, prop) in props {
                        let p = format!("{pointer}/{}", escape(name));
                        walk(prop, &p, Place::Property(depth), found, report);
                    }
                } else if key == "properties"
                    && let Place::Definition(d) = place
                    && let Value::Object(props) = value
                {
                    for (name, prop) in props {
                        let p = format!("{pointer}/properties/{}", escape(name));
                        walk(prop, &p, Place::Definition(d + 1), found, report);
                    }
                } else if key == "$defs"
                    && place == Place::Root
                    && let Value::Object(defs) = value
                {
                    for (name, def) in defs {
                        let p = format!("/$defs/{}", escape(name));
                        walk(def, &p, Place::Definition(0), found, report);
                    }
                } else {
                    walk(value, pointer, Place::Other, found, report);
                }
            }
        }
        _ => {}
    }
}

/// Reads an `x-flwrs-device` annotation of the property `name`: a
/// device resource whose class is its `kind`.
fn device_field(name: &str, value: &Value) -> Result<ResourceField, String> {
    let map = value
        .as_object()
        .ok_or("must be an object: {\"kind\", \"field\"?, \"when\"?, \"default\"?}")?;
    if let Some(key) = map
        .keys()
        .find(|k| !["kind", "field", "when", "default"].contains(&k.as_str()))
    {
        return Err(format!("unknown key {key:?}"));
    }
    let kind = annotation_text(map, "kind")?.ok_or("kind is required")?;
    claim_field(name, map, ResourceType::Device, Some(kind))
}

/// Reads an `x-flwrs-resource` annotation of the property `name`.
fn resource_field(name: &str, value: &Value) -> Result<ResourceField, String> {
    let map = value
        .as_object()
        .ok_or("must be an object: {\"type\", \"class\"?, \"field\"?, \"when\"?, \"default\"?}")?;
    if let Some(key) = map
        .keys()
        .find(|k| !["type", "class", "field", "when", "default"].contains(&k.as_str()))
    {
        return Err(format!("unknown key {key:?}"));
    }
    let type_name = annotation_text(map, "type")?.ok_or("type is required")?;
    let resource_type = ResourceType::parse(&type_name)
        .ok_or_else(|| format!("unknown type {type_name:?} (device, path or location)"))?;
    let class = annotation_text(map, "class")?;
    match (resource_type, &class) {
        (ResourceType::Device, None) => return Err("a device needs a class (e.g. camera)".into()),
        (ResourceType::Path | ResourceType::Location, Some(_)) => {
            return Err(format!("class is for devices, not a {type_name}"));
        }
        _ => {}
    }
    claim_field(name, map, resource_type, class)
}

fn annotation_text(map: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
        Some(_) => Err(format!("{key} must be a non-empty string")),
    }
}

/// The keys every claim annotation shares: `field`, `when`, `default`.
fn claim_field(
    name: &str,
    map: &Map<String, Value>,
    resource_type: ResourceType,
    class: Option<String>,
) -> Result<ResourceField, String> {
    let field = annotation_text(map, "field")?;
    let default = annotation_text(map, "default")?;
    let when = match map.get("when") {
        None => Map::new(),
        Some(Value::Object(when)) => {
            if field.is_none() {
                return Err("when needs field (it applies to an object's keys)".into());
            }
            if when.values().any(|v| v.is_object() || v.is_array()) {
                return Err("when's values must be strings, numbers, booleans or null".into());
            }
            when.clone()
        }
        Some(_) => return Err("when must be an object".into()),
    };
    Ok(ResourceField {
        name: name.to_string(),
        resource_type,
        class,
        field,
        when,
        default,
    })
}

/// Whether a schema uses any of the annotations that need named fields.
fn annotated(node: &Value) -> bool {
    match node {
        Value::Array(items) => items.iter().any(annotated),
        Value::Object(map) => map.iter().any(|(k, v)| {
            k == "x-flwrs-launch"
                || k == "x-flwrs-code"
                || (k == "writeOnly" && v == &Value::Bool(true))
                || annotated(v)
        }),
        _ => false,
    }
}

fn check_hint(hint: &str, value: &Value) -> Result<(), String> {
    match hint {
        "x-flwrs-group" => match value.as_str() {
            Some(s) if !s.trim().is_empty() => Ok(()),
            _ => Err("must be a non-empty string".into()),
        },
        "x-flwrs-order" => value
            .as_i64()
            .map(|_| ())
            .ok_or_else(|| "must be an integer".into()),
        "x-flwrs-advanced" => value
            .as_bool()
            .map(|_| ())
            .ok_or_else(|| "must be true or false".into()),
        "x-flwrs-widget" => match value.as_str() {
            Some(w) if WIDGETS.contains(&w) => Ok(()),
            _ => Err(format!("must be one of {}", WIDGETS.join(", "))),
        },
        "x-flwrs-platforms" => {
            let ok = value.as_array().is_some_and(|items| {
                !items.is_empty()
                    && items
                        .iter()
                        .all(|p| p.as_str().is_some_and(is_platform_name))
            });
            if ok {
                Ok(())
            } else {
                Err("must be a non-empty list of platforms: an OS (`macos`) or `<os>-<arch>` (`linux-aarch64`)".into())
            }
        }
        "x-flwrs-requires" => super::requires::parse(value).map(|_| ()),
        _ => Ok(()),
    }
}

/// An OS (`macos`) or `<os>-<arch>` (`linux-x86_64`), as Rust names them.
fn is_platform_name(name: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && p.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    match name.split_once('-') {
        Some((os, arch)) => part(os) && part(arch),
        None => part(name),
    }
}

/// Whether `x-flwrs-platforms`' list covers `platform` (`<os>-<arch>`).
fn covers(list: &[Value], platform: &str) -> bool {
    let os = platform.split('-').next().unwrap_or(platform);
    list.iter()
        .filter_map(Value::as_str)
        .any(|p| p == platform || p == os)
}

/// The values in `args` set on properties that don't apply on `platform`
/// (`x-flwrs-platforms`): each one's JSON pointer and the platforms it's for.
/// A `oneOf` / `anyOf` branch counts when its `const` properties match.
pub fn off_platform_values(
    schema: &Value,
    args: &Value,
    platform: &str,
) -> Vec<(String, Vec<String>)> {
    let mut out = vec![];
    walk_values(schema, args, &mut |at| {
        if at.value.is_none_or(Value::is_null) {
            return false;
        }
        match at.keyword("x-flwrs-platforms").and_then(Value::as_array) {
            Some(list) if !covers(list, platform) => {
                let names = list
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                out.push((at.pointer.to_string(), names));
                false
            }
            _ => true,
        }
    });
    out.sort();
    out.dedup();
    out
}

/// A property met while walking a value along its schema
/// ([`walk_values`]).
pub(crate) struct At<'a> {
    pub root: &'a Value,
    /// The property's JSON pointer in the value.
    pub pointer: &'a str,
    /// Its schema, as written (a `$ref` not followed).
    pub schema: &'a Value,
    /// Its value, if the object has one.
    pub value: Option<&'a Value>,
    /// The object holding it, and that object's schema (followed).
    pub parent: &'a Map<String, Value>,
    pub parent_schema: &'a Value,
}

impl<'a> At<'a> {
    /// A keyword on the property's schema, or on what its `$ref` names.
    pub fn keyword(&self, name: &str) -> Option<&'a Value> {
        self.schema
            .get(name)
            .or_else(|| follow(self.root, self.schema).get(name))
    }
}

const MAX_REF_HOPS: usize = 16;
const MAX_VISIT_DEPTH: usize = 32;

/// Follows `$ref`s (local ones) from `node`.
pub(crate) fn follow<'a>(root: &'a Value, mut node: &'a Value) -> &'a Value {
    for _ in 0..MAX_REF_HOPS {
        match node
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|r| r.strip_prefix('#'))
            .and_then(|p| root.pointer(p))
        {
            Some(target) => node = target,
            None => break,
        }
    }
    node
}

/// Walks `args` along `schema`: `f` sees every property of every object
/// the schema describes (`properties`, set or not; `additionalProperties`
/// for each key set), and says whether to go into its value. `oneOf` /
/// `anyOf` branches count when their `const` properties match, `allOf` ones
/// always; arrays by `items`.
pub(crate) fn walk_values(schema: &Value, args: &Value, f: &mut dyn FnMut(&At) -> bool) {
    fn branch_matches(root: &Value, branch: &Value, value: &Value) -> bool {
        let branch = follow(root, branch);
        branch
            .get("properties")
            .and_then(Value::as_object)
            .is_none_or(|props| {
                props.iter().all(|(name, p)| {
                    follow(root, p)
                        .get("const")
                        .is_none_or(|c| value.get(name) == Some(c))
                })
            })
    }
    fn node(
        root: &Value,
        node_schema: &Value,
        value: &Value,
        pointer: &str,
        depth: usize,
        f: &mut dyn FnMut(&At) -> bool,
    ) {
        if depth > MAX_VISIT_DEPTH {
            return;
        }
        let schema = follow(root, node_schema);
        if let Some(object) = value.as_object() {
            let props = schema.get("properties").and_then(Value::as_object);
            for (name, prop) in props.into_iter().flatten() {
                let at = format!("{pointer}/{}", escape(name));
                let child = object.get(name);
                let go = f(&At {
                    root,
                    pointer: &at,
                    schema: prop,
                    value: child,
                    parent: object,
                    parent_schema: schema,
                });
                if go && let Some(child) = child.filter(|v| !v.is_null()) {
                    node(root, prop, child, &at, depth + 1, f);
                }
            }
            if let Some(extra) = schema.get("additionalProperties").filter(|e| e.is_object()) {
                for (name, child) in object {
                    if props.is_some_and(|p| p.contains_key(name)) || child.is_null() {
                        continue;
                    }
                    let at = format!("{pointer}/{}", escape(name));
                    if f(&At {
                        root,
                        pointer: &at,
                        schema: extra,
                        value: Some(child),
                        parent: object,
                        parent_schema: schema,
                    }) {
                        node(root, extra, child, &at, depth + 1, f);
                    }
                }
            }
        }
        for key in ["oneOf", "anyOf", "allOf"] {
            for branch in schema
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if key == "allOf" || branch_matches(root, branch, value) {
                    node(root, branch, value, pointer, depth + 1, f);
                }
            }
        }
        if let (Some(items), Some(list)) = (schema.get("items"), value.as_array()) {
            for (i, item) in list.iter().enumerate() {
                node(root, items, item, &format!("{pointer}/{i}"), depth + 1, f);
            }
        }
    }
    node(schema, schema, args, "", 0, f);
}

/// `x-flwrs-template`: the path of a package file. A property that may be a
/// string takes its text; any other takes the JSON value it holds.
fn template_field(
    pointer: &str,
    property: &Map<String, Value>,
    value: &Value,
) -> Result<TemplateField, String> {
    let allowed = types(property);
    let text = allowed.iter().any(|t| t == "string")
        || (allowed.is_empty()
            && !property.contains_key("properties")
            && !property.contains_key("items"));
    let Some(path) = value.as_str() else {
        return Err("must be the path of a file in the package, as a string".into());
    };
    check_relative_path(path).map_err(|e| format!("{path:?}: {e}"))?;
    Ok(TemplateField {
        pointer: pointer.to_string(),
        path: path.to_string(),
        text,
    })
}

/// `x-flwrs-graph`: `{"catalog": "<file in the package>"}`, on an object.
fn graph_field(
    pointer: &str,
    property: &Map<String, Value>,
    value: &Value,
) -> Result<GraphField, String> {
    if types(property) != ["object"] {
        return Err("the property must be an object".into());
    }
    let map = value
        .as_object()
        .ok_or("must be an object naming its catalog")?;
    if let Some(other) = map.keys().find(|k| *k != "catalog") {
        return Err(format!("unknown key {other:?}"));
    }
    let path = map
        .get("catalog")
        .and_then(Value::as_str)
        .ok_or("catalog must be the path of a file in the package")?;
    check_relative_path(path).map_err(|e| format!("{path:?}: {e}"))?;
    Ok(GraphField {
        pointer: pointer.to_string(),
        catalog: path.to_string(),
    })
}

fn code_field(
    pointer: &str,
    property: &Map<String, Value>,
    value: &Value,
) -> Result<CodeField, String> {
    if types(property).iter().any(|t| t != "string") {
        return Err("the property must be a string".into());
    }
    let Some(spec) = value.as_object() else {
        return Err("must be an object".into());
    };
    let known = ["language", "params", "definitions", "signature"];
    if let Some(k) = spec.keys().find(|k| !known.contains(&k.as_str())) {
        return Err(format!("unknown key {k:?}"));
    }
    let language = match spec.get("language").and_then(Value::as_str) {
        Some("lua") => "lua".to_string(),
        Some(other) => return Err(format!("language {other:?} isn't supported (lua)")),
        None => return Err("language is required".into()),
    };
    let params = match spec.get("params") {
        None => vec![],
        Some(Value::Array(items)) => {
            let mut params = vec![];
            for item in items {
                match item.as_str() {
                    Some(p) if is_identifier(p) && !params.iter().any(|q| q == p) => {
                        params.push(p.to_string())
                    }
                    _ => return Err(format!("params: {item} isn't a distinct identifier")),
                }
            }
            params
        }
        Some(_) => return Err("params must be a list of names".into()),
    };
    let text = |key: &str| -> Result<Option<String>, String> {
        match spec.get(key) {
            None => Ok(None),
            Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.clone())),
            Some(_) => Err(format!("{key} must be a non-empty string")),
        }
    };
    let definitions = text("definitions")?;
    if let Some(d) = &definitions {
        check_relative_path(d).map_err(|e| format!("definitions {d:?}: {e}"))?;
    }
    Ok(CodeField {
        pointer: pointer.to_string(),
        language,
        params,
        definitions,
        signature: text("signature")?,
    })
}

fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The `type` keyword as a list (empty when absent).
fn types(property: &Map<String, Value>) -> Vec<String> {
    match property.get("type") {
        Some(Value::String(t)) => vec![t.clone()],
        Some(Value::Array(ts)) => ts
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect(),
        _ => vec![],
    }
}

/// A declared top-level property's delivery.
fn field(name: &str, prop: &Value) -> Result<LaunchField, Vec<String>> {
    let at = format!("launch_args_schema at launch_args/{name}");
    let empty = Map::new();
    let prop = prop.as_object().unwrap_or(&empty);
    let types = types(prop);
    let structured = types.iter().any(|t| t == "object" || t == "array");
    let secret = prop.get("writeOnly") == Some(&Value::Bool(true));
    let mut errors = vec![];
    let launch = match prop.get("x-flwrs-launch") {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Err(vec![format!("{at}: x-flwrs-launch must be an object")]),
    };
    if let Some(k) = launch
        .keys()
        .find(|k| !["via", "alias", "file_name", "source"].contains(&k.as_str()))
    {
        errors.push(format!("{at}: x-flwrs-launch: unknown key {k:?}"));
    }
    let via = match launch.get("via").map(|v| v.as_str()) {
        None if structured => Via::File,
        None if secret => {
            errors.push(format!(
                "{at}: a secret (writeOnly) must say how it's delivered: \"via\": \"env\" or \"file\""
            ));
            Via::Env
        }
        None => Via::Arg,
        Some(Some("arg")) => Via::Arg,
        Some(Some("env")) => Via::Env,
        Some(Some("file")) => Via::File,
        Some(Some("none")) => Via::None,
        Some(_) => {
            return Err(vec![format!(
                "{at}: x-flwrs-launch.via must be \"arg\", \"env\", \"file\" or \"none\""
            )]);
        }
    };
    if structured && !matches!(via, Via::File | Via::None) {
        errors.push(format!(
            "{at}: objects and arrays can only be delivered as files (\"via\": \"file\"), or not at all (\"none\")"
        ));
    }
    if secret && via == Via::Arg {
        errors.push(format!(
            "{at}: a secret (writeOnly) can't be a command-line argument (anyone on the host can read those); use \"env\" or \"file\""
        ));
    }
    let upload = match launch.get("source").map(|v| v.as_str()) {
        None => false,
        Some(Some("upload")) => true,
        Some(_) => {
            errors.push(format!("{at}: x-flwrs-launch.source must be \"upload\""));
            false
        }
    };
    let upload_list = upload && types == ["array"] && string_items(prop);
    if upload && (via != Via::File || (structured && !upload_list)) {
        errors.push(format!(
            "{at}: \"source\": \"upload\" needs \"via\": \"file\" and a string property (the upload's name) or an array of strings (a list of uploads)"
        ));
    }
    let alias = match launch.get("alias") {
        None => None,
        Some(Value::String(a)) => Some(a.clone()),
        Some(_) => {
            errors.push(format!("{at}: x-flwrs-launch.alias must be a string"));
            None
        }
    };
    let target = match via {
        Via::Env => {
            let name = alias.unwrap_or_else(|| name.replace('-', "_").to_ascii_uppercase());
            if let Err(e) = check_env_name(&name) {
                errors.push(format!("{at}: environment variable {name:?}: {e}"));
            }
            name
        }
        Via::None => {
            if alias.is_some() {
                errors.push(format!(
                    "{at}: x-flwrs-launch.alias doesn't apply to \"via\": \"none\""
                ));
            }
            name.to_string()
        }
        Via::Arg | Via::File => {
            let flag = alias.unwrap_or_else(|| name.replace('_', "-"));
            if let Err(e) = check_flag(&flag) {
                errors.push(format!("{at}: flag --{flag}: {e}"));
            }
            flag
        }
    };
    let file_name = match (via, upload, launch.get("file_name")) {
        (Via::File, false, Some(Value::String(f))) => Some(f.clone()),
        (Via::File, false, None) => Some(default_file_name(name, prop, structured)),
        (_, _, None) => None,
        (_, _, Some(_)) => {
            errors.push(format!(
                "{at}: x-flwrs-launch.file_name is only for \"via\": \"file\" (not uploads), as a string"
            ));
            None
        }
    };
    if let Some(f) = &file_name
        && let Err(e) = check_file_name(f)
    {
        errors.push(format!("{at}: file name {f:?}: {e}"));
    }
    if errors.is_empty() {
        Ok(LaunchField {
            name: name.to_string(),
            via,
            target,
            file_name,
            upload,
            upload_list,
            secret,
        })
    } else {
        Err(errors)
    }
}

/// An array property whose items are strings.
fn string_items(prop: &Map<String, Value>) -> bool {
    prop.get("items")
        .and_then(Value::as_object)
        .is_some_and(|items| types(items) == ["string"])
}

/// A field the schema doesn't declare (when it allows extra properties):
/// values go on the command line, objects and arrays as JSON files.
fn undeclared(key: &str, value: &Value) -> Result<LaunchField, String> {
    let flag = key.replace('_', "-");
    check_flag(&flag).map_err(|e| format!("launch_args/{key}: flag --{flag}: {e}"))?;
    let structured = value.is_object() || value.is_array();
    Ok(LaunchField {
        name: key.to_string(),
        via: if structured { Via::File } else { Via::Arg },
        target: flag,
        file_name: structured.then(|| format!("{key}.json")),
        upload: false,
        upload_list: false,
        secret: false,
    })
}

fn default_file_name(name: &str, prop: &Map<String, Value>, structured: bool) -> String {
    let media = prop
        .get("contentMediaType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let ext = match media {
        "text/x-lua" => ".lua",
        "application/json" => ".json",
        "application/yaml" | "application/x-yaml" | "text/yaml" | "text/x-yaml" => ".yaml",
        "application/toml" => ".toml",
        "application/x-pem-file" => ".pem",
        "application/xml" | "text/xml" => ".xml",
        "text/csv" => ".csv",
        "text/plain" => ".txt",
        _ if structured => ".json",
        _ => "",
    };
    format!("{name}{ext}")
}

/// Delivers one value.
fn deliver(
    field: &LaunchField,
    value: &Value,
    config_dir: &Path,
    plan: &mut LaunchPlan,
) -> Result<(), String> {
    let text = |value: &Value| -> Option<String> {
        match value {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        }
    };
    let flag = format!("--{}", field.target);
    match field.via {
        Via::None => {}
        Via::Arg => match value {
            Value::Bool(true) => plan.argv.push(flag),
            Value::Bool(false) => {}
            v => {
                let t = text(v).ok_or("objects and arrays can only be delivered as files")?;
                plan.argv.extend([flag, t]);
            }
        },
        Via::Env => {
            let t = text(value).ok_or("objects and arrays can only be delivered as files")?;
            plan.env.push((field.target.clone(), t));
        }
        Via::File if field.upload => {
            // Each upload is linked into config/ by its name; the plugin gets
            // the flag once per file (none for an empty list).
            let names: Vec<&str> = match value {
                Value::String(name) if !field.upload_list => vec![name],
                Value::Array(names) if field.upload_list => names
                    .iter()
                    .map(|n| {
                        n.as_str()
                            .ok_or("must be a list of names of files uploaded to the node")
                    })
                    .collect::<Result<_, _>>()?,
                _ if field.upload_list => {
                    return Err("must be a list of names of files uploaded to the node".into());
                }
                _ => return Err("must be the name of a file uploaded to the node".into()),
            };
            for name in names {
                check_file_name(name).map_err(|e| format!("upload name {name:?}: {e}"))?;
                plan.argv.extend([
                    flag.clone(),
                    config_dir.join(name).to_string_lossy().into_owned(),
                ]);
                plan.files.push(ConfigFile {
                    name: name.to_string(),
                    content: ConfigContent::Upload(name.to_string()),
                });
            }
        }
        Via::File => {
            let (name, content) = {
                let bytes = match value {
                    Value::Object(_) | Value::Array(_) => {
                        let mut json =
                            serde_json::to_vec_pretty(value).expect("a JSON value serializes");
                        json.push(b'\n');
                        json
                    }
                    v => text(v).unwrap_or_default().into_bytes(),
                };
                let name = field
                    .file_name
                    .clone()
                    .expect("set for every non-upload file field");
                (name, ConfigContent::Data(bytes))
            };
            plan.argv
                .extend([flag, config_dir.join(&name).to_string_lossy().into_owned()]);
            plan.files.push(ConfigFile { name, content });
        }
    }
    Ok(())
}

fn check_unique(fields: &BTreeMap<String, LaunchField>, errors: &mut Vec<String>) {
    let mut flags: HashMap<&str, &str> = HashMap::new();
    let mut envs: HashMap<&str, &str> = HashMap::new();
    let mut files: HashMap<&str, &str> = HashMap::new();
    for f in fields.values() {
        let (map, what) = match f.via {
            Via::None => continue,
            Via::Env => (&mut envs, "environment variable"),
            _ => (&mut flags, "flag"),
        };
        if let Some(other) = map.insert(&f.target, &f.name) {
            errors.push(format!(
                "launch_args_schema: launch_args/{other} and launch_args/{} use the same {what} {:?}",
                f.name, f.target
            ));
        }
        if let Some(file) = &f.file_name
            && let Some(other) = files.insert(file, &f.name)
        {
            errors.push(format!(
                "launch_args_schema: launch_args/{other} and launch_args/{} use the same file name {file:?}",
                f.name
            ));
        }
    }
}

/// A flag a field can be delivered with: letters, digits and `-`, and none
/// of the bootstrap arguments.
pub fn check_flag(flag: &str) -> Result<(), &'static str> {
    if flag.is_empty()
        || flag.starts_with('-')
        || !flag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err("may only contain letters, digits, '_' and '-'");
    }
    if RESERVED_ARGS.contains(&flag) {
        return Err("is set by the hub and can't be overridden");
    }
    Ok(())
}

/// An environment variable a field can be delivered in.
pub fn check_env_name(name: &str) -> Result<(), &'static str> {
    let mut bytes = name.bytes();
    let first_ok = bytes
        .next()
        .is_some_and(|b| b.is_ascii_uppercase() || b == b'_');
    if !first_ok || !bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_') {
        return Err("must match ^[A-Z_][A-Z0-9_]*$");
    }
    if RESERVED_ENV.contains(&name) || RESERVED_ENV_PREFIXES.iter().any(|p| name.starts_with(p)) {
        return Err("is reserved (the server's own, or one that changes how programs run)");
    }
    Ok(())
}

/// A file name in `config/` (and of an upload): letters, digits, `.`, `_`
/// and `-`, 1 to 100 characters, not starting with `.`.
pub fn check_file_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() || name.len() > 100 {
        return Err("must be 1 to 100 characters");
    }
    if name.starts_with('.') {
        return Err("must not start with '.'");
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("may only contain letters, digits, '.', '_' and '-'");
    }
    Ok(())
}

/// Checks that a per-node schema's pointer leads, through `properties`, to an
/// object property of the launch-args schema.
fn check_schema_pointer(schema: &Value, pointer: &str) -> Result<(), String> {
    let tokens = parse_pointer(pointer).map_err(String::from)?;
    let mut node = schema;
    for token in &tokens {
        node = node
            .get("properties")
            .and_then(|p| p.get(token))
            .ok_or_else(|| format!("launch_args_schema has no property {token:?} there"))?;
    }
    let props = node.as_object().cloned().unwrap_or_default();
    if types(&props) != ["object"] {
        return Err("must point at a property with \"type\": \"object\"".into());
    }
    Ok(())
}

/// Escapes a JSON pointer token.
fn escape(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::manifest::{FromLaunchArgs, PayloadSchemas, PluginType};
    use serde_json::json;

    fn manifest(version: u32) -> Manifest {
        Manifest {
            manifest_version: version,
            id: "script".into(),
            name: "Script".into(),
            version: "0.1.0".into(),
            plugin_type: PluginType::Transform,
            description: None,
            launch: None,
            executable: "bin/script".into(),
            platforms: None,
            targets: None,
            probes: vec![],
            launch_args_schema: Some("schema/launch_args.json".into()),
            launch_args_style: LaunchArgsStyle::Flags,
            payload_schemas: PayloadSchemas {
                input: Some(SchemaSource::FromLaunchArgs(FromLaunchArgs {
                    from_launch_args: "/schemas/in".into(),
                    default: None,
                })),
                output: Some(SchemaSource::Path("schema/out.json".into())),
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

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "schemas": {"type": "object", "properties": {"in": {"type": "object"}}},
                "script": {
                    "type": "string", "contentMediaType": "text/x-lua",
                    "x-flwrs-launch": {"via": "file"},
                    "x-flwrs-code": {"language": "lua", "params": ["payload", "meta"], "definitions": "types/script.d.lua"}
                },
                "model": {"type": "string", "x-flwrs-launch": {"via": "file", "source": "upload"}},
                "api_key": {"type": "string", "writeOnly": true, "x-flwrs-launch": {"via": "env", "alias": "SCRIPT_API_KEY"}},
                "client_key": {"type": "string", "writeOnly": true, "contentMediaType": "application/x-pem-file",
                               "x-flwrs-launch": {"via": "file", "alias": "key"}},
                "timeout_ms": {"type": "integer", "x-flwrs-group": "Limits", "x-flwrs-advanced": true},
                "verbose": {"type": "boolean"},
                "region": {"type": "string", "x-flwrs-launch": {"via": "env"}, "x-flwrs-widget": "cron"}
            }
        })
    }

    fn spec() -> LaunchSpec {
        let (spec, report) = LaunchSpec::new(&manifest(2), Some(&schema()));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        spec
    }

    #[test]
    fn the_thread_count_is_declared_and_checked() {
        use crate::package::{Threads, ThreadsVia};
        let schema = json!({"type": "object", "properties": {
            "schemas": {"type": "object", "properties": {"in": {"type": "object"}}},
            "threads": {"type": "integer"},
            "region": {"type": "string", "x-flwrs-launch": {"via": "env", "alias": "GOMAXPROCS"}}
        }});
        let with = |via, name: &str, value: &str| {
            let mut m = manifest(2);
            m.threads = Some(Threads {
                via,
                name: name.into(),
                value: value.into(),
            });
            m
        };
        let errors = |m: &Manifest| {
            let mut e = m.validate();
            e.extend(LaunchSpec::new(m, Some(&schema)).1.errors);
            e
        };
        // Fine: a flag of its own, an env variable, a template.
        let jvm = with(
            ThreadsVia::Env,
            "JAVA_TOOL_OPTIONS",
            "-XX:ActiveProcessorCount={n}",
        );
        assert!(errors(&jvm).is_empty(), "{:?}", errors(&jvm));
        assert_eq!(
            jvm.threads.as_ref().unwrap().value_for(4),
            "-XX:ActiveProcessorCount=4"
        );
        assert!(errors(&with(ThreadsVia::Arg, "cores", "{n}")).is_empty());
        // Refused: a launch arg's flag or variable, a hub flag, the server's variables, no {n}.
        for (m, part) in [
            (
                with(ThreadsVia::Arg, "threads", "{n}"),
                "also a launch arg's flag",
            ),
            (
                with(ThreadsVia::Env, "GOMAXPROCS", "{n}"),
                "also a launch arg's environment variable",
            ),
            (with(ThreadsVia::Arg, "port", "{n}"), "set by the hub"),
            (
                with(ThreadsVia::Env, "FLWRS_THREADS", "{n}"),
                "the server's",
            ),
            (with(ThreadsVia::Env, "N", "4"), "{n}"),
            (with(ThreadsVia::Arg, "--x", "{n}"), "flag name"),
        ] {
            let e = errors(&m).join(" | ");
            assert!(e.contains(part), "{part}: {e}");
        }
        // Version 1 manifests may declare it too (their other v2-only
        // features aside, nothing about `threads` is refused).
        let mut v1 = with(ThreadsVia::Arg, "cores", "{n}");
        v1.manifest_version = 1;
        let errors = v1.validate();
        assert!(!errors.iter().any(|e| e.contains("threads")), "{errors:?}");
    }

    #[test]
    fn listen_addresses_take_the_default() {
        let schema = json!({
            "type": "object",
            "properties": {
                "schemas": {"type": "object", "properties": {"in": {"type": "object"}}},
                "listen": {"type": "string", "default": "127.0.0.1:8080", "x-flwrs-listen": true},
                "admin": {"type": "string", "x-flwrs-listen": true}
            }
        });
        let (spec, report) = LaunchSpec::new(&manifest(2), Some(&schema));
        assert!(
            report.errors.is_empty() && report.warnings.is_empty(),
            "{report:?}"
        );
        assert_eq!(spec.listen_fields().len(), 2);
        let mut found = spec.listen_addresses(&json!({"admin": "0.0.0.0:9000"}));
        found.sort();
        assert_eq!(
            found,
            [
                ("admin".to_string(), "0.0.0.0:9000".to_string()),
                ("listen".into(), "127.0.0.1:8080".into())
            ]
        );
        // Only `true`, on a top-level string property.
        let bad = json!({"type": "object", "properties": {
            "schemas": {"type": "object", "properties": {"in": {"type": "object"}}},
            "listen_port": {"type": "integer", "x-flwrs-listen": true},
            "nested": {"type": "object", "properties": {"at": {"type": "string", "x-flwrs-listen": true}}}
        }});
        let (_, report) = LaunchSpec::new(&manifest(2), Some(&bad));
        assert_eq!(report.errors.len(), 2, "{:?}", report.errors);
    }

    #[test]
    fn device_claims_follow_the_annotation() {
        let schema = json!({"type": "object", "properties": {
            "schemas": {"type": "object", "properties": {"in": {"type": "object"}}},
            "input": {"$ref": "#/$defs/input", "x-flwrs-device": {
                "kind": "camera", "field": "device", "when": {"type": "camera"}, "default": "default"
            }},
            "serial_port": {"type": "string", "x-flwrs-device": {"kind": "serial"}}
        }, "$defs": {"input": {"type": "object"}}});
        let (spec, report) = LaunchSpec::new(&manifest(2), Some(&schema));
        assert!(
            report.errors.is_empty() && report.warnings.is_empty(),
            "{report:?}"
        );
        let names = |args: Value| -> Vec<(String, String)> {
            spec.resource_claims(&args)
                .into_iter()
                .map(|c| (c.class.unwrap(), c.value))
                .collect()
        };
        let camera = |d: &str| vec![("camera".to_string(), d.to_string())];
        assert_eq!(
            names(json!({"input": {"type": "camera", "device": "/dev/video2"}})),
            camera("/dev/video2")
        );
        assert_eq!(
            names(json!({"input": {"type": "camera"}})),
            camera("default")
        );
        // A file input, or no input at all, claims nothing.
        assert!(names(json!({"input": {"type": "images", "device": "x"}})).is_empty());
        assert!(names(json!({})).is_empty());
        assert_eq!(
            names(json!({"serial_port": "/dev/ttyUSB0"})),
            [("serial".to_string(), "/dev/ttyUSB0".to_string())]
        );
    }

    #[test]
    fn device_annotations_are_checked() {
        for bad in [
            json!(true),
            json!({}),
            json!({"kind": ""}),
            json!({"kind": "camera", "extra": 1}),
            json!({"kind": "camera", "when": {"type": "camera"}}),
            json!({"kind": "camera", "field": "d", "when": {"type": ["camera"]}}),
        ] {
            let schema = json!({"type": "object", "properties": {
                "schemas": {"type": "object", "properties": {"in": {"type": "object"}}},
                "input": {"type": "object", "x-flwrs-device": bad}
            }});
            let (spec, report) = LaunchSpec::new(&manifest(2), Some(&schema));
            assert_eq!(report.errors.len(), 1, "{bad}: {:?}", report.errors);
            assert!(spec.resource_fields().is_empty(), "{bad}");
        }
        let nested = json!({"type": "object", "properties": {
            "schemas": {"type": "object", "properties": {"in": {"type": "object"}}},
            "a": {"type": "object", "properties": {"b": {"type": "string", "x-flwrs-device": {"kind": "camera"}}}}
        }});
        let (_, report) = LaunchSpec::new(&manifest(2), Some(&nested));
        assert!(
            report.errors[0].contains("top-level"),
            "{:?}",
            report.errors
        );
    }

    #[test]
    fn resource_claims_of_paths_and_locations() {
        let schema = json!({"type": "object", "properties": {
            "schemas": {"type": "object", "properties": {"in": {"type": "object"}}},
            "dir": {"type": "string", "x-flwrs-resource": {"type": "path", "default": "out"}},
            "location": {"type": "object", "x-flwrs-resource": {
                "type": "location", "field": "url", "when": {"type": "s3"}
            }},
            "reserved": {"type": "array", "x-flwrs-resource": {"type": "path"}}
        }});
        let (spec, report) = LaunchSpec::new(&manifest(2), Some(&schema));
        assert!(
            report.errors.is_empty() && report.warnings.is_empty(),
            "{report:?}"
        );
        let claims = |args: Value| -> Vec<(ResourceType, String)> {
            spec.resource_claims(&args)
                .into_iter()
                .map(|c| (c.resource_type, c.value))
                .collect()
        };
        assert_eq!(claims(json!({})), [(ResourceType::Path, "out".into())]);
        assert_eq!(
            claims(json!({
                "dir": "/data/in",
                "location": {"type": "s3", "url": "s3://bucket/a"},
                "reserved": ["/x", "", "/y"]
            })),
            [
                (ResourceType::Path, "/data/in".into()),
                (ResourceType::Location, "s3://bucket/a".into()),
                (ResourceType::Path, "/x".into()),
                (ResourceType::Path, "/y".into()),
            ]
        );
        assert_eq!(
            claims(json!({"dir": "d", "location": {"type": "gcs", "url": "gcs://b"}})),
            [(ResourceType::Path, "d".into())]
        );
        for (bad, expected) in [
            (json!({"type": "disk"}), "unknown type"),
            (json!({"type": "device"}), "needs a class"),
            (
                json!({"type": "path", "class": "x"}),
                "class is for devices",
            ),
            (json!({"class": "x"}), "type is required"),
            (json!({"type": "path", "extra": 1}), "unknown key"),
        ] {
            let schema = json!({"type": "object", "properties": {
                "schemas": {"type": "object", "properties": {"in": {"type": "object"}}},
                "dir": {"type": "string", "x-flwrs-resource": bad}
            }});
            let (spec, report) = LaunchSpec::new(&manifest(2), Some(&schema));
            assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
            assert!(report.errors[0].contains(expected), "{:?}", report.errors);
            assert!(spec.resource_fields().is_empty());
        }
    }

    #[test]
    fn graph_fields_name_a_catalog() {
        let with = |props: Value| {
            let mut props = props;
            props["schemas"] = json!({"type": "object", "properties": {"in": {"type": "object"}}});
            LaunchSpec::new(
                &manifest(2),
                Some(&json!({"type": "object", "properties": props})),
            )
        };
        let (spec, report) = with(json!({
            "graph": {"type": "object", "x-flwrs-graph": {"catalog": "schema/c.json"}}
        }));
        assert_eq!(report.errors, Vec::<String>::new());
        assert_eq!(spec.graph_fields()[0].catalog, "schema/c.json");
        assert!(
            spec.file_references()
                .iter()
                .any(|(_, p)| *p == "schema/c.json")
        );
        for (schema, expected) in [
            (
                json!({"g": {"type": "string", "x-flwrs-graph": {"catalog": "c.json"}}}),
                "must be an object",
            ),
            (
                json!({"g": {"type": "object", "x-flwrs-graph": "c.json"}}),
                "naming its catalog",
            ),
            (
                json!({"g": {"type": "object", "x-flwrs-graph": {"catalog": "../c.json"}}}),
                "x-flwrs-graph",
            ),
            (
                json!({"g": {"type": "object", "x-flwrs-graph": {"catalog": "c.json", "x": 1}}}),
                "unknown key",
            ),
            (
                json!({"a": {"type": "object", "properties": {
                "g": {"type": "object", "x-flwrs-graph": {"catalog": "c.json"}}}}}),
                "top-level",
            ),
        ] {
            let (_, report) = with(schema);
            let errors = report.errors;
            assert!(
                errors.iter().any(|e| e.contains(expected)),
                "{expected}: {errors:?}"
            );
        }
    }

    #[test]
    fn templates_name_package_files() {
        let schema = json!({"type": "object", "properties": {
            "schemas": {"type": "object", "properties": {"in": {"type": "object"}}},
            "openapi": {"type": ["object", "string"], "x-flwrs-template": "templates/openapi.yaml"},
            "count": {"type": "integer", "x-flwrs-template": "templates/count.json"},
            "nested": {"type": "object", "properties": {
                "script": {"type": "string", "x-flwrs-template": "templates/script.lua"}
            }}
        }});
        let (spec, report) = LaunchSpec::new(&manifest(2), Some(&schema));
        assert!(
            report.errors.is_empty() && report.warnings.is_empty(),
            "{report:?}"
        );
        let mut found: Vec<_> = spec
            .template_fields()
            .iter()
            .map(|t| (t.pointer.as_str(), t.path.as_str(), t.text))
            .collect();
        found.sort();
        assert_eq!(
            found,
            [
                ("/count", "templates/count.json", false),
                ("/nested/script", "templates/script.lua", true),
                ("/openapi", "templates/openapi.yaml", true)
            ]
        );
        // The package must carry them.
        let refs: Vec<_> = spec.file_references().into_iter().map(|(_, p)| p).collect();
        assert!(refs.contains(&"templates/openapi.yaml") && refs.contains(&"templates/script.lua"));

        // A path inside the package, on a property.
        let bad = json!({"type": "object", "properties": {
            "schemas": {"type": "object", "properties": {"in": {"type": "object"}}},
            "a": {"type": "string", "x-flwrs-template": "../outside.txt"},
            "b": {"type": "string", "x-flwrs-template": {"file": "t.txt"}}
        }, "x-flwrs-template": "templates/root.txt"});
        let (_, report) = LaunchSpec::new(&manifest(2), Some(&bad));
        assert_eq!(report.errors.len(), 3, "{:?}", report.errors);
    }

    #[test]
    fn reads_the_annotations() {
        let spec = spec();
        let f = |n: &str| spec.fields.get(n).unwrap().clone();
        assert_eq!(f("schemas").via, Via::File);
        assert_eq!(f("schemas").file_name.as_deref(), Some("schemas.json"));
        assert_eq!(f("script").file_name.as_deref(), Some("script.lua"));
        assert!(f("model").upload && f("model").file_name.is_none());
        assert_eq!(
            (f("api_key").via, f("api_key").target.as_str()),
            (Via::Env, "SCRIPT_API_KEY")
        );
        assert_eq!(f("client_key").file_name.as_deref(), Some("client_key.pem"));
        assert_eq!(f("client_key").target, "key");
        assert_eq!(
            (f("timeout_ms").via, f("timeout_ms").target.as_str()),
            (Via::Arg, "timeout-ms")
        );
        assert_eq!(f("region").target, "REGION");
        assert_eq!(spec.secrets(), ["/api_key", "/client_key"]);
        assert_eq!(spec.code_fields().len(), 1);
        assert_eq!(spec.code_fields()[0].pointer, "/script");
        assert_eq!(spec.code_fields()[0].params, ["payload", "meta"]);
        assert_eq!(spec.schema_pointers(), (Some("/schemas/in"), None));
        assert_eq!(spec.file_references()[0].1, "types/script.d.lua");
    }

    #[test]
    fn fields_for_the_configurator_alone_are_not_delivered() {
        let schema = json!({
            "type": "object",
            "properties": {
                "schemas": {"type": "object", "properties": {"in": {"type": "object"}}},
                "form": {"type": "object", "x-flwrs-launch": {"via": "none"}},
                "mode": {"type": "string", "x-flwrs-launch": {"via": "none"}},
                "step": {"type": "string", "x-flwrs-launch": {"via": "file"}},
                // a flag of a field that isn't delivered doesn't clash
                "other": {"type": "string", "x-flwrs-launch": {"alias": "mode"}}
            }
        });
        let (spec, report) = LaunchSpec::new(&manifest(2), Some(&schema));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(spec.field("form").unwrap().via, Via::None);
        let plan = spec
            .plan(
                &json!({"form": {"a": 1}, "mode": "x", "step": "return 1", "other": "y"}),
                Path::new("/n/config"),
            )
            .unwrap();
        let step = Path::new("/n/config").join("step");
        assert_eq!(plan.argv, ["--mode", "y", "--step", step.to_str().unwrap()]);
        assert_eq!(plan.files.len(), 1);
        assert!(plan.env.is_empty());
        let (_, report) = LaunchSpec::new(
            &manifest(2),
            Some(&json!({"type": "object", "properties": {
                "schemas": {"type": "object", "properties": {"in": {"type": "object"}}},
                "a": {"type": "string", "x-flwrs-launch": {"via": "none", "alias": "b"}}
            }})),
        );
        assert!(report.errors[0].contains("alias"), "{:?}", report.errors);
    }

    #[test]
    fn plans_a_launch() {
        let args = json!({
            "schemas": {"in": {"fields": []}},
            "script": "return payload",
            "model": "resnet50.onnx",
            "api_key": "s3cr3t",
            "timeout_ms": 100,
            "verbose": true,
            "region": null,
            "extra_flag": "x",
            "extra_obj": {"a": 1}
        });
        let plan = spec().plan(&args, Path::new("/n/config")).unwrap();
        let p = |name: &str| {
            Path::new("/n/config")
                .join(name)
                .to_string_lossy()
                .into_owned()
        };
        assert_eq!(
            plan.argv,
            [
                "--extra-flag".to_string(),
                "x".into(),
                "--extra-obj".into(),
                p("extra_obj.json"),
                "--model".into(),
                p("resnet50.onnx"),
                "--schemas".into(),
                p("schemas.json"),
                "--script".into(),
                p("script.lua"),
                "--timeout-ms".into(),
                "100".into(),
                "--verbose".into(),
            ]
        );
        assert_eq!(
            plan.env,
            [("SCRIPT_API_KEY".to_string(), "s3cr3t".to_string())]
        );
        let names: Vec<_> = plan.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "extra_obj.json",
                "resnet50.onnx",
                "schemas.json",
                "script.lua"
            ]
        );
        assert_eq!(
            plan.files[1].content,
            ConfigContent::Upload("resnet50.onnx".into())
        );
        assert_eq!(
            plan.files[3].content,
            ConfigContent::Data(b"return payload".to_vec())
        );
        let ConfigContent::Data(json) = &plan.files[2].content else {
            panic!()
        };
        assert_eq!(
            serde_json::from_slice::<Value>(json).unwrap(),
            json!({"in": {"fields": []}})
        );
    }

    #[test]
    fn plan_refuses_bad_values() {
        let spec = spec();
        let errors = spec
            .plan(
                &json!({"api_key": {"a": 1}, "model": "../x", "token": "t", "bad key": 1}),
                Path::new("/c"),
            )
            .unwrap_err();
        assert_eq!(errors.len(), 4, "{errors:?}");
        // an upload named like a generated file
        let errors = spec
            .plan(
                &json!({"model": "script.lua", "script": "x"}),
                Path::new("/c"),
            )
            .unwrap_err();
        assert!(errors[0].contains("script.lua"), "{errors:?}");
        assert!(spec.plan(&json!([1]), Path::new("/c")).is_err());
    }

    #[test]
    fn checks_the_size_limits() {
        let spec = spec();
        assert!(spec.check(&json!({"region": "eu"})).is_empty());
        let long = "x".repeat(MAX_COMMAND_LINE + 1);
        let errors = spec.check(&json!({"extra": long}));
        assert!(errors[0].contains("command line"), "{errors:?}");
        let errors = spec.check(&json!({"region": long}));
        assert!(errors[0].contains("REGION"), "{errors:?}");
        // a long value in a file is fine
        assert!(spec.check(&json!({"script": long})).is_empty());
    }

    #[test]
    fn plans_a_list_of_uploads() {
        let schema = json!({"type": "object", "properties": {
            "schemas": {"type": "object", "properties": {"in": {"type": "object"}}},
            "models": {"type": "array", "items": {"type": "string"},
                       "x-flwrs-launch": {"via": "file", "source": "upload", "alias": "model"}},
            "ca": {"type": "string", "x-flwrs-launch": {"via": "file", "source": "upload"}}
        }});
        let (spec, report) = LaunchSpec::new(&manifest(2), Some(&schema));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let models = spec.field("models").unwrap();
        assert!(models.upload && models.upload_list);
        assert_eq!(
            models.upload_names(&json!(["a.onnx", "b.onnx"])),
            ["a.onnx", "b.onnx"]
        );
        let p = |name: &str| {
            Path::new("/n/config")
                .join(name)
                .to_string_lossy()
                .into_owned()
        };
        let plan = spec
            .plan(
                &json!({"models": ["a.onnx", "b.onnx"]}),
                Path::new("/n/config"),
            )
            .unwrap();
        assert_eq!(
            plan.argv,
            [
                "--model".to_string(),
                p("a.onnx"),
                "--model".into(),
                p("b.onnx")
            ]
        );
        assert_eq!(
            plan.files,
            [
                ConfigFile {
                    name: "a.onnx".into(),
                    content: ConfigContent::Upload("a.onnx".into())
                },
                ConfigFile {
                    name: "b.onnx".into(),
                    content: ConfigContent::Upload("b.onnx".into())
                }
            ]
        );
        // An empty list delivers nothing.
        let plan = spec
            .plan(&json!({"models": []}), Path::new("/n/config"))
            .unwrap();
        assert!(plan.argv.is_empty() && plan.files.is_empty());
        // The same name twice, in the list or with another field; bad shapes.
        let config = Path::new("/n/config");
        let twice = spec.plan(&json!({"models": ["a.pem", "a.pem"]}), config);
        assert!(twice.unwrap_err()[0].contains("two files named \"a.pem\""));
        let shared = spec.plan(&json!({"models": ["a.pem"], "ca": "a.pem"}), config);
        assert!(shared.unwrap_err()[0].contains("two files named"));
        assert!(spec.plan(&json!({"models": "a.onnx"}), config).is_err());
        assert!(spec.plan(&json!({"models": ["../x"]}), config).is_err());
        assert!(spec.plan(&json!({"ca": ["a.pem"]}), config).is_err());
        // Only strings: an array of objects can't be uploads.
        let bad = json!({"type": "object", "properties": {
            "schemas": {"type": "object", "properties": {"in": {"type": "object"}}},
            "models": {"type": "array", "items": {"type": "object"},
                       "x-flwrs-launch": {"via": "file", "source": "upload"}}
        }});
        let (_, report) = LaunchSpec::new(&manifest(2), Some(&bad));
        assert!(
            report.errors[0].contains("an array of strings"),
            "{:?}",
            report.errors
        );
    }

    #[test]
    fn windows_quoting_lengths() {
        assert_eq!(quoted_length("abc"), 3);
        assert_eq!(quoted_length(""), 2);
        assert_eq!(quoted_length("a b"), 5);
        assert_eq!(quoted_length(r#"a"b"#), 6); // "a\"b"
        assert_eq!(quoted_length(r#"a\"b c"#), 10); // "a\\\"b c"
        assert_eq!(quoted_length(r"a b\"), 7); // "a b\\"
        assert_eq!(quoted_length(r"a\b"), 3);
    }

    #[test]
    fn refuses_bad_annotations() {
        let bad = json!({
            "type": "object",
            "properties": {
                "pw": {"type": "string", "writeOnly": true},
                "pw2": {"type": "string", "writeOnly": true, "x-flwrs-launch": {"via": "arg"}},
                "obj": {"type": "object", "x-flwrs-launch": {"via": "env"},
                        "properties": {"inner": {"type": "string", "writeOnly": true,
                                                 "x-flwrs-launch": {"via": "file"}}}},
                "path": {"type": "string", "x-flwrs-launch": {"via": "env", "alias": "LD_PRELOAD"}},
                "id_": {"type": "string", "x-flwrs-launch": {"alias": "id"}},
                "up": {"type": "integer", "x-flwrs-launch": {"via": "arg", "source": "upload"}},
                "a": {"type": "string", "x-flwrs-launch": {"via": "file", "file_name": "same.txt"}},
                "b": {"type": "string", "x-flwrs-launch": {"via": "file", "file_name": "same.txt"}},
                "c": {"type": "integer", "x-flwrs-code": {"language": "lua"}},
                "d": {"type": "string", "x-flwrs-code": {"language": "python"}},
                "e": {"type": "string", "x-flwrs-widget": "slider", "x-flwrs-order": "1"},
                "f": {"type": "string", "x-flwrs-launch": {"via": "file", "how": 1}}
            },
            "$defs": {"x": {"x-flwrs-code": {"language": "lua"}}}
        });
        let mut m = manifest(2);
        m.payload_schemas.input = None;
        let (_, report) = LaunchSpec::new(&m, Some(&bad));
        for fragment in [
            "launch_args/pw: a secret (writeOnly) must say",
            "launch_args/pw2: a secret (writeOnly) can't be a command-line",
            "launch_args/obj: objects and arrays can only be delivered as files",
            "launch_args/obj/inner: writeOnly",
            "launch_args/obj/inner: x-flwrs-launch is only allowed on top-level",
            "\"LD_PRELOAD\": is reserved",
            "flag --id: is set by the hub",
            "launch_args/up: \"source\": \"upload\" needs",
            "use the same file name \"same.txt\"",
            "launch_args/c: x-flwrs-code: the property must be a string",
            "language \"python\" isn't supported",
            "x-flwrs-widget: must be one of",
            "x-flwrs-order: must be an integer",
            "unknown key \"how\"",
            "launch_args/$defs/x: x-flwrs-code is only allowed on properties",
        ] {
            assert!(
                report.errors.iter().any(|e| e.contains(fragment)),
                "missing {fragment:?} in {:#?}",
                report.errors
            );
        }
    }

    #[test]
    fn code_fields_inside_definitions_are_for_editors() {
        let s = json!({
            "type": "object",
            "properties": {"graph": {"$ref": "#/$defs/node"}},
            "$defs": {
                "node": {
                    "type": "object",
                    "properties": {
                        "script": {"type": "string", "x-flwrs-code": {
                            "language": "lua", "params": ["frame"], "definitions": "types/rule.d.lua"
                        }},
                        "bad": {"type": "integer", "x-flwrs-code": {"language": "lua"}},
                        "launch": {"type": "string", "x-flwrs-launch": {"via": "env"}}
                    }
                }
            }
        });
        let mut m = manifest(2);
        m.payload_schemas.input = None;
        let (spec, report) = LaunchSpec::new(&m, Some(&s));
        // Checked like any code field, but not one of the node's own.
        assert!(spec.code_fields().is_empty());
        let defs = spec.definition_code_fields();
        assert_eq!(defs.len(), 1, "{:?}", report.errors);
        assert_eq!(defs[0].pointer, "/$defs/node/properties/script");
        assert_eq!(defs[0].params, ["frame"]);
        assert!(
            spec.file_references()
                .iter()
                .any(|(_, p)| *p == "types/rule.d.lua")
        );
        for fragment in [
            "launch_args/$defs/node/properties/bad: x-flwrs-code: the property must be a string",
            "launch_args/$defs/node/properties/launch: x-flwrs-launch is only allowed on top-level",
        ] {
            assert!(
                report.errors.iter().any(|e| e.contains(fragment)),
                "missing {fragment:?} in {:#?}",
                report.errors
            );
        }
    }

    #[test]
    fn warns_about_unknown_keywords() {
        let s = json!({"type": "object", "properties": {"a": {"type": "string", "x-flwrs-color": "red"}}});
        let mut m = manifest(2);
        m.payload_schemas.input = None;
        let (_, report) = LaunchSpec::new(&m, Some(&s));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(
            report.warnings[0].contains("x-flwrs-color"),
            "{:?}",
            report.warnings
        );
    }

    #[test]
    fn checks_per_node_schema_pointers() {
        let mut m = manifest(2);
        let s = json!({"type": "object", "properties": {"schemas": {"type": "object",
                       "properties": {"in": {"type": "string"}}}}});
        let (_, report) = LaunchSpec::new(&m, Some(&s));
        assert!(
            report.errors[0].contains("\"type\": \"object\""),
            "{:?}",
            report.errors
        );
        m.payload_schemas.input = Some(SchemaSource::FromLaunchArgs(FromLaunchArgs {
            from_launch_args: "/nope".into(),
            default: None,
        }));
        let (_, report) = LaunchSpec::new(&m, Some(&s));
        assert!(
            report.errors[0].contains("no property \"nope\""),
            "{:?}",
            report.errors
        );
    }

    #[test]
    fn version_1_ignores_annotations() {
        let (spec, report) = LaunchSpec::new(&manifest(1), Some(&schema()));
        assert!(report.errors.is_empty() && report.warnings.is_empty());
        assert!(spec.secrets().is_empty());
        let plan = spec
            .plan(&json!({"api_key": "k", "verbose": true}), Path::new("/c"))
            .unwrap();
        assert_eq!(plan.argv, ["--api-key", "k", "--verbose"]);
        assert!(plan.env.is_empty() && plan.files.is_empty());
    }

    #[test]
    fn positional_style_has_no_fields() {
        let mut m = manifest(2);
        m.payload_schemas.input = None;
        m.launch_args_style = LaunchArgsStyle::Positional;
        let (spec, report) = LaunchSpec::new(
            &m,
            Some(&json!({"type": "array", "items": {"type": "string"}})),
        );
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(
            spec.plan(&json!(["run"]), Path::new("/c")).unwrap().argv,
            ["run"]
        );
        let (_, report) = LaunchSpec::new(&m, Some(&schema()));
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("need launch_args_style \"flags\""))
        );
    }

    #[test]
    fn env_and_file_names() {
        for ok in ["A", "_X", "MQTT_PASSWORD", "A1"] {
            assert!(check_env_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "a",
            "1A",
            "A-B",
            "PATH",
            "FLWRS_TOKEN",
            "LD_LIBRARY_PATH",
            "DYLD_X",
        ] {
            assert!(check_env_name(bad).is_err(), "{bad}");
        }
        for ok in ["a.json", "resnet50.onnx", "README", "x_y-z"] {
            assert!(check_file_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", ".hidden", "a/b", "a b", "..", &"x".repeat(101)] {
            assert!(check_file_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn validates_against_the_schema_too() {
        let spec = spec();
        let validator = jsonschema::validator_for(&schema()).unwrap();
        assert!(
            validate_launch_args(Some(&validator), &spec, &json!({"timeout_ms": 5})).is_empty()
        );
        let errors = validate_launch_args(Some(&validator), &spec, &json!({"timeout_ms": "x"}));
        assert!(
            errors[0].starts_with("launch_args/timeout_ms:"),
            "{errors:?}"
        );
        let required =
            jsonschema::validator_for(&json!({"type": "object", "required": ["a"]})).unwrap();
        assert!(!validate_launch_args(Some(&required), &spec, &Value::Null).is_empty());
    }

    #[test]
    fn platform_hints_are_checked_and_found() {
        for good in [json!(["macos"]), json!(["linux-aarch64", "windows"])] {
            assert!(check_hint("x-flwrs-platforms", &good).is_ok(), "{good}");
        }
        for bad in [
            json!([]),
            json!("macos"),
            json!([1]),
            json!(["Mac OS"]),
            json!(["a-b-c"]),
        ] {
            assert!(check_hint("x-flwrs-platforms", &bad).is_err(), "{bad}");
        }
        let schema = json!({
            "properties": {
                "input": { "$ref": "#/$defs/input" },
                "tune": { "type": "integer", "x-flwrs-platforms": ["linux-aarch64"] }
            },
            "$defs": { "input": { "oneOf": [
                { "properties": {
                    "type": { "const": "camera" },
                    "backend": { "type": "string", "x-flwrs-platforms": ["macos"] }
                } },
                { "properties": {
                    "type": { "const": "file" },
                    "backend": { "type": "string" }
                } }
            ] } }
        });
        let camera = json!({"input": {"type": "camera", "backend": "x"}, "tune": 1});
        assert_eq!(
            off_platform_values(&schema, &camera, "linux-x86_64"),
            vec![
                ("/input/backend".to_string(), vec!["macos".to_string()]),
                ("/tune".to_string(), vec!["linux-aarch64".to_string()]),
            ]
        );
        assert_eq!(
            off_platform_values(&schema, &camera, "macos-aarch64"),
            vec![("/tune".to_string(), vec!["linux-aarch64".to_string()])]
        );
        // The other branch's `backend` has no restriction; unset is fine too.
        let file = json!({"input": {"type": "file", "backend": "x"}});
        assert!(off_platform_values(&schema, &file, "linux-x86_64").is_empty());
        assert!(off_platform_values(&schema, &json!({}), "linux-x86_64").is_empty());
    }
}

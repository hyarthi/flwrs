//! The node's settings: the launch args as the configurator gets them (JSON)
//! and as the plugin gets them (flags and files, turned back into the same
//! JSON by [`Args::form`]), checked once by [`Form::check`].

use clap::Parser;
use flwrs_plugin::cli::Bootstrap;
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::rules;
use flwrs_plugin_kit::binary::BinaryAs;
use flwrs_plugin_kit::storage::args::LocationArgs;
use flwrs_plugin_kit::storage::template::Template;
use flwrs_plugin_kit::storage::{Filter, IfExists, LocationConfig};
use flwrs_types::path::Path as DotPath;
use jiff::tz::TimeZone;
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use std::path::{Path, PathBuf};

/// Steps per event, at most.
pub const MAX_STEPS: usize = 16;
/// What a read takes by default, at most.
pub const DEFAULT_MAX_BYTES: u64 = 16 << 20;
/// What a list gives by default, at most.
pub const DEFAULT_MAX_ENTRIES: u64 = 1000;

/// flwrs transform plugin that runs file operations per event
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(flatten)]
    pub bootstrap: Bootstrap,

    /// JSON file: where the files are ({"type": "local", "root": …}, s3, gcs, azure)
    #[arg(long)]
    pub location: PathBuf,
    #[command(flatten)]
    pub location_args: LocationArgs,
    /// JSON file: the steps, in order
    #[arg(long)]
    pub steps: PathBuf,
    /// The time zone of {time} in paths (default UTC)
    #[arg(long)]
    pub timezone: Option<String>,
    /// nack, drop or emit: what a step that fails does
    #[arg(long)]
    pub on_error: Option<String>,
    /// The field emit writes why a step failed to
    #[arg(long)]
    pub error_field: Option<String>,
    /// bytes or blob: how read steps' contents are declared and made
    #[arg(long)]
    pub binary_as: Option<String>,
    /// JSON file: the events' payload schema ({"fields": […]})
    #[arg(long)]
    pub in_schema: PathBuf,
    /// JSON file: the node's payload schemas, {"in": …, "out": …} (configured)
    #[arg(long)]
    pub schemas: Option<PathBuf>,
}

impl Args {
    /// The settings as the launch args' JSON (files read), for [`Form`].
    pub fn form(&self) -> Result<Json, Vec<String>> {
        let mut problems = vec![];
        let mut out = Map::new();
        for (key, value) in [
            ("timezone", &self.timezone),
            ("on_error", &self.on_error),
            ("error_field", &self.error_field),
            ("binary_as", &self.binary_as),
        ] {
            if let Some(v) = value {
                out.insert(key.into(), json!(v));
            }
        }
        for (key, path) in [
            ("location", Some(&self.location)),
            ("steps", Some(&self.steps)),
            ("in_schema", Some(&self.in_schema)),
            ("schemas", self.schemas.as_ref()),
        ] {
            if let Some(path) = path {
                match flwrs_plugin::cli::read_json(path) {
                    Ok(v) => {
                        out.insert(key.into(), v);
                    }
                    Err(e) => problems.push(format!("--{}: {e}", key.replace('_', "-"))),
                }
            }
        }
        self.location_args.form_into(&mut out, &mut problems);
        if problems.is_empty() {
            Ok(Json::Object(out))
        } else {
            Err(problems)
        }
    }
}

/// What a step that fails does.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum OnError {
    /// Refused for good: the error catch reports it.
    #[default]
    Nack,
    /// Left out, with a WARN (rate-limited).
    Drop,
    /// Sent on with `error_field` set (route it with an edge's `when`).
    Emit,
}

/// A step as written in the settings.
#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct StepForm {
    op: String,
    path: String,
    to: Option<String>,
    output: Option<String>,
    /// read: STRING, not BYTES.
    #[serde(default)]
    as_text: bool,
    /// read: at most this many bytes.
    max_bytes: Option<u64>,
    /// read: a missing file fails the step (else the output is null).
    required: Option<bool>,
    /// list: the folders below too.
    #[serde(default)]
    recursive: bool,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    max_entries: Option<u64>,
    /// write: the field written (BYTES, STRING or BLOB_REF).
    from: Option<String>,
    if_exists: Option<IfExists>,
}

#[derive(Debug, Clone)]
pub enum StepOp {
    Read {
        as_text: bool,
        max_bytes: u64,
        required: bool,
    },
    Stat,
    List {
        recursive: bool,
        filter: Filter,
        max_entries: u64,
    },
    Write {
        from: DotPath,
        if_exists: IfExists,
    },
    Delete,
    Copy {
        to: Template,
        if_exists: IfExists,
    },
    Move {
        to: Template,
        if_exists: IfExists,
    },
}

#[derive(Debug, Clone)]
pub struct StepSpec {
    pub op: StepOp,
    /// `None`: the root (a list's `""`).
    pub path: Option<Template>,
    /// The top-level field its result goes to.
    pub output: Option<String>,
}

impl StepSpec {
    /// The templates it renders.
    pub fn templates(&self) -> Vec<(&'static str, &Template)> {
        let mut out: Vec<_> = self.path.iter().map(|p| ("path", p)).collect();
        if let StepOp::Copy { to, .. } | StepOp::Move { to, .. } = &self.op {
            out.push(("to", to));
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub location: LocationConfig,
    pub location_credentials: Option<String>,
    pub location_ca: Option<String>,
    pub reservations: Option<Vec<String>>,
    pub steps: Vec<StepSpec>,
    pub tz: TimeZone,
    pub on_error: OnError,
    pub error_field: String,
    /// How read steps' contents are declared and made (not `as_text`).
    pub binary_as: BinaryAs,
    pub in_schema: SchemaDefinition,
    /// The configured payload schemas, if set.
    pub schemas: Option<(SchemaDefinition, SchemaDefinition)>,
}

/// The launch args as JSON (the configured fields may be missing).
#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct Form {
    pub location: LocationConfig,
    /// Never here but in a test's settings (it comes as an env var).
    pub location_secret: Option<String>,
    pub location_credentials: Option<String>,
    pub location_ca: Option<String>,
    /// Configured: a remote location's URL.
    pub reservations: Option<Vec<String>>,
    steps: Vec<StepForm>,
    timezone: Option<String>,
    on_error: Option<OnError>,
    error_field: Option<String>,
    binary_as: Option<BinaryAs>,
    in_schema: Json,
    schemas: Option<Json>,
}

fn template(name: &str, text: &str, problems: &mut Vec<String>) -> Option<Template> {
    Template::parse(text)
        .map_err(|e| problems.push(format!("{name}: {e}")))
        .ok()
}

impl StepForm {
    fn check(self, at: &str, problems: &mut Vec<String>) -> Option<StepSpec> {
        let before = problems.len();
        let allowed: &[&str] = match self.op.as_str() {
            "read" => &["output", "as_text", "max_bytes", "required"],
            "stat" => &["output"],
            "list" => &["output", "recursive", "include", "exclude", "max_entries"],
            "write" => &["output", "from", "if_exists"],
            "delete" => &["output"],
            "copy" | "move" => &["output", "to", "if_exists"],
            other => {
                problems.push(format!(
                    "{at}.op: {other:?}: read, stat, list, write, delete, copy or move"
                ));
                return None;
            }
        };
        let given = [
            ("to", self.to.is_some()),
            ("output", self.output.is_some()),
            ("as_text", self.as_text),
            ("max_bytes", self.max_bytes.is_some()),
            ("required", self.required.is_some()),
            ("recursive", self.recursive),
            ("include", !self.include.is_empty()),
            ("exclude", !self.exclude.is_empty()),
            ("max_entries", self.max_entries.is_some()),
            ("from", self.from.is_some()),
            ("if_exists", self.if_exists.is_some()),
        ];
        for (name, set) in given {
            if set && !allowed.contains(&name) {
                problems.push(format!("{at}.{name}: not a setting of {}", self.op));
            }
        }
        if let Some(output) = &self.output
            && (output.is_empty() || output.contains('.'))
        {
            problems.push(format!("{at}.output: a top-level field's name"));
        }
        if matches!(self.op.as_str(), "read" | "stat" | "list") && self.output.is_none() {
            problems.push(format!(
                "{at}.output: where the result goes (a field's name)"
            ));
        }
        let path = if self.path.is_empty() {
            if self.op != "list" {
                problems.push(format!("{at}.path: a file's path"));
            }
            None
        } else {
            template(&format!("{at}.path"), &self.path, problems)
        };
        let if_exists = self.if_exists.unwrap_or_default();
        let op = match self.op.as_str() {
            "read" => StepOp::Read {
                as_text: self.as_text,
                max_bytes: match self.max_bytes {
                    None => DEFAULT_MAX_BYTES,
                    Some(n @ 1..) => n,
                    Some(_) => {
                        problems.push(format!("{at}.max_bytes: at least 1"));
                        1
                    }
                },
                required: self.required.unwrap_or(true),
            },
            "stat" => StepOp::Stat,
            "list" => StepOp::List {
                recursive: self.recursive,
                filter: match Filter::new(&self.include, &self.exclude) {
                    Ok(f) => f,
                    Err(e) => {
                        problems.extend(e.into_iter().map(|e| format!("{at}.{e}")));
                        Filter::new(&[], &[]).expect("no globs")
                    }
                },
                max_entries: match self.max_entries {
                    None => DEFAULT_MAX_ENTRIES,
                    Some(n @ 1..=100_000) => n,
                    Some(_) => {
                        problems.push(format!("{at}.max_entries: 1 to 100000"));
                        1
                    }
                },
            },
            "write" => {
                let from = match self.from.as_deref() {
                    None => {
                        problems.push(format!(
                            "{at}.from: the field written (BYTES, STRING or BLOB_REF)"
                        ));
                        None
                    }
                    Some(f) => DotPath::parse(f)
                        .map_err(|e| problems.push(format!("{at}.from: {e}")))
                        .ok(),
                };
                StepOp::Write {
                    from: from.unwrap_or_else(|| DotPath::parse("x").expect("a path")),
                    if_exists,
                }
            }
            "delete" => StepOp::Delete,
            op => {
                let to = match self.to.as_deref() {
                    None | Some("") => {
                        problems.push(format!("{at}.to: where the file goes"));
                        None
                    }
                    Some(t) => template(&format!("{at}.to"), t, problems),
                };
                let to = to.unwrap_or_else(|| Template::parse("x").expect("a template"));
                if op == "copy" {
                    StepOp::Copy { to, if_exists }
                } else {
                    StepOp::Move { to, if_exists }
                }
            }
        };
        (problems.len() == before).then(|| StepSpec {
            op,
            path,
            output: self.output,
        })
    }
}

impl Form {
    pub fn parse(json: &Json) -> Result<Form, Vec<String>> {
        serde_json::from_value(json.clone()).map_err(|e| vec![format!("the settings: {e}")])
    }

    pub fn check(self) -> Result<Settings, Vec<String>> {
        let mut problems: Vec<String> = flwrs_plugin_kit::storage::args::check(
            &self.location,
            (
                self.location_credentials.is_some(),
                self.location_ca.is_some(),
            ),
        );
        if self.steps.is_empty() {
            problems.push("steps: at least one".into());
        }
        if self.steps.len() > MAX_STEPS {
            problems.push(format!("steps: at most {MAX_STEPS}"));
        }
        let steps: Vec<StepSpec> = self
            .steps
            .into_iter()
            .enumerate()
            .filter_map(|(i, s)| s.check(&format!("steps[{i}]"), &mut problems))
            .collect();
        let tz = match self.timezone.as_deref() {
            None | Some("UTC") => TimeZone::UTC,
            Some(name) => TimeZone::get(name).unwrap_or_else(|e| {
                problems.push(format!("timezone {name:?}: {e}"));
                TimeZone::UTC
            }),
        };
        let error_field = self.error_field.unwrap_or_else(|| "file_error".into());
        if error_field.is_empty() || error_field.contains('.') {
            problems.push("error_field: a top-level field's name".into());
        }
        let in_schema = schema_of("in_schema", &self.in_schema, &mut problems);
        let schemas = self.schemas.as_ref().and_then(|j| {
            let input = schema_of(
                "schemas.in",
                j.get("in").unwrap_or(&Json::Null),
                &mut problems,
            );
            let output = schema_of(
                "schemas.out",
                j.get("out").unwrap_or(&Json::Null),
                &mut problems,
            );
            input.zip(output)
        });
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(Settings {
            location: self.location,
            location_credentials: self.location_credentials,
            location_ca: self.location_ca,
            reservations: self.reservations,
            steps,
            tz,
            on_error: self.on_error.unwrap_or_default(),
            error_field,
            binary_as: self.binary_as.unwrap_or_default(),
            in_schema: in_schema.expect("checked"),
            schemas,
        })
    }
}

impl Settings {
    /// The uploads' paths in `dir` (the configurator's `config/`, the
    /// node's folder for the plugin).
    pub fn uploads_in(&self, dir: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
        (
            self.location_credentials.as_ref().map(|n| dir.join(n)),
            self.location_ca.as_ref().map(|n| dir.join(n)),
        )
    }
}

fn schema_of(name: &str, json: &Json, problems: &mut Vec<String>) -> Option<SchemaDefinition> {
    match rules::parse_json(&json.to_string()) {
        Ok(schema) => {
            let errors = rules::check_well_formed(&schema);
            if errors.is_empty() {
                Some(schema)
            } else {
                problems.extend(errors.into_iter().map(|e| format!("{name}: {e}")));
                None
            }
        }
        Err(e) => {
            problems.push(format!("{name}: {e}"));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Json {
        json!({
            "location": {"type": "local", "root": "files"},
            "in_schema": {"fields": [{"key": "name", "type": "STRING"}]},
            "steps": [{"op": "read", "path": "in/{name}", "output": "content"}]
        })
    }

    #[test]
    fn defaults() {
        let s = Form::parse(&base()).unwrap().check().unwrap();
        assert_eq!(s.on_error, OnError::Nack);
        assert_eq!(s.error_field, "file_error");
        assert_eq!(s.binary_as, BinaryAs::Bytes);
        let StepOp::Read {
            as_text,
            max_bytes,
            required,
        } = s.steps[0].op
        else {
            panic!()
        };
        assert!(!as_text && required);
        assert_eq!(max_bytes, DEFAULT_MAX_BYTES);
    }

    #[test]
    fn every_problem() {
        let mut args = base();
        args["timezone"] = json!("Mars/Base");
        args["error_field"] = json!("a.b");
        args["location_ca"] = json!("ca.pem");
        args["steps"] = json!([
            {"op": "read", "path": "x"},
            {"op": "stat", "path": "{", "output": "s"},
            {"op": "list", "path": "", "output": "l", "include": ["["], "max_entries": 0},
            {"op": "write", "path": "x", "as_text": true},
            {"op": "copy", "path": "x"},
            {"op": "touch", "path": "x"},
            {"op": "delete", "path": ""}
        ]);
        let all = Form::parse(&args).unwrap().check().unwrap_err().join("\n");
        for needle in [
            "timezone",
            "error_field",
            "location_ca",
            "steps[0].output",
            "steps[1].path",
            "steps[2].include",
            "steps[2].max_entries",
            "steps[3].as_text: not a setting of write",
            "steps[3].from",
            "steps[4].to",
            "steps[5].op",
            "steps[6].path: a file's path",
        ] {
            assert!(all.contains(needle), "{needle} missing in:\n{all}");
        }
    }
}

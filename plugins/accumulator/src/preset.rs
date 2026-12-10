//! Presets: packages that run the accumulator with settings their
//! configurator writes. A preset's node settings are a form (delivered to no
//! one: `"via": "none"`); its configurator turns them into the accumulator's
//! own settings (its configured fields: `schemas`, `key`, `init`, `step`,
//! `on_timer`, `window`), Lua included. The form is what's stored and edited;
//! the Lua is derived again on every change and every upgrade.
//!
//! This module has what the presets' configurators share: reading the form
//! ([`Form`]), the result ([`Generated`]) checked as the plugin will read it,
//! and Lua literals ([`lua_string`]).

use crate::engine::{FINISH_PARAMS, INIT_PARAMS, ON_TIMER_PARAMS, STEP_PARAMS};
use flwrs_plugin::schema::payload::{FieldDefinition, SchemaDefinition};
use flwrs_plugin::schema::rules;
use flwrs_script_transform::store::parse_duration_ms;
use flwrs_types::path::Path;
use serde_json::{Map, Value, json};

/// The configured fields every preset's manifest lists.
pub const FIELDS: [&str; 7] = [
    "schemas", "key", "init", "step", "finish", "on_timer", "window",
];

/// A preset's form (its launch args), read with every problem collected.
pub struct Form<'a> {
    args: &'a Value,
    pub problems: Vec<String>,
}

impl<'a> Form<'a> {
    pub fn new(args: &'a Value) -> Self {
        Self {
            args,
            problems: vec![],
        }
    }

    fn get(&self, name: &str) -> Option<&'a Value> {
        self.args.get(name).filter(|v| !v.is_null())
    }

    /// A string setting; empty counts as unset.
    pub fn text(&mut self, name: &str) -> Option<String> {
        match self.get(name) {
            None => None,
            Some(Value::String(s)) if s.trim().is_empty() => None,
            Some(Value::String(s)) => Some(s.trim().to_string()),
            Some(other) => {
                self.problems
                    .push(format!("{name}: must be text, not {other}"));
                None
            }
        }
    }

    /// One of `choices` (the first is the default).
    pub fn choice(&mut self, name: &str, choices: &[&'static str]) -> &'static str {
        match self.text(name) {
            None => choices[0],
            Some(v) => choices
                .iter()
                .find(|c| **c == v)
                .copied()
                .unwrap_or_else(|| {
                    self.problems
                        .push(format!("{name}: must be one of {}", choices.join(", ")));
                    choices[0]
                }),
        }
    }

    /// A duration (`500ms`, `10s`, `5m`, `1h30m`, `1d`) in ms, longer than 0.
    pub fn duration(&mut self, name: &str, default: Option<&str>) -> Option<i64> {
        let text = self.text(name).or(default.map(str::to_string));
        let Some(text) = text else {
            self.problems.push(format!("{name}: required"));
            return None;
        };
        match parse_duration_ms(&text) {
            Ok(ms) if ms > 0 => Some(ms),
            Ok(_) => {
                self.problems.push(format!("{name}: must be longer than 0"));
                None
            }
            Err(e) => {
                self.problems.push(format!("{name}: {e}"));
                None
            }
        }
    }

    /// A whole number in `min..=max`.
    pub fn number(&mut self, name: &str, default: u64, min: u64, max: u64) -> u64 {
        let n = match self.get(name) {
            None => return default,
            Some(v) => v.as_u64(),
        };
        match n {
            Some(n) if (min..=max).contains(&n) => n,
            _ => {
                self.problems.push(format!(
                    "{name}: must be a whole number from {min} to {max}"
                ));
                default
            }
        }
    }

    pub fn flag(&mut self, name: &str, default: bool) -> bool {
        match self.get(name) {
            None => default,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                self.problems.push(format!("{name}: must be true or false"));
                default
            }
        }
    }

    /// The events' payload schema (`schema`): an empty one when unset (events
    /// pass as they are, but a mapping after the node can't name fields).
    pub fn schema(&mut self, name: &str) -> SchemaDefinition {
        let Some(value) = self.get(name) else {
            return SchemaDefinition::default();
        };
        match rules::parse_json(&value.to_string()) {
            Ok(schema) => {
                let errors = rules::check_well_formed(&schema);
                if !errors.is_empty() {
                    self.problems.push(format!("{name}: {}", errors.join("; ")));
                }
                schema
            }
            Err(e) => {
                self.problems.push(format!("{name}: {e}"));
                SchemaDefinition::default()
            }
        }
    }

    /// A dot path into the events (checked against `schema` when it declares
    /// fields). Returns it as written, and its field's definition if known.
    pub fn path(
        &mut self,
        name: &str,
        schema: &SchemaDefinition,
    ) -> Option<(String, Option<FieldDefinition>)> {
        let text = self.text(name)?;
        match Path::parse(&text) {
            Err(e) => {
                self.problems.push(format!("{name}: {e}"));
                None
            }
            Ok(path) if schema.fields.is_empty() => Some((path.to_string(), None)),
            Ok(path) => match path.resolve(schema) {
                Ok(def) => Some((path.to_string(), Some(def.clone()))),
                Err(e) => {
                    self.problems
                        .push(format!("{name}: {e} (in the payload schema)"));
                    None
                }
            },
        }
    }

    /// A new field name for outputs: letters, digits, `_` or `-`.
    pub fn field_name(&mut self, name: &str, default: &str) -> String {
        let text = self.text(name).unwrap_or_else(|| default.to_string());
        if text.is_empty()
            || !text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            self.problems.push(format!(
                "{name}: a field name is letters, digits, _ or -, not {text:?}"
            ));
        }
        text
    }

    /// The problems so far, or `ok`.
    pub fn finish<T>(self, ok: T) -> Result<T, Vec<String>> {
        if self.problems.is_empty() {
            Ok(ok)
        } else {
            Err(self.problems)
        }
    }
}

/// What a preset's configurator produces: the accumulator's settings.
#[derive(Debug, Default)]
pub struct Generated {
    pub input: SchemaDefinition,
    pub output: SchemaDefinition,
    /// `key`: a dot path, `.` (the whole payload), or none (one group).
    pub key: Option<String>,
    pub init: Option<String>,
    pub step: String,
    pub finish: Option<String>,
    pub on_timer: Option<String>,
    /// `window` (`None`: no windows).
    pub window: Option<Value>,
    /// `window`'s `idle_ttl` when there's no other window (ms).
    pub idle_ttl: Option<i64>,
}

impl Generated {
    /// The configured fields' values, after checking the code compiles as the
    /// plugin will compile it (so a bug here is a problem on save, not a
    /// plugin that won't start). `preset` heads the generated code.
    pub fn values(self, preset: &str) -> Result<Map<String, Value>, Vec<String>> {
        let header = format!("-- generated by the {preset} preset from its settings\n");
        let mut problems = vec![];
        let mut values = Map::new();
        let mut code = |name: &str, code: Option<String>, params: &[&str]| {
            if let Some(code) = code {
                let params: Vec<String> = params.iter().map(|p| p.to_string()).collect();
                if let Err(e) = flwrs_types::lua::check_syntax(name, &code, &params) {
                    problems.push(format!("generated {name} doesn't compile: {e}"));
                }
                values.insert(name.into(), Value::String(format!("{header}{code}")));
            }
        };
        code("init", self.init, &INIT_PARAMS);
        code("step", Some(self.step), &STEP_PARAMS);
        code("finish", self.finish, &FINISH_PARAMS);
        code("on_timer", self.on_timer, &ON_TIMER_PARAMS);
        values.insert(
            "schemas".into(),
            json!({"in": schema_json(&self.input), "out": schema_json(&self.output)}),
        );
        if let Some(key) = self.key {
            values.insert("key".into(), Value::String(key));
        }
        let window = match (self.window, self.idle_ttl) {
            (Some(window), _) => Some(window),
            (None, Some(ttl)) => Some(json!({"type": "none", "idle_ttl": format!("{ttl}ms")})),
            (None, None) => None,
        };
        if let Some(window) = window {
            values.insert("window".into(), window);
        }
        if problems.is_empty() {
            Ok(values)
        } else {
            Err(problems)
        }
    }
}

/// A payload schema as JSON (proto3 JSON, as settings hold it).
pub fn schema_json(schema: &SchemaDefinition) -> Value {
    serde_json::to_value(schema).expect("a schema serializes")
}

/// `s` as a Lua string literal.
pub fn lua_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\{}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Lua that reads the dot path `path` from `root` (`nil` where a level is
/// missing): `root["a"]` then `[1]`-based indexes for `[n]`.
pub fn lua_get(root: &str, path: &str) -> Result<String, String> {
    let parsed = Path::parse(path)?;
    let mut expr = root.to_string();
    let mut guards = vec![];
    for segment in &parsed.0 {
        guards.push(expr.clone());
        expr = match segment {
            flwrs_types::path::Segment::Key(k) => format!("{expr}[{}]", lua_string(k)),
            flwrs_types::path::Segment::Index(i) => format!("{expr}[{}]", i + 1),
        };
    }
    if guards.len() <= 1 {
        return Ok(expr);
    }
    // a and a["b"] and a["b"]["c"]: nil when a level is missing
    let mut parts: Vec<String> = guards.into_iter().skip(1).collect();
    parts.push(expr);
    Ok(format!("({})", parts.join(" and ")))
}

/// The accumulator the plugin would run from a configurator's `values`, on
/// a state store in memory: for the presets' tests.
pub fn engine_for(values: &Map<String, Value>) -> Result<crate::engine::Accumulator, String> {
    use crate::engine::{Accumulator, Code, Grouping, LateClose};
    use flwrs_script_transform::store::{StateSettings, Store};
    let schema = |side: &str| {
        rules::parse_json(&values["schemas"][side].to_string()).map_err(|e| e.to_string())
    };
    let text = |name: &str| values.get(name).and_then(Value::as_str);
    let key = match text("key") {
        None => Grouping::All,
        Some(".") => Grouping::Payload,
        Some(k) => Grouping::Field(Path::parse(k)?),
    };
    let window = crate::window::Window::parse(values.get("window")).map_err(|e| e.join("; "))?;
    Accumulator::new(
        Code {
            init: text("init"),
            step: text("step").ok_or("no step")?,
            finish: text("finish"),
            on_timer: text("on_timer"),
        },
        key,
        window,
        schema("out")?,
        LateClose::Run,
        Default::default(),
        Store::memory(StateSettings::default())?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lua_literals_and_paths() {
        assert_eq!(lua_string("a\"b\\c\nd\u{1}"), r#""a\"b\\c\nd\1""#);
        assert_eq!(lua_get("payload", "a").unwrap(), r#"payload["a"]"#);
        assert_eq!(
            lua_get("payload", "a.b[2]").unwrap(),
            r#"(payload["a"] and payload["a"]["b"] and payload["a"]["b"][3])"#
        );
        assert!(lua_get("payload", "a..b").is_err());
    }

    #[test]
    fn forms_report_every_problem() {
        let args =
            json!({"d": "5x", "n": 0, "c": "maybe", "f": "a b", "s": {"fields": [{"key": "x"}]}});
        let mut form = Form::new(&args);
        assert_eq!(form.duration("d", None), None);
        assert_eq!(form.duration("missing", Some("2s")), Some(2_000));
        assert_eq!(form.number("n", 5, 1, 10), 5);
        assert_eq!(form.choice("c", &["a", "b"]), "a");
        form.field_name("f", "x");
        let schema = form.schema("s");
        assert_eq!(form.path("missing", &schema), None);
        let problems = form.finish(()).unwrap_err();
        assert_eq!(problems.len(), 5, "{problems:?}");
    }

    #[test]
    fn paths_are_checked_against_a_schema() {
        let schema = rules::parse_json(
            r#"{"fields": [{"key": "a", "type": "OBJECT", "object_fields": [{"key": "b", "type": "I64"}]}]}"#,
        )
        .unwrap();
        let args = json!({"ok": "a.b", "bad": "a.c"});
        let mut form = Form::new(&args);
        let (path, def) = form.path("ok", &schema).unwrap();
        assert_eq!(path, "a.b");
        assert_eq!(def.unwrap().key, "b");
        assert!(form.path("bad", &schema).is_none());
        assert_eq!(form.finish(()).unwrap_err().len(), 1);
        // without a schema, only the syntax
        let mut form = Form::new(&args);
        assert!(form.path("bad", &SchemaDefinition::default()).is_some());
    }

    #[test]
    fn generated_code_is_checked() {
        let bad = Generated {
            step: "return (".into(),
            ..Default::default()
        };
        assert!(bad.values("test").unwrap_err()[0].contains("generated step"));
        let ok = Generated {
            step: "return state".into(),
            key: Some(".".into()),
            idle_ttl: Some(5_000),
            ..Default::default()
        };
        let values = ok.values("test").unwrap();
        assert!(
            values["step"]
                .as_str()
                .unwrap()
                .starts_with("-- generated by the test preset")
        );
        assert_eq!(
            values["window"],
            json!({"type": "none", "idle_ttl": "5000ms"})
        );
        assert_eq!(values["key"], ".");
        assert!(values.get("init").is_none());
    }
}

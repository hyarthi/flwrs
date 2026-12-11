//! Inject: events sent into a running scene as if a node had emitted them,
//! then mapped and routed down that node's out-edges like its own events.
//!
//! This module holds what doesn't depend on a running scene: a node's saved
//! presets (`config.inject`) and their checks, repeat schedules, and how an
//! inject's payload is made (set values, or a Lua script run at send time).
//! The director sends the events (`director/running.rs`); the scene API asks
//! for them (`scene/api_inject.rs`).

use croner::Cron;
use flwrs_plugin::schema::payload::{
    FieldDefinition, PluginPayload, SchemaDefinition, field_type::Enum as FieldType,
};
use flwrs_types::value::{self, Value as V};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::time::Duration;

/// Presets per node.
pub(crate) const MAX_PRESETS: usize = 32;
/// A preset name's length, in characters.
pub(crate) const MAX_NAME_LEN: usize = 64;
/// Shortest repeat interval.
pub(crate) const MIN_EVERY_MS: u64 = 100;
/// A script's size.
pub(crate) const MAX_LUA_BYTES: usize = 64 * 1024;
/// Set values' size, as JSON text.
pub(crate) const MAX_PAYLOAD_BYTES: usize = 1024 * 1024;
/// The parameters of an inject script: `function(ctx)`.
#[cfg_attr(
    not(feature = "mapping-lua"),
    allow(dead_code, reason = "only scripts read it")
)]
pub(crate) const LUA_PARAMS: &[&str] = &["ctx"];

/// A saved inject: what it sends, and optionally a schedule to send it on.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Preset {
    /// Unique within the node.
    pub name: String,
    /// Set values: the payload as JSON, shaped by the node's out schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
    /// Or a Lua script, the body of `function(ctx)`, returning the payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lua: Option<String>,
    /// Sent on a schedule while the scene runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<Repeat>,
}

/// When a preset repeats: every so many milliseconds, or on a cron pattern.
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Repeat {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_ms: Option<u64>,
    /// 5 fields, or 6 with seconds first; `@hourly` and the other nicknames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    /// The cron pattern's time zone (IANA name); default: the server's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// Off: the schedule is kept, nothing is sent.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

/// How an inject's payload is made.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Make {
    /// Set values (JSON).
    Values(Value),
    /// A Lua script, run at send time.
    Lua(String),
}

impl Preset {
    /// What it sends (`None` only for a preset that fails its checks).
    pub(crate) fn make(&self) -> Option<Make> {
        match (&self.payload, &self.lua) {
            (Some(p), None) => Some(Make::Values(p.clone())),
            (None, Some(l)) => Some(Make::Lua(l.clone())),
            _ => None,
        }
    }

    /// Its schedule, if it repeats now.
    pub(crate) fn schedule(&self) -> Option<Schedule> {
        self.repeat
            .as_ref()
            .filter(|r| r.enabled)
            .and_then(|r| r.schedule().ok())
    }
}

/// Checks a node's presets (whatever its plugin); every problem, with its
/// place (`config.inject[0].lua: …`).
pub(crate) fn validate(presets: &[Preset]) -> Vec<String> {
    let mut errors = vec![];
    if presets.len() > MAX_PRESETS {
        errors.push(format!(
            "config.inject: at most {MAX_PRESETS} presets per node"
        ));
    }
    let mut names = HashSet::new();
    for (i, preset) in presets.iter().enumerate() {
        let at = format!("config.inject[{i}]");
        let name = preset.name.trim();
        if name.is_empty() || name.chars().count() > MAX_NAME_LEN || name != preset.name {
            errors.push(format!(
                "{at}.name must be 1 to {MAX_NAME_LEN} characters, without spaces around it"
            ));
        } else if !names.insert(name) {
            errors.push(format!("{at}.name {name:?} is used by another preset"));
        }
        errors.extend(check_make(
            &at,
            preset.payload.as_ref(),
            preset.lua.as_deref(),
        ));
        if let Some(repeat) = &preset.repeat
            && let Err(e) = repeat.schedule()
        {
            errors.push(format!("{at}.repeat: {e}"));
        }
    }
    errors
}

/// Checks what an inject sends: exactly one of set values (an object) or a
/// script (its syntax, in builds with Lua).
pub(crate) fn check_make(at: &str, payload: Option<&Value>, lua: Option<&str>) -> Vec<String> {
    let mut errors = vec![];
    match (payload, lua) {
        (Some(_), Some(_)) | (None, None) => {
            errors.push(format!(
                "{at}: give either payload (set values) or lua (a script)"
            ));
        }
        (Some(payload), None) => {
            if !payload.is_object() {
                errors.push(format!("{at}.payload must be a JSON object"));
            } else if payload.to_string().len() > MAX_PAYLOAD_BYTES {
                errors.push(format!(
                    "{at}.payload is larger than {MAX_PAYLOAD_BYTES} bytes"
                ));
            }
        }
        (None, Some(code)) => {
            if code.len() > MAX_LUA_BYTES {
                errors.push(format!("{at}.lua is larger than {MAX_LUA_BYTES} bytes"));
            } else if let Err(e) = check_lua(code) {
                errors.push(format!("{at}.lua: {e}"));
            }
        }
    }
    errors
}

#[cfg(feature = "mapping-lua")]
fn check_lua(code: &str) -> Result<(), String> {
    let params: Vec<String> = LUA_PARAMS.iter().map(|p| p.to_string()).collect();
    flwrs_types::lua::check_syntax("inject", code, &params)
}

/// Without Lua, a script isn't checked here; [`lua_problems`] says it
/// can't run (saves refuse it, `check` lists it; imports go through, as for
/// mappings).
#[cfg(not(feature = "mapping-lua"))]
fn check_lua(_code: &str) -> Result<(), String> {
    Ok(())
}

#[cfg_attr(feature = "mapping-lua", allow(dead_code))]
const NO_LUA: &str = "this server is built without Lua support (feature mapping-lua)";

/// The presets' scripts this server can't run (none in builds with Lua).
pub(crate) fn lua_problems(presets: &[Preset]) -> Vec<String> {
    if cfg!(feature = "mapping-lua") {
        return vec![];
    }
    presets
        .iter()
        .enumerate()
        .filter(|(_, p)| p.lua.is_some())
        .map(|(i, _)| format!("config.inject[{i}].lua: {NO_LUA}"))
        .collect()
}

impl Repeat {
    /// The schedule it describes, checked.
    pub(crate) fn schedule(&self) -> Result<Schedule, String> {
        match (self.every_ms, &self.cron) {
            (Some(ms), None) => {
                if self.timezone.is_some() {
                    return Err("timezone only applies to a cron pattern".into());
                }
                if ms < MIN_EVERY_MS {
                    return Err(format!("every_ms must be at least {MIN_EVERY_MS}"));
                }
                Ok(Schedule::Every(Duration::from_millis(ms)))
            }
            (None, Some(pattern)) => {
                let cron = croner::parser::CronParser::builder()
                    .seconds(croner::parser::Seconds::Optional)
                    .build()
                    .parse(pattern)
                    .map_err(|e| format!("cron {pattern:?}: {e}"))?;
                let tz = match &self.timezone {
                    Some(name) => TimeZone::get(name)
                        .map_err(|_| format!("timezone {name:?} isn't a known time zone"))?,
                    None => TimeZone::system(),
                };
                Ok(Schedule::Cron(Box::new(cron), tz))
            }
            _ => Err("give either every_ms or cron".into()),
        }
    }
}

/// When a repeating preset is sent.
#[derive(Debug, Clone)]
pub(crate) enum Schedule {
    /// Every so often, from when the node's repeats start.
    Every(Duration),
    /// The pattern's matches, in the zone's wall clock.
    Cron(Box<Cron>, TimeZone),
}

impl Schedule {
    /// How long from `now` until the next send. `None`: never again (a cron
    /// pattern can end, e.g. with a year).
    pub(crate) fn wait(&self, now: Timestamp) -> Option<Duration> {
        match self {
            Schedule::Every(period) => Some(*period),
            Schedule::Cron(cron, tz) => {
                let next = cron
                    .find_next_occurrence(&now.to_zoned(tz.clone()), false)
                    .ok()?
                    .timestamp();
                let nanos = next.as_nanosecond() - now.as_nanosecond();
                Some(Duration::from_nanos(u64::try_from(nanos.max(0)).ok()?))
            }
        }
    }
}

/// What a script sees as `ctx`.
#[derive(Debug, Clone)]
#[cfg_attr(
    not(feature = "mapping-lua"),
    allow(dead_code, reason = "only scripts read it")
)]
pub(crate) struct Ctx<'a> {
    pub scene_id: &'a str,
    pub node_id: &'a str,
    /// The preset sent, if it's one.
    pub preset: Option<&'a str>,
    /// Sends of this preset (or of one-off injects) before this one, since
    /// the node started.
    pub count: u64,
    /// Now, in Unix milliseconds.
    pub time_ms: i64,
}

/// Makes an inject's payload, shaped to the node's out schema (if known).
/// Returns it, and its JSON (what the API answers with). A script runs
/// within the mapping sandbox's default limits; call it off the async
/// threads (it may take up to the time limit).
pub(crate) fn build(
    make: &Make,
    ctx: &Ctx,
    schema: Option<&SchemaDefinition>,
) -> Result<(PluginPayload, Value), String> {
    let value = match make {
        Make::Values(json) => {
            if !json.is_object() {
                return Err("payload must be a JSON object".into());
            }
            let root = schema.map(|s| FieldDefinition {
                r#type: FieldType::Object as i32,
                object_fields: s.fields.clone(),
                ..Default::default()
            });
            value::from_json(json, root.as_ref())?
        }
        Make::Lua(code) => run_lua(code, ctx, schema)?,
    };
    let value = match schema {
        Some(schema) => value::coerce_payload(value, schema)?,
        None => value,
    };
    let json = flwrs_types::json::to_json(&value)?;
    Ok((value.into_payload()?, json))
}

#[cfg(feature = "mapping-lua")]
fn run_lua(code: &str, ctx: &Ctx, schema: Option<&SchemaDefinition>) -> Result<V, String> {
    use flwrs_types::lua::{Arg, Limits, Runtime, mlua, payload_from_lua};
    let runtime = Runtime::new(Limits::default())?;
    let chunk = runtime.chunk_with("inject", code, LUA_PARAMS)?;
    let ctx = V::Object(vec![
        ("scene_id".into(), V::String(ctx.scene_id.into())),
        ("node_id".into(), V::String(ctx.node_id.into())),
        (
            "preset".into(),
            ctx.preset.map_or(V::Null, |p| V::String(p.into())),
        ),
        ("count".into(), V::U64(ctx.count)),
        ("time".into(), V::I64(ctx.time_ms)),
    ]);
    let result = runtime
        .call_with(&chunk, vec![Arg::ReadOnly(&ctx)])?
        .into_iter()
        .next()
        .unwrap_or(mlua::Value::Nil);
    if result.is_nil() {
        return Err("the script returned nil: nothing to send".into());
    }
    payload_from_lua(result, schema)
}

#[cfg(not(feature = "mapping-lua"))]
fn run_lua(_code: &str, _ctx: &Ctx, _schema: Option<&SchemaDefinition>) -> Result<V, String> {
    Err(NO_LUA.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flwrs_plugin::schema::rules::parse_json;
    use serde_json::json;

    fn presets(json: Value) -> Vec<Preset> {
        serde_json::from_value(json).unwrap()
    }

    fn schema() -> SchemaDefinition {
        parse_json(
            r#"{"fields": [
                {"key": "label", "type": "STRING"},
                {"key": "n", "type": "U64"},
                {"key": "at", "type": "DATETIME"}
            ]}"#,
        )
        .unwrap()
    }

    fn ctx() -> Ctx<'static> {
        Ctx {
            scene_id: "s",
            node_id: "n1",
            preset: Some("p"),
            count: 4,
            time_ms: 1_700_000_000_000,
        }
    }

    #[test]
    fn presets_are_checked() {
        let ok = presets(json!([
            {"name": "hot", "payload": {"label": "x"}},
            {"name": "every", "payload": {}, "repeat": {"every_ms": 500}},
            {"name": "nightly", "payload": {}, "repeat": {"cron": "0 3 * * *", "timezone": "Europe/Berlin", "enabled": false}},
        ]));
        assert_eq!(validate(&ok), Vec::<String>::new());

        let bad = presets(json!([
            {"name": "a", "payload": {}, "lua": "return {}"},
            {"name": "a", "payload": 3},
            {"name": " b", "payload": {}},
            {"name": "c", "payload": {}, "repeat": {"every_ms": 5}},
            {"name": "d", "payload": {}, "repeat": {"every_ms": 500, "cron": "* * * * *"}},
            {"name": "e", "payload": {}, "repeat": {"cron": "nope"}},
            {"name": "f", "payload": {}, "repeat": {"cron": "* * * * *", "timezone": "Mars/Base"}},
            {"name": "g", "payload": {}, "repeat": {"every_ms": 500, "timezone": "UTC"}},
            {"name": "h"},
        ]));
        let errors = validate(&bad);
        let has = |s: &str| errors.iter().any(|e| e.contains(s));
        assert!(has("config.inject[0]: give either payload"), "{errors:?}");
        assert!(has("config.inject[1].name \"a\" is used"), "{errors:?}");
        assert!(
            has("config.inject[1].payload must be a JSON object"),
            "{errors:?}"
        );
        assert!(has("config.inject[2].name must be"), "{errors:?}");
        assert!(
            has("config.inject[3].repeat: every_ms must be at least"),
            "{errors:?}"
        );
        assert!(
            has("config.inject[4].repeat: give either every_ms or cron"),
            "{errors:?}"
        );
        assert!(has("config.inject[5].repeat: cron \"nope\""), "{errors:?}");
        assert!(
            has("config.inject[6].repeat: timezone \"Mars/Base\""),
            "{errors:?}"
        );
        assert!(
            has("config.inject[7].repeat: timezone only applies"),
            "{errors:?}"
        );
        assert!(has("config.inject[8]: give either payload"), "{errors:?}");

        let many: Vec<Preset> = (0..=MAX_PRESETS)
            .map(|i| Preset {
                name: format!("p{i}"),
                payload: Some(json!({})),
                lua: None,
                repeat: None,
            })
            .collect();
        assert!(validate(&many)[0].contains("at most"));
    }

    #[test]
    fn unknown_keys_are_refused() {
        assert!(
            serde_json::from_value::<Vec<Preset>>(json!([{"name": "a", "payload": {}, "x": 1}]))
                .is_err()
        );
        assert!(serde_json::from_value::<Repeat>(json!({"every": "1s"})).is_err());
    }

    #[test]
    fn set_values_are_shaped_by_the_schema() {
        let make = Make::Values(json!({"label": "hi", "n": 7, "at": "2026-01-02T03:04:05Z"}));
        let (payload, json) = build(&make, &ctx(), Some(&schema())).unwrap();
        assert_eq!(payload.fields.len(), 3);
        assert_eq!(json["label"], "hi");
        assert_eq!(json["n"], 7);
        assert_eq!(json["at"], "2026-01-02T03:04:05Z");

        // A field the schema doesn't have, a value of the wrong type.
        assert!(build(&Make::Values(json!({"nope": 1})), &ctx(), Some(&schema())).is_err());
        assert!(
            build(
                &Make::Values(json!({"n": "seven"})),
                &ctx(),
                Some(&schema())
            )
            .is_err()
        );
        assert!(build(&Make::Values(json!([1])), &ctx(), None).is_err());
        // Without a schema, inferred.
        let (_, json) = build(&Make::Values(json!({"x": 1.5})), &ctx(), None).unwrap();
        assert_eq!(json["x"], 1.5);
    }

    #[test]
    fn schedules() {
        let now = Timestamp::from_second(1_700_000_000).unwrap(); // 2023-11-14T22:13:20Z
        let every = Repeat {
            every_ms: Some(250),
            cron: None,
            timezone: None,
            enabled: true,
        };
        assert_eq!(
            every.schedule().unwrap().wait(now),
            Some(Duration::from_millis(250))
        );
        let cron = Repeat {
            every_ms: None,
            cron: Some("30 22 * * *".into()),
            timezone: Some("UTC".into()),
            enabled: true,
        };
        assert_eq!(
            cron.schedule().unwrap().wait(now),
            Some(Duration::from_secs(16 * 60 + 40))
        );
        // Off: kept, not scheduled.
        let preset = Preset {
            name: "p".into(),
            payload: Some(json!({})),
            lua: None,
            repeat: Some(Repeat {
                enabled: false,
                ..cron
            }),
        };
        assert!(preset.schedule().is_none());
        assert_eq!(
            serde_json::to_value(&preset).unwrap()["repeat"]["enabled"],
            false
        );
    }

    #[cfg(feature = "mapping-lua")]
    #[test]
    fn scripts_make_payloads() {
        let make = Make::Lua(
            "return { label = ctx.preset .. '#' .. ctx.count, n = ctx.count + 1, at = ctx.time }"
                .into(),
        );
        let (payload, json) = build(&make, &ctx(), Some(&schema())).unwrap();
        assert_eq!(payload.fields.len(), 3);
        assert_eq!(json["label"], "p#4");
        assert_eq!(json["n"], 5);
        assert_eq!(json["at"], "2023-11-14T22:13:20Z");

        let nil = build(&Make::Lua("return nil".into()), &ctx(), None).unwrap_err();
        assert!(nil.contains("returned nil"), "{nil}");
        let err = build(&Make::Lua("error('boom')".into()), &ctx(), None).unwrap_err();
        assert!(err.contains("boom"), "{err}");
        // ctx is read-only.
        assert!(build(&Make::Lua("ctx.count = 1 return {}".into()), &ctx(), None).is_err());
        // Syntax, as saves check it.
        let errors = check_make("x", None, Some("return {"));
        assert!(errors[0].starts_with("x.lua:"), "{errors:?}");
    }

    #[cfg(not(feature = "mapping-lua"))]
    #[test]
    fn scripts_need_lua() {
        let lua = presets(json!([{"name": "a", "lua": "return {}"}]));
        assert!(validate(&lua).is_empty());
        assert!(lua_problems(&lua)[0].contains("without Lua"));
        assert!(build(&Make::Lua("return {}".into()), &ctx(), None).is_err());
    }
}

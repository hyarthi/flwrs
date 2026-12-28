//! Edge mappings (`scene_edges.mapping`): the JSON shape and its validation
//! (here), the typed value model ([`value`]), dot paths ([`path`]) and
//! compiling and applying a mapping ([`compile`]): dot-notation rules always,
//! and Lua (`lua` rules, `script`, `filter`) with the `mapping-lua` feature
//! ([`lua`], on by default). The value model, paths and sandbox are
//! `flwrs-types`'s.

pub(crate) mod compile;
pub(crate) mod template;
pub(crate) mod when;
// The value tree, paths and the Lua sandbox live in `flwrs-types` (shared
// with plugins that run user code).
#[cfg(feature = "mapping-lua")]
pub(crate) use flwrs_types::lua;
#[cfg(all(test, feature = "mapping-lua"))]
mod lua_tests;
pub(crate) use flwrs_types::{path, value};

pub(crate) use compile::{Mapping, Schemas, blob_pass, compile};

use flwrs_types::digest::{Algorithm, TextEncoding};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const MAX_RULES: usize = 1_000;
pub(crate) const MAX_LUA_BYTES: usize = 64 * 1024;
pub(crate) const MAX_TEMPLATE_BYTES: usize = 64 * 1024;

#[derive(Deserialize, Serialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MappingMode {
    /// Start from the input payload and apply the rules.
    #[default]
    Merge,
    /// Start empty: only the rules' targets are sent.
    Replace,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct LuaChunk {
    pub lua: String,
}

/// A data format a copy rule can decode from or encode to. JSON and the text
/// encodings of bytes (`base64`, `base64url`, `hex`) are always there; the
/// others come with the `mapping-formats` feature, each with its default
/// options (CSV: a header row, `,`; XML: attributes `@name`, text `#text`,
/// namespaces dropped, root `root` when encoding).
#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Codec {
    Json,
    Yaml,
    Msgpack,
    Csv,
    Xml,
    /// Bytes as base64 text (decoded with or without padding).
    Base64,
    /// Bytes as URL-safe base64 text, written without padding.
    Base64url,
    /// Bytes as lowercase hex text (decoded in either case).
    Hex,
}

impl Codec {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Codec::Json => "json",
            Codec::Yaml => "yaml",
            Codec::Msgpack => "msgpack",
            Codec::Csv => "csv",
            Codec::Xml => "xml",
            Codec::Base64 => "base64",
            Codec::Base64url => "base64url",
            Codec::Hex => "hex",
        }
    }

    /// The text encodings of bytes, which aren't data formats.
    pub(crate) fn text_encoding(self) -> Option<TextEncoding> {
        match self {
            Codec::Base64 => Some(TextEncoding::Base64),
            Codec::Base64url => Some(TextEncoding::Base64url),
            Codec::Hex => Some(TextEncoding::Hex),
            _ => None,
        }
    }

    /// Binary (MessagePack): decoded from BYTES, encoded into BYTES only.
    pub(crate) fn is_binary(self) -> bool {
        matches!(self, Codec::Msgpack)
    }

    /// The format with its options, or why this server can't use it.
    pub(crate) fn format(self) -> Result<flwrs_types::codec::Format, String> {
        use flwrs_types::codec::Format;
        match self {
            Codec::Json => Ok(Format::Json),
            Codec::Base64 | Codec::Base64url | Codec::Hex => {
                Err(format!("{} isn't a data format", self.name()))
            }
            #[cfg(feature = "mapping-formats")]
            Codec::Yaml => Ok(Format::Yaml),
            #[cfg(feature = "mapping-formats")]
            Codec::Msgpack => Ok(Format::Msgpack),
            #[cfg(feature = "mapping-formats")]
            Codec::Csv => Ok(Format::Csv(Default::default())),
            #[cfg(feature = "mapping-formats")]
            Codec::Xml => Ok(Format::Xml(Default::default())),
            #[cfg(not(feature = "mapping-formats"))]
            other => Err(format!(
                "mapping uses {}, but this server was built without data format support (the mapping-formats feature)",
                other.name()
            )),
        }
    }
}

/// The whole payload, as a rule's target (decode) or source (encode).
pub(crate) const ROOT: &str = ".";

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rule {
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lua: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete: Option<bool>,
    /// A template (Jinja syntax) rendered into a STRING or BYTES target; its
    /// variables are the input's fields, `payload` and `meta`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// With `source`: the source (BYTES or STRING) is text in this format,
    /// decoded into a value shaped by the target. Target `"."` replaces the
    /// whole output (needs `mode: replace`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode: Option<Codec>,
    /// With `source`: the source value is encoded as text in this format,
    /// into a BYTES or STRING target. Source `"."` is the whole input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encode: Option<Codec>,
    /// With `source`: a digest of the source (BYTES as they are, STRING as
    /// UTF-8, anything else as its JSON text; source `"."` is the whole
    /// input), written by the target's type: STRING as hex, BYTES as the
    /// digest, an integer for a checksum. With `encode` (`base64`,
    /// `base64url` or `hex`): as that text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<Algorithm>,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct MappingSpec {
    /// A condition on the input: the event goes along the edge only when it
    /// holds (no Lua needed; checked before `filter`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<Condition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<MappingMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<LuaChunk>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<Vec<Rule>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<LuaChunk>,
    /// Limits for this mapping's Lua code (defaults: 1 000 000 instructions,
    /// 50 ms, 16 MiB per call / state).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lua: Option<LuaLimits>,
}

/// A condition: exactly one of `all`, `any`, `not`, or a comparison
/// (`field` + `op`, and `value` for the operators that take one).
#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Condition {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub all: Option<Vec<Condition>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub any: Option<Vec<Condition>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not: Option<Box<Condition>>,
    /// A dot path into the input payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op: Option<Op>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

/// A comparison's operator.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Op {
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
    /// One of `value` (an array).
    In,
    NotIn,
    /// A string containing `value`, or an array with an element equal to it.
    Contains,
    StartsWith,
    EndsWith,
    /// A string matching the regular expression `value`.
    Matches,
    /// Set and not null.
    Exists,
    /// Not set, or null.
    Missing,
}

impl Op {
    /// Whether it takes a `value`.
    pub(crate) fn takes_value(self) -> bool {
        !matches!(self, Op::Exists | Op::Missing)
    }

    pub(crate) fn ordered(self) -> bool {
        matches!(self, Op::Gt | Op::Gte | Op::Lt | Op::Lte)
    }
}

/// Conditions in one `when`, all levels counted.
pub(crate) const MAX_CONDITIONS: usize = 1_000;
/// How deep `all` / `any` / `not` nest.
pub(crate) const MAX_CONDITION_DEPTH: usize = 32;
pub(crate) const MAX_PATTERN_BYTES: usize = 4 * 1024;

impl Condition {
    fn validate(&self, label: &str, depth: usize, count: &mut usize, errors: &mut Vec<String>) {
        *count += 1;
        if depth > MAX_CONDITION_DEPTH {
            errors.push(format!(
                "{label}: nested more than {MAX_CONDITION_DEPTH} levels"
            ));
            return;
        }
        let kinds = [
            self.all.is_some(),
            self.any.is_some(),
            self.not.is_some(),
            self.field.is_some() || self.op.is_some() || self.value.is_some(),
        ]
        .iter()
        .filter(|k| **k)
        .count();
        if kinds != 1 {
            errors.push(format!(
                "{label}: needs exactly one of all, any, not, or a comparison (field, op, value)"
            ));
            return;
        }
        for (name, list) in [("all", &self.all), ("any", &self.any)] {
            if let Some(list) = list {
                if list.is_empty() {
                    errors.push(format!("{label}.{name} is empty"));
                }
                for (i, c) in list.iter().enumerate() {
                    c.validate(&format!("{label}.{name}[{i}]"), depth + 1, count, errors);
                }
            }
        }
        if let Some(c) = &self.not {
            c.validate(&format!("{label}.not"), depth + 1, count, errors);
        }
        if self.all.is_some() || self.any.is_some() || self.not.is_some() {
            return;
        }
        match self.field.as_deref() {
            None => errors.push(format!("{label}: a comparison needs a field")),
            Some(f) if f.trim().is_empty() => errors.push(format!("{label}.field is empty")),
            Some(f) => {
                if let Err(e) = path::Path::parse(f) {
                    errors.push(format!("{label}.field: {e}"));
                }
            }
        }
        let Some(op) = self.op else {
            errors.push(format!("{label}: a comparison needs an op"));
            return;
        };
        match (&self.value, op.takes_value()) {
            (None | Some(Value::Null), true) => errors.push(format!(
                "{label}: {} needs a value (for null, use op missing)",
                op_name(op)
            )),
            (Some(_), false) => errors.push(format!("{label}: {} takes no value", op_name(op))),
            _ => {}
        }
        match (op, &self.value) {
            (Op::In | Op::NotIn, Some(v)) if !v.is_array() => {
                errors.push(format!("{label}.value: {} needs an array", op_name(op)))
            }
            (Op::StartsWith | Op::EndsWith | Op::Matches, Some(v)) if !v.is_string() => {
                errors.push(format!("{label}.value: {} needs a string", op_name(op)))
            }
            (Op::Matches, Some(Value::String(p))) => {
                if p.len() > MAX_PATTERN_BYTES {
                    errors.push(format!(
                        "{label}.value: longer than {MAX_PATTERN_BYTES} bytes"
                    ));
                } else if let Err(e) = when::pattern(p) {
                    errors.push(format!("{label}.value: {e}"));
                }
            }
            _ => {}
        }
    }
}

/// An operator's name as written in a mapping.
pub(crate) fn op_name(op: Op) -> String {
    serde_json::to_value(op)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

#[derive(Deserialize, Serialize, Clone, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct LuaLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_instructions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_memory_bytes: Option<u64>,
}

pub(crate) const MAX_LUA_INSTRUCTIONS: u64 = 1_000_000_000;
pub(crate) const MAX_LUA_TIMEOUT_MS: u64 = 10_000;
pub(crate) const MIN_LUA_MEMORY_BYTES: u64 = 256 * 1024;
pub(crate) const MAX_LUA_MEMORY_BYTES: u64 = 1024 * 1024 * 1024;

impl MappingSpec {
    /// Parses and checks a mapping. `null` means pass-through (`Ok(None)`).
    pub(crate) fn parse(value: &Value) -> Result<Option<Self>, Vec<String>> {
        if value.is_null() {
            return Ok(None);
        }
        if !value.is_object() {
            return Err(vec!["mapping must be a JSON object or null".into()]);
        }
        let spec: Self =
            serde_json::from_value(value.clone()).map_err(|e| vec![format!("mapping: {e}")])?;
        let errors = spec.validate();
        if errors.is_empty() {
            Ok(Some(spec))
        } else {
            Err(errors)
        }
    }

    /// The server build features it needs (`flwrs-app`'s cargo features, as
    /// instances advertise them): `mapping-lua`, `mapping-template`,
    /// `mapping-formats` (YAML, MessagePack, CSV, XML rules).
    pub(crate) fn features(&self) -> Vec<&'static str> {
        let mut out = vec![];
        let rules = || self.rules.iter().flatten();
        if self.uses_lua() {
            out.push("mapping-lua");
        }
        if rules().any(|r| r.template.is_some()) {
            out.push("mapping-template");
        }
        let format = |c: &Option<Codec>| {
            matches!(
                c,
                Some(Codec::Yaml | Codec::Msgpack | Codec::Csv | Codec::Xml)
            )
        };
        if rules().any(|r| format(&r.decode) || format(&r.encode)) {
            out.push("mapping-formats");
        }
        out
    }

    /// Whether any part of the mapping is Lua (filter, script or a rule).
    pub(crate) fn uses_lua(&self) -> bool {
        self.filter.is_some()
            || self.script.is_some()
            || self.rules.iter().flatten().any(|r| r.lua.is_some())
    }

    fn validate(&self) -> Vec<String> {
        let mut errors = vec![];
        if let Some(when) = &self.when {
            let mut count = 0;
            when.validate("mapping.when", 0, &mut count, &mut errors);
            if count > MAX_CONDITIONS {
                errors.push(format!(
                    "mapping.when has more than {MAX_CONDITIONS} conditions"
                ));
            }
        }
        let mut lua = |label: &str, code: &str| {
            if code.trim().is_empty() {
                errors.push(format!("{label}.lua is empty"));
            } else if code.len() > MAX_LUA_BYTES {
                errors.push(format!("{label}.lua is longer than {MAX_LUA_BYTES} bytes"));
            }
        };
        if let Some(filter) = &self.filter {
            lua("mapping.filter", &filter.lua);
        }
        if let Some(script) = &self.script {
            lua("mapping.script", &script.lua);
        }
        if let Some(limits) = &self.lua {
            let mut range = |name: &str, value: Option<u64>, min: u64, max: u64| {
                if let Some(v) = value
                    && !(min..=max).contains(&v)
                {
                    errors.push(format!(
                        "mapping.lua.{name} must be between {min} and {max}"
                    ));
                }
            };
            range(
                "max_instructions",
                limits.max_instructions,
                1,
                MAX_LUA_INSTRUCTIONS,
            );
            range("timeout_ms", limits.timeout_ms, 1, MAX_LUA_TIMEOUT_MS);
            range(
                "max_memory_bytes",
                limits.max_memory_bytes,
                MIN_LUA_MEMORY_BYTES,
                MAX_LUA_MEMORY_BYTES,
            );
        }
        match (&self.rules, &self.script) {
            (Some(_), Some(_)) => {
                errors.push("mapping: use either rules or script, not both".into())
            }
            (None, Some(_)) if self.mode.is_some() => errors.push(
                "mapping.mode doesn't apply to a script (the script returns the whole output)"
                    .into(),
            ),
            _ => {}
        }
        if let Some(rules) = &self.rules {
            if rules.len() > MAX_RULES {
                errors.push(format!("mapping.rules has more than {MAX_RULES} rules"));
            }
            for (i, rule) in rules.iter().enumerate() {
                let label = format!("mapping.rules[{i}]");
                let root_target = rule.target == ROOT;
                let root_source = rule.source.as_deref() == Some(ROOT);
                if rule.target.trim().is_empty() {
                    errors.push(format!("{label}.target is empty"));
                } else if root_target {
                    if rule.decode.is_none() {
                        errors.push(format!(
                            "{label}.target \".\" (the whole output) is only for a decode rule"
                        ));
                    } else if self.mode != Some(MappingMode::Replace) {
                        errors.push(format!(
                            "{label}.target \".\" replaces the whole output: it needs \"mode\": \"replace\""
                        ));
                    }
                } else if let Err(e) = path::Path::parse(&rule.target) {
                    errors.push(format!("{label}.target: {e}"));
                }
                if root_source && rule.encode.is_none() && rule.hash.is_none() {
                    errors.push(format!(
                        "{label}.source \".\" (the whole input) is only for an encode or hash rule"
                    ));
                } else if let Some(source) = &rule.source
                    && !root_source
                    && !source.trim().is_empty()
                    && let Err(e) = path::Path::parse(source)
                {
                    errors.push(format!("{label}.source: {e}"));
                }
                if (rule.decode.is_some() || rule.encode.is_some() || rule.hash.is_some())
                    && rule.source.is_none()
                {
                    errors.push(format!("{label}: decode, encode and hash go with a source"));
                }
                if rule.hash.is_some() {
                    if rule.decode.is_some() {
                        errors.push(format!("{label}: hash can't go with decode"));
                    }
                    if let Some(codec) = rule.encode
                        && codec.text_encoding().is_none()
                    {
                        errors.push(format!(
                            "{label}: a hash is encoded as base64, base64url or hex, not {}",
                            codec.name()
                        ));
                    }
                }
                if rule.decode.is_some() && rule.encode.is_some() {
                    errors.push(format!("{label}: use decode or encode, not both"));
                }
                let ops = [
                    rule.source.is_some(),
                    rule.value.is_some(),
                    rule.lua.is_some(),
                    rule.delete.is_some(),
                    rule.template.is_some(),
                ]
                .iter()
                .filter(|set| **set)
                .count();
                if ops != 1 {
                    errors.push(format!(
                        "{label}: needs exactly one of source, value, lua, template or delete (a null value counts as unset; use delete to remove a field)"
                    ));
                }
                if rule.source.as_deref().is_some_and(|s| s.trim().is_empty()) {
                    errors.push(format!("{label}.source is empty"));
                }
                if rule.delete == Some(false) {
                    errors.push(format!(
                        "{label}.delete must be true (omit the rule to keep the field)"
                    ));
                }
                if let Some(text) = &rule.template {
                    if text.len() > MAX_TEMPLATE_BYTES {
                        errors.push(format!(
                            "{label}.template is longer than {MAX_TEMPLATE_BYTES} bytes"
                        ));
                    }
                    if root_target {
                        errors.push(format!("{label}.target: a template renders into a field"));
                    }
                }
                if let Some(code) = &rule.lua {
                    if code.trim().is_empty() {
                        errors.push(format!("{label}.lua is empty"));
                    } else if code.len() > MAX_LUA_BYTES {
                        errors.push(format!("{label}.lua is longer than {MAX_LUA_BYTES} bytes"));
                    }
                }
            }
        }
        errors
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_mapping_names_the_build_features_it_needs() {
        let features = |v: serde_json::Value| MappingSpec::parse(&v).unwrap().unwrap().features();
        assert!(
            features(serde_json::json!({"rules": [{"target": "a", "source": "b"}]})).is_empty()
        );
        assert_eq!(
            features(serde_json::json!({"filter": {"lua": "return true"}})),
            ["mapping-lua"]
        );
        assert_eq!(
            features(serde_json::json!({"rules": [
                {"target": "a", "template": "{{ b }}"},
                {"target": "c", "source": "d", "encode": "yaml"},
                {"target": "e", "source": "f", "encode": "base64"},
            ]})),
            ["mapping-template", "mapping-formats"]
        );
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn valid_mappings() {
        assert_eq!(MappingSpec::parse(&Value::Null).unwrap(), None);
        for ok in [
            json!({"mode": "merge", "rules": [
                {"target": "url", "source": "endpoint"},
                {"target": "method", "value": "POST"},
                {"target": "body", "lua": "return tostring(payload.t)"},
                {"target": "debug", "delete": true}
            ]}),
            json!({"filter": {"lua": "return payload.t > 30"}, "script": {"lua": "return payload"}}),
            json!({"filter": {"lua": "return true"}}),
            json!({"mode": "replace", "rules": []}),
        ] {
            assert!(MappingSpec::parse(&ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn invalid_mappings() {
        for (bad, fragment) in [
            (json!([1]), "must be a JSON object"),
            (json!({"rulez": []}), "unknown field"),
            (
                json!({"rules": [{"target": "a", "source": "b", "value": 1}]}),
                "exactly one of",
            ),
            (json!({"rules": [{"target": "a"}]}), "exactly one of"),
            (
                json!({"rules": [{"target": "a", "value": null}]}),
                "null value counts as unset",
            ),
            (
                json!({"rules": [{"target": " ", "source": "b"}]}),
                "target is empty",
            ),
            (
                json!({"rules": [{"target": "a", "delete": false}]}),
                "delete must be true",
            ),
            (
                json!({"rules": [], "script": {"lua": "return payload"}}),
                "either rules or script",
            ),
            (
                json!({"mode": "merge", "script": {"lua": "return payload"}}),
                "doesn't apply to a script",
            ),
            (json!({"filter": {"lua": "  "}}), "filter.lua is empty"),
            (
                json!({"rules": [{"target": "a", "lua": "x".repeat(MAX_LUA_BYTES + 1)}]}),
                "longer than",
            ),
            (json!({"mode": "upsert"}), "unknown variant"),
        ] {
            let errors = MappingSpec::parse(&bad).unwrap_err();
            assert!(
                errors.iter().any(|e| e.contains(fragment)),
                "{bad}: expected {fragment:?} in {errors:?}"
            );
        }
    }
}

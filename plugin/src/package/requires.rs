//! `x-flwrs-requires`: what a setting's value needs of the machine its node
//! runs on (an accelerator, a library, a label), in the shape of a target's
//! `requires` ([`Requires`]). On any property of the launch-args schema:
//!
//! ```json
//! "device": {
//!   "enum": ["cpu", "gpu", "npu"],
//!   "x-flwrs-requires": {
//!     "values": {
//!       "gpu": {"accelerators": {"ort-gpu": "*"}},
//!       "npu": [{"accelerators": {"ort-npu": "*"}}, {"labels": {"npu": "yes"}}]
//!     },
//!     "fallback": "allow_fallback"
//!   }
//! }
//! ```
//!
//! - `values`: value → what it needs (a value that isn't a string matches
//!   by its JSON text); `set`: what any value needs. Each is a `requires`
//!   object, or a list of them of which any one will do.
//! - `fallback`: whether the plugin still runs without it (a slower path):
//!   `true`, `false` (the default), or the name of a boolean setting beside
//!   it that says so (unset: that setting's `default`; without one the
//!   plugin decides, e.g. from a setting it inherits, so it counts as
//!   falling back: never refused for it).
//!
//! A server uses it to show values no machine meets as unavailable, to
//! check a node (a problem without fallback, else a warning) and, in a
//! cluster, to pick an instance (a need without fallback, else a
//! preference). An unset property counts with its schema `default`.

use super::launch::walk_values;
use super::targets::{Capabilities, Requires};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

/// Whether the plugin runs without what a value needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fallback {
    Never,
    Always,
    /// A boolean setting beside the property says.
    Setting(String),
}

/// A parsed `x-flwrs-requires`.
#[derive(Clone, Debug, PartialEq)]
pub struct RequiresHint {
    /// Value → alternatives (any one will do).
    pub values: BTreeMap<String, Vec<Requires>>,
    /// What any value needs.
    pub set: Option<Vec<Requires>>,
    pub fallback: Fallback,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    // First: a struct also reads from a sequence.
    Many(Vec<Requires>),
    One(Requires),
}

impl OneOrMany {
    fn list(self) -> Vec<Requires> {
        match self {
            Self::One(r) => vec![r],
            Self::Many(list) => list,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    #[serde(default)]
    values: BTreeMap<String, OneOrMany>,
    #[serde(default)]
    set: Option<OneOrMany>,
    #[serde(default)]
    fallback: Option<Value>,
}

/// Reads and checks an `x-flwrs-requires` value.
pub fn parse(value: &Value) -> Result<RequiresHint, String> {
    let raw: Raw = serde_json::from_value(value.clone()).map_err(|e| {
        format!("must be {{\"values\"?, \"set\"?, \"fallback\"?}} with requires objects ({e})")
    })?;
    if raw.values.is_empty() && raw.set.is_none() {
        return Err("needs `values` or `set`".into());
    }
    let mut errors = vec![];
    let mut check = |at: String, list: &[Requires]| {
        if list.is_empty() {
            errors.push(format!("{at} is an empty list"));
        }
        for (i, r) in list.iter().enumerate() {
            let at = if list.len() > 1 {
                format!("{at}[{i}]")
            } else {
                at.clone()
            };
            if *r == Requires::default() {
                errors.push(format!("{at} requires nothing"));
            }
            errors.extend(r.validate(&at));
        }
    };
    let values: BTreeMap<String, Vec<Requires>> =
        raw.values.into_iter().map(|(k, v)| (k, v.list())).collect();
    for (k, list) in &values {
        check(format!("values.{k}"), list);
    }
    let set = raw.set.map(OneOrMany::list);
    if let Some(list) = &set {
        check("set".into(), list);
    }
    let fallback = match raw.fallback {
        None | Some(Value::Bool(false)) => Fallback::Never,
        Some(Value::Bool(true)) => Fallback::Always,
        Some(Value::String(name)) if !name.is_empty() => Fallback::Setting(name),
        Some(_) => {
            errors.push("fallback must be true, false or a setting's name".into());
            Fallback::Never
        }
    };
    if errors.is_empty() {
        Ok(RequiresHint {
            values,
            set,
            fallback,
        })
    } else {
        Err(errors.join("; "))
    }
}

/// What one of a node's settings needs.
#[derive(Clone, Debug, PartialEq)]
pub struct Needed {
    /// The setting's JSON pointer in the launch args.
    pub pointer: String,
    /// Its value, as text (`gpu`).
    pub value: String,
    /// Any one of them will do.
    pub any_of: Vec<Requires>,
    /// The plugin runs without it.
    pub falls_back: bool,
}

impl Needed {
    /// `execution.device gpu`.
    pub fn describe(&self) -> String {
        let path: Vec<String> = self
            .pointer
            .split('/')
            .skip(1)
            .map(|t| t.replace("~1", "/").replace("~0", "~"))
            .collect();
        format!("{} {}", path.join("."), self.value)
    }

    /// Why `caps` doesn't meet it (`None`: it does).
    pub fn unmet(&self, caps: &Capabilities) -> Option<String> {
        unmet_any(&self.any_of, caps)
    }
}

/// Why `caps` meets none of `any_of` (`None`: it meets one).
pub fn unmet_any(any_of: &[Requires], caps: &Capabilities) -> Option<String> {
    let mut why = vec![];
    for r in any_of {
        let unmet = r.unmet(caps);
        if unmet.is_empty() {
            return None;
        }
        why.push(unmet.join(", "));
    }
    Some(why.join(" or "))
}

/// The value's text, as `values` keys name it.
fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// What the settings in `args` need, by the schema's `x-flwrs-requires`
/// (a malformed one is skipped: the schema check reports it).
pub fn needed(schema: &Value, args: &Value) -> Vec<Needed> {
    let mut out = vec![];
    walk_values(schema, args, &mut |at| {
        let Some(hint) = at.keyword("x-flwrs-requires").and_then(|h| parse(h).ok()) else {
            return true;
        };
        let value = match at.value.filter(|v| !v.is_null()) {
            Some(v) => v.clone(),
            None => match at.keyword("default") {
                Some(d) => d.clone(),
                None => return true,
            },
        };
        let falls_back = match &hint.fallback {
            Fallback::Never => false,
            Fallback::Always => true,
            Fallback::Setting(name) => match at.parent.get(name) {
                Some(v) if !v.is_null() => v.as_bool() == Some(true),
                _ => at
                    .parent_schema
                    .get("properties")
                    .and_then(|p| p.get(name))
                    .map(|p| super::launch::follow(at.root, p))
                    .and_then(|p| p.get("default"))
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            },
        };
        let shown = text(&value);
        for any_of in hint.values.get(&shown).into_iter().chain(&hint.set) {
            out.push(Needed {
                pointer: at.pointer.to_string(),
                value: shown.clone(),
                any_of: any_of.clone(),
                falls_back,
            });
        }
        true
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "execution": {"$ref": "#/$defs/execution"},
                "graph": {
                    "type": "object",
                    "properties": {
                        "nodes": {
                            "type": "object",
                            "additionalProperties": {
                                "type": "object",
                                "properties": {"execution": {"$ref": "#/$defs/execution"}}
                            }
                        }
                    }
                },
                "codec": {
                    "type": "string",
                    "default": "h265",
                    "x-flwrs-requires": {"values": {"h265": {"libraries": {"x265": "3"}}}}
                },
                "port": {
                    "type": "integer",
                    "x-flwrs-requires": {"values": {"7": {"labels": {"port7": "open"}}}, "fallback": true}
                }
            },
            "$defs": {
                "execution": {
                    "type": "object",
                    "properties": {
                        "device": {
                            "enum": ["cpu", "gpu", "npu"],
                            "x-flwrs-requires": {
                                "values": {
                                    "gpu": {"accelerators": {"ort-gpu": "*"}},
                                    "npu": [{"accelerators": {"ort-npu": "*"}}, {"labels": {"npu": "yes"}}]
                                },
                                "fallback": "allow_fallback"
                            }
                        },
                        "allow_fallback": {"type": "boolean"}
                    }
                }
            }
        })
    }

    #[test]
    fn hints_are_checked() {
        for good in [
            json!({"set": {"accelerators": {"cuda": "12"}}}),
            json!({"values": {"a": [{"os": "linux"}, {"labels": {"k": "v"}}]}, "fallback": "x"}),
        ] {
            assert!(parse(&good).is_ok(), "{good}");
        }
        for (bad, says) in [
            (json!({}), "needs `values` or `set`"),
            (json!({"values": {"a": {}}}), "requires nothing"),
            (json!({"values": {"a": []}}), "empty list"),
            (json!({"set": {"os": "Linux!"}}), "lowercase"),
            (
                json!({"set": {"os": "linux"}, "fallback": 3}),
                "fallback must be",
            ),
            (json!({"set": {"os": "linux"}, "other": 1}), "must be"),
        ] {
            let e = parse(&bad).unwrap_err();
            assert!(e.contains(says), "{bad}: {e}");
        }
    }

    #[test]
    fn settings_say_what_they_need() {
        let args = json!({
            "execution": {"device": "gpu", "allow_fallback": true},
            "graph": {"nodes": {
                "det": {"execution": {"device": "npu", "allow_fallback": false}},
                "cls": {"execution": {"device": "cpu"}},
                "seg": {"execution": {"device": "gpu"}}
            }},
            "port": 7
        });
        let found: Vec<(String, String, usize, bool)> = needed(&schema(), &args)
            .into_iter()
            .map(|n| (n.describe(), n.pointer, n.any_of.len(), n.falls_back))
            .collect();
        assert_eq!(
            found,
            [
                ("codec h265".to_string(), "/codec".to_string(), 1, false),
                (
                    "execution.device gpu".into(),
                    "/execution/device".into(),
                    1,
                    true
                ),
                (
                    "graph.nodes.det.execution.device npu".into(),
                    "/graph/nodes/det/execution/device".into(),
                    2,
                    false
                ),
                (
                    "graph.nodes.seg.execution.device gpu".into(),
                    "/graph/nodes/seg/execution/device".into(),
                    1,
                    true
                ),
                ("port 7".into(), "/port".into(), 1, true),
            ]
        );
        let mut caps = Capabilities::of_platform("linux", "x86_64");
        let npu = &needed(&schema(), &args)[2];
        assert_eq!(
            npu.unmet(&caps).unwrap(),
            "accelerator ort-npu or label npu=yes"
        );
        caps.labels.insert("npu".into(), "yes".into());
        assert_eq!(npu.unmet(&caps), None);
    }
}

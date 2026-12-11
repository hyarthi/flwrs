//! Key templates: text with `{field}` (a dot path into the payload),
//! `{field|default}` (when it's missing or null) and `{event_id}`; `{{` and
//! `}}` for braces. Values are used as they are (no cleaning: a key isn't a
//! path).

use flwrs_types::path::Path as DotPath;
use flwrs_types::value::Value;

#[derive(Debug, Clone, PartialEq)]
enum Part {
    Text(String),
    Field {
        path: DotPath,
        default: Option<String>,
    },
    EventId,
}

#[derive(Debug, Clone, PartialEq)]
pub struct KeyTemplate {
    parts: Vec<Part>,
}

impl KeyTemplate {
    pub fn parse(text: &str) -> Result<KeyTemplate, String> {
        let mut parts = vec![];
        let mut literal = String::new();
        let mut chars = text.char_indices().peekable();
        while let Some((at, c)) = chars.next() {
            match c {
                '{' if chars.peek().map(|&(_, n)| n) == Some('{') => {
                    chars.next();
                    literal.push('{');
                }
                '}' if chars.peek().map(|&(_, n)| n) == Some('}') => {
                    chars.next();
                    literal.push('}');
                }
                '}' => {
                    return Err(format!(
                        "{text:?}: a }} without its {{ (write }}}} for a brace)"
                    ));
                }
                '{' => {
                    let rest = &text[at + 1..];
                    let end = rest
                        .find('}')
                        .ok_or_else(|| format!("{text:?}: a {{ without its }}"))?;
                    let inner = &rest[..end];
                    for _ in 0..inner.chars().count() + 1 {
                        chars.next();
                    }
                    if !literal.is_empty() {
                        parts.push(Part::Text(std::mem::take(&mut literal)));
                    }
                    let (name, default) = match inner.split_once('|') {
                        Some((n, d)) => (n.trim(), Some(d.to_string())),
                        None => (inner.trim(), None),
                    };
                    parts.push(match name {
                        "event_id" if default.is_none() => Part::EventId,
                        "" => return Err(format!("{text:?}: an empty {{}}")),
                        _ => Part::Field {
                            path: DotPath::parse(name)
                                .map_err(|e| format!("{text:?}: {{{name}}}: {e}"))?,
                            default,
                        },
                    });
                }
                c => literal.push(c),
            }
        }
        if !literal.is_empty() {
            parts.push(Part::Text(literal));
        }
        if parts.is_empty() {
            return Err("an empty key".into());
        }
        Ok(KeyTemplate { parts })
    }

    /// The payload fields it reads.
    pub fn fields(&self) -> impl Iterator<Item = &DotPath> {
        self.parts.iter().filter_map(|p| match p {
            Part::Field { path, .. } => Some(path),
            _ => None,
        })
    }

    pub fn render(&self, payload: &Value, event_id: &str) -> Result<String, String> {
        let mut out = String::new();
        for part in &self.parts {
            match part {
                Part::Text(t) => out.push_str(t),
                Part::EventId => out.push_str(event_id),
                Part::Field { path, default } => match path.get(payload) {
                    None | Some(Value::Null) => match default {
                        Some(d) => out.push_str(d),
                        None => return Err(format!("key: the event has no {path}")),
                    },
                    Some(v) => out.push_str(&text(v).ok_or_else(|| {
                        format!(
                            "key: {path} is a {}, not text, a number or a boolean",
                            v.type_name()
                        )
                    })?),
                },
            }
        }
        if out.is_empty() {
            return Err("key: empty".into());
        }
        Ok(out)
    }
}

/// A scalar as text.
pub fn text(value: &Value) -> Option<String> {
    use serde_json::Value as J;
    if matches!(value, Value::Bytes(_)) {
        return None;
    }
    match flwrs_types::json::to_json(value).ok()? {
        J::String(s) => Some(s),
        J::Number(n) => Some(n.to_string()),
        J::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders() {
        let payload =
            flwrs_types::value::from_json(&json!({"d": {"id": 7}, "s": "x"}), None).unwrap();
        let t = KeyTemplate::parse("dev:{d.id}:{s}:{missing|none}:{event_id}:{{x}}").unwrap();
        assert_eq!(t.render(&payload, "e1").unwrap(), "dev:7:x:none:e1:{x}");
        assert_eq!(
            t.fields().map(|p| p.to_string()).collect::<Vec<_>>(),
            ["d.id", "s", "missing"]
        );
        assert!(
            KeyTemplate::parse("{missing}")
                .unwrap()
                .render(&payload, "")
                .unwrap_err()
                .contains("no missing")
        );
        assert!(
            KeyTemplate::parse("{d}")
                .unwrap()
                .render(&payload, "")
                .is_err()
        );
        for bad in ["a{b", "a}b", "{}", ""] {
            assert!(KeyTemplate::parse(bad).is_err(), "{bad}");
        }
    }
}

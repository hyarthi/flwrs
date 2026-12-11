//! Path templates: where a sink writes an event, as text with placeholders.
//!
//! - `{a.b}`: a field of the event (a dot path). Its value becomes one path
//!   segment: `/`, `\`, control characters and the characters Windows
//!   refuses (`<>:"|?*`) are replaced by `_`, and `.` / `..` / empty become
//!   `_`. Text as is, numbers and booleans as written, datetimes as RFC 3339.
//! - `{path:a.b}`: the same, but the value may hold `/`: several segments,
//!   each cleaned as above.
//! - `{field:name}`: a field whose name is one of the reserved words below.
//! - `{time:%Y/%m/%d}`: the event's create time, formatted (strftime, in the
//!   template's time zone; UTC by default). `{time}` = `%Y%m%dT%H%M%SZ`.
//! - `{event_id}`, `{trace_id}`, `{node_id}`, `{ulid}` (a new ULID).
//! - `{a.b|text}`: `text` when the field is missing or null (else that's an
//!   error).
//! - `{{` and `}}`: literal braces.

use flwrs_types::path::Path as DotPath;
use flwrs_types::value::Value;
use jiff::Timestamp;
use jiff::tz::TimeZone;

#[derive(Debug, Clone, PartialEq)]
enum Part {
    Text(String),
    Field {
        path: DotPath,
        segments: bool,
        default: Option<String>,
    },
    Time(String),
    EventId,
    TraceId,
    NodeId,
    Ulid,
}

/// A parsed template.
#[derive(Debug, Clone, PartialEq)]
pub struct Template {
    source: String,
    parts: Vec<Part>,
}

/// What a template is rendered with.
pub struct Context<'a> {
    /// The event's payload (an object).
    pub payload: &'a Value,
    pub event_id: &'a str,
    pub trace_id: &'a str,
    pub node_id: &'a str,
    /// When the event was created (else: now).
    pub create_time: Option<Timestamp>,
    pub tz: &'a TimeZone,
}

const DEFAULT_TIME: &str = "%Y%m%dT%H%M%SZ";

impl Template {
    pub fn parse(text: &str) -> Result<Template, String> {
        let mut parts = vec![];
        let mut literal = String::new();
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '{' if chars.peek() == Some(&'{') => {
                    chars.next();
                    literal.push('{');
                }
                '}' if chars.peek() == Some(&'}') => {
                    chars.next();
                    literal.push('}');
                }
                '}' => return Err(format!("{text:?}: a `}}` without its `{{` (write `}}}}`)")),
                '{' => {
                    let mut inner = String::new();
                    loop {
                        match chars.next() {
                            Some('}') => break,
                            Some(c) => inner.push(c),
                            None => return Err(format!("{text:?}: a `{{` without its `}}`")),
                        }
                    }
                    if !literal.is_empty() {
                        parts.push(Part::Text(std::mem::take(&mut literal)));
                    }
                    parts.push(placeholder(inner.trim()).map_err(|e| format!("{text:?}: {e}"))?);
                }
                c => literal.push(c),
            }
        }
        if !literal.is_empty() {
            parts.push(Part::Text(literal));
        }
        let template = Template {
            source: text.to_string(),
            parts,
        };
        // The literal text alone must already make a valid path.
        let skeleton: String = template
            .parts
            .iter()
            .map(|p| match p {
                Part::Text(t) => t.clone(),
                _ => "x".into(),
            })
            .collect();
        if skeleton.is_empty() {
            return Err("the path template is empty".into());
        }
        super::check_key(&skeleton).map_err(|e| format!("{text:?}: {e}"))?;
        Ok(template)
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    /// The fields it reads: (path, has a default).
    pub fn fields(&self) -> Vec<(&DotPath, bool)> {
        self.parts
            .iter()
            .filter_map(|p| match p {
                Part::Field { path, default, .. } => Some((path, default.is_some())),
                _ => None,
            })
            .collect()
    }

    /// Whether it has no placeholders (one fixed file).
    pub fn is_fixed(&self) -> bool {
        self.parts.iter().all(|p| matches!(p, Part::Text(_)))
    }

    /// The fixed folder everything it renders is in (`""`: the root), or,
    /// without placeholders, the file itself: what a node writing with it
    /// reserves.
    pub fn fixed_prefix(&self) -> String {
        let mut fixed = String::new();
        for part in &self.parts {
            match part {
                Part::Text(t) => fixed.push_str(t),
                _ => return super::parent(&fixed).to_string(),
            }
        }
        fixed
    }

    /// The key for one event.
    pub fn render(&self, ctx: &Context) -> Result<String, String> {
        let mut out = String::new();
        for part in &self.parts {
            match part {
                Part::Text(t) => out.push_str(t),
                Part::Field {
                    path,
                    segments,
                    default,
                } => {
                    let text = match path.get(ctx.payload) {
                        Some(Value::Null) | None => match default {
                            Some(d) => d.clone(),
                            None => return Err(format!("the event has no {path} (for the path)")),
                        },
                        Some(v) => text_of(v).ok_or_else(|| {
                            format!("{path}: a {} can't be part of a path", v.type_name())
                        })?,
                    };
                    if *segments {
                        let cleaned: Vec<String> = text
                            .split(['/', '\\'])
                            .filter(|s| !s.is_empty())
                            .map(clean)
                            .collect();
                        if cleaned.is_empty() {
                            out.push('_');
                        } else {
                            out.push_str(&cleaned.join("/"));
                        }
                    } else {
                        out.push_str(&clean(&text));
                    }
                }
                Part::Time(format) => {
                    let time = ctx.create_time.unwrap_or_else(Timestamp::now);
                    let zoned = time.to_zoned(ctx.tz.clone());
                    let text = jiff::fmt::strtime::format(format.as_str(), &zoned)
                        .map_err(|e| format!("{{time:{format}}}: {e}"))?;
                    let cleaned: Vec<String> = text.split('/').map(clean).collect();
                    out.push_str(&cleaned.join("/"));
                }
                Part::EventId => out.push_str(&clean(ctx.event_id)),
                Part::TraceId => out.push_str(&clean(ctx.trace_id)),
                Part::NodeId => out.push_str(&clean(ctx.node_id)),
                Part::Ulid => out.push_str(&ulid::Ulid::generate().to_string()),
            }
        }
        super::check_key(&out).map_err(|e| e.message)?;
        Ok(out)
    }
}

fn placeholder(inner: &str) -> Result<Part, String> {
    let (inner, default) = match inner.split_once('|') {
        Some((i, d)) => (i.trim(), Some(d.to_string())),
        None => (inner, None),
    };
    let field = |text: &str, segments: bool| -> Result<Part, String> {
        let path = DotPath::parse(text.trim()).map_err(|e| format!("{{{text}}}: {e}"))?;
        Ok(Part::Field {
            path,
            segments,
            default: default.clone(),
        })
    };
    if let Some(rest) = inner.strip_prefix("path:") {
        return field(rest, true);
    }
    if let Some(rest) = inner.strip_prefix("field:") {
        return field(rest, false);
    }
    if default.is_some() && is_reserved(inner) {
        return Err(format!("{{{inner}}} has no default (only fields do)"));
    }
    Ok(match inner {
        "event_id" => Part::EventId,
        "trace_id" => Part::TraceId,
        "node_id" => Part::NodeId,
        "ulid" => Part::Ulid,
        "time" => Part::Time(DEFAULT_TIME.into()),
        t if t.starts_with("time:") => {
            let format = &t["time:".len()..];
            // Checked once now, so a bad pattern isn't an event's error.
            jiff::fmt::strtime::format(format, &Timestamp::UNIX_EPOCH.to_zoned(TimeZone::UTC))
                .map_err(|e| format!("{{{t}}}: {e}"))?;
            Part::Time(format.to_string())
        }
        "" => return Err("an empty `{}`".into()),
        other => return field(other, false),
    })
}

fn is_reserved(name: &str) -> bool {
    matches!(name, "event_id" | "trace_id" | "node_id" | "ulid" | "time")
        || name.starts_with("time:")
}

/// One value as path text.
fn text_of(v: &Value) -> Option<String> {
    Some(match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::I32(n) => n.to_string(),
        Value::I64(n) => n.to_string(),
        Value::U32(n) => n.to_string(),
        Value::U64(n) => n.to_string(),
        Value::F32(n) => n.to_string(),
        Value::F64(n) => n.to_string(),
        Value::DateTime(_) => flwrs_types::codec::text_of(v).ok()?,
        _ => return None,
    })
}

/// One segment: separators, control and Windows-refused characters → `_`.
fn clean(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    match cleaned.as_str() {
        "" | "." | ".." => "_".into(),
        _ => cleaned,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload() -> Value {
        Value::Object(vec![
            ("device".into(), Value::String("pump/7".into())),
            ("site".into(), Value::String("north/hall a".into())),
            ("n".into(), Value::I64(42)),
            ("dots".into(), Value::String("..".into())),
            ("time".into(), Value::String("t".into())),
        ])
    }

    fn render(t: &str) -> Result<String, String> {
        let tz = TimeZone::get("Europe/Berlin").unwrap();
        let p = payload();
        Template::parse(t)?.render(&Context {
            payload: &p,
            event_id: "e1",
            trace_id: "t1",
            node_id: "n1",
            create_time: Some("2026-01-31T23:30:00Z".parse().unwrap()),
            tz: &tz,
        })
    }

    #[test]
    fn renders_fields_times_and_ids() {
        assert_eq!(render("out/{device}/{n}.csv").unwrap(), "out/pump_7/42.csv");
        assert_eq!(render("{path:site}/x").unwrap(), "north/hall a/x");
        assert_eq!(
            render("{time:%Y/%m/%d}/{event_id}.json").unwrap(),
            "2026/02/01/e1.json"
        );
        assert_eq!(
            render("{dots}/{field:time}/{missing|none}").unwrap(),
            "_/t/none"
        );
        assert_eq!(render("{{x}}-{node_id}").unwrap(), "{x}-n1");
        assert_eq!(render("{ulid}").unwrap().len(), 26);
        assert!(render("{missing}").unwrap_err().contains("missing"));
        assert!(render("{time}").unwrap().starts_with("20260201T"));
    }

    #[test]
    fn bad_templates_and_prefixes() {
        for bad in [
            "", "/abs/{a}", "a/../{b}", "{a", "a}", "{}", "{time:%}", "{ulid|x}",
        ] {
            assert!(Template::parse(bad).is_err(), "{bad}");
        }
        let t = Template::parse("out/{time:%Y}/x-{device}.csv").unwrap();
        assert_eq!(t.fixed_prefix(), "out");
        assert_eq!(t.fields().len(), 1);
        assert_eq!(
            Template::parse("data.csv").unwrap().fixed_prefix(),
            "data.csv"
        );
        assert_eq!(Template::parse("{device}.csv").unwrap().fixed_prefix(), "");
        assert_eq!(Template::parse("a/b/{n}/c").unwrap().fixed_prefix(), "a/b");
        assert!(Template::parse("a/b.csv").unwrap().is_fixed());
    }
}

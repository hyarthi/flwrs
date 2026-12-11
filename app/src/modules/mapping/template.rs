//! Template rules in mappings (`{"target": "body", "template": "Hi {{ name }}"}`):
//! Jinja syntax rendered by MiniJinja (the `mapping-template` feature) into
//! a STRING or BYTES target. Variables: the input payload's fields, plus
//! `payload` (the whole input) and `meta` (the event's metadata: `event_id`,
//! `trace_id`, `hops`, `origin_node_id`, `create_time`). Values reach
//! templates as JSON (datetimes as RFC 3339 text, bytes as base64). Nothing
//! is escaped. Filters beside MiniJinja's own: `hash(algorithm="sha256",
//! encoding="hex")` (also `base64`, `base64url`, and `number` for the
//! checksums), `b64encode(url=false)` / `b64decode(url=false)`, `hexencode`
//! / `hexdecode` (decoded text that isn't UTF-8 stays bytes, for the next
//! filter). Each render has a step budget (`FUEL`), so no template runs
//! away; a missing variable renders as nothing.

use super::value::Value;
use flwrs_plugin::schema::protocol::EventMetadata;

/// Steps per render (MiniJinja's fuel: about one per instruction).
#[cfg_attr(not(feature = "mapping-template"), allow(dead_code))]
pub(crate) const FUEL: u64 = 1_000_000;
/// The longest text a render may produce.
#[cfg_attr(not(feature = "mapping-template"), allow(dead_code))]
pub(crate) const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

/// A mapping's templates, compiled once.
#[derive(Default)]
pub(crate) struct Templates {
    #[cfg(feature = "mapping-template")]
    env: Option<minijinja::Environment<'static>>,
}

impl std::fmt::Debug for Templates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Templates")
    }
}

/// The name of rule `i`'s template.
#[cfg(feature = "mapping-template")]
fn name(i: usize) -> String {
    format!("mapping.rules[{i}].template")
}

#[cfg(not(feature = "mapping-template"))]
impl Templates {
    /// `(rule index, text)` for each template rule.
    pub(crate) fn compile(sources: &[(usize, &str)]) -> Result<Self, Vec<String>> {
        if sources.is_empty() {
            return Ok(Self::default());
        }
        Err(vec![
            "mapping uses a template, but this server was built without template support (the mapping-template feature)".into(),
        ])
    }

    pub(crate) fn render(
        &self,
        _rule: usize,
        _input: &Value,
        _meta: Option<&EventMetadata>,
    ) -> Result<String, String> {
        Err("no template support".into())
    }
}

#[cfg(feature = "mapping-template")]
impl Templates {
    /// `(rule index, text)` for each template rule; every syntax error.
    pub(crate) fn compile(sources: &[(usize, &str)]) -> Result<Self, Vec<String>> {
        if sources.is_empty() {
            return Ok(Self::default());
        }
        let mut env = minijinja::Environment::new();
        env.set_fuel(Some(FUEL));
        env.set_undefined_behavior(minijinja::UndefinedBehavior::Chainable);
        env.set_auto_escape_callback(|_| minijinja::AutoEscape::None);
        filters::add(&mut env);
        let mut errors = vec![];
        for (i, text) in sources {
            if let Err(e) = env.add_template_owned(name(*i), text.to_string()) {
                errors.push(format!("{}: {}", name(*i), describe(&e)));
            }
        }
        if errors.is_empty() {
            Ok(Self { env: Some(env) })
        } else {
            Err(errors)
        }
    }

    /// Renders rule `rule`'s template for an event.
    pub(crate) fn render(
        &self,
        rule: usize,
        input: &Value,
        meta: Option<&EventMetadata>,
    ) -> Result<String, String> {
        let env = self.env.as_ref().ok_or("no templates")?;
        let template = env.get_template(&name(rule)).map_err(|e| describe(&e))?;
        let out = template
            .render(context(input, meta)?)
            .map_err(|e| format!("template: {}", describe(&e)))?;
        if out.len() > MAX_OUTPUT_BYTES {
            return Err(format!(
                "template: rendered {} bytes, more than {MAX_OUTPUT_BYTES}",
                out.len()
            ));
        }
        Ok(out)
    }
}

/// The bytes and digest filters (`flwrs_types::digest`).
#[cfg(feature = "mapping-template")]
mod filters {
    use flwrs_types::digest::{Algorithm, TextEncoding};
    use minijinja::value::Kwargs;
    use minijinja::{Error, ErrorKind, Value};

    fn invalid(msg: String) -> Error {
        Error::new(ErrorKind::InvalidOperation, msg)
    }

    /// A value's bytes: a string's UTF-8, bytes as they are, else JSON.
    fn bytes_of(value: &Value) -> Result<Vec<u8>, Error> {
        if let Some(bytes) = value.as_bytes() {
            return Ok(bytes.to_vec());
        }
        serde_json::to_vec(value).map_err(|e| invalid(format!("no JSON form: {e}")))
    }

    /// Decoded bytes: text if they're UTF-8, else bytes.
    fn decoded(bytes: Vec<u8>) -> Value {
        match String::from_utf8(bytes) {
            Ok(text) => Value::from(text),
            Err(e) => Value::from_bytes(e.into_bytes()),
        }
    }

    fn base64(kwargs: &Kwargs) -> Result<TextEncoding, Error> {
        let url: Option<bool> = kwargs.get("url")?;
        kwargs.assert_all_used()?;
        Ok(if url == Some(true) {
            TextEncoding::Base64url
        } else {
            TextEncoding::Base64
        })
    }

    pub(super) fn add(env: &mut minijinja::Environment<'static>) {
        env.add_filter(
            "hash",
            |value: Value, algorithm: Option<String>, kwargs: Kwargs| -> Result<Value, Error> {
                let algorithm: Algorithm = algorithm
                    .as_deref()
                    .unwrap_or("sha256")
                    .parse()
                    .map_err(invalid)?;
                let encoding: Option<String> = kwargs.get("encoding")?;
                kwargs.assert_all_used()?;
                let data = bytes_of(&value)?;
                let text = |e: TextEncoding| Ok(Value::from(e.encode(&algorithm.digest(&data))));
                match encoding.as_deref().unwrap_or("hex") {
                    "hex" => text(TextEncoding::Hex),
                    "base64" => text(TextEncoding::Base64),
                    "base64url" => text(TextEncoding::Base64url),
                    "number" => algorithm.number(&data).map(Value::from).ok_or_else(|| {
                        invalid(format!("{} isn't a checksum: no number", algorithm.name()))
                    }),
                    other => Err(invalid(format!(
                        "unknown encoding {other:?} (hex, base64, base64url, number)"
                    ))),
                }
            },
        );
        env.add_filter("b64encode", |value: Value, kwargs: Kwargs| {
            Ok::<_, Error>(base64(&kwargs)?.encode(&bytes_of(&value)?))
        });
        env.add_filter("b64decode", |value: String, kwargs: Kwargs| {
            let e = base64(&kwargs)?;
            e.decode(value.as_bytes()).map(decoded).map_err(invalid)
        });
        env.add_filter("hexencode", |value: Value| {
            Ok::<_, Error>(TextEncoding::Hex.encode(&bytes_of(&value)?))
        });
        env.add_filter("hexdecode", |value: String| {
            TextEncoding::Hex
                .decode(value.as_bytes())
                .map(decoded)
                .map_err(invalid)
        });
    }
}

/// An error with its line, without MiniJinja's template name.
#[cfg(feature = "mapping-template")]
fn describe(e: &minijinja::Error) -> String {
    let what = e
        .detail()
        .map_or_else(|| e.kind().to_string(), |d| format!("{}: {d}", e.kind()));
    match e.line() {
        Some(line) => format!("{what} (line {line})"),
        None => what,
    }
}

/// The variables: the input's fields, `payload` and `meta`.
#[cfg(feature = "mapping-template")]
fn context(input: &Value, meta: Option<&EventMetadata>) -> Result<minijinja::Value, String> {
    use flwrs_types::json::to_json;
    let payload = to_json(input).map_err(|e| format!("template: {e}"))?;
    let mut vars = match &payload {
        serde_json::Value::Object(fields) => fields.clone(),
        _ => serde_json::Map::new(),
    };
    let meta = meta.map(|m| {
        let mut fields = vec![
            ("event_id".to_string(), Value::String(m.event_id.clone())),
            ("trace_id".to_string(), Value::String(m.trace_id.clone())),
            ("hops".to_string(), Value::U32(m.hops)),
            (
                "origin_node_id".to_string(),
                Value::String(m.origin_node_id.clone()),
            ),
        ];
        if let Some(time) = &m.create_time {
            fields.push(("create_time".to_string(), Value::DateTime(*time)));
        }
        Value::Object(fields)
    });
    let meta = match meta {
        Some(m) => to_json(&m).map_err(|e| format!("template: {e}"))?,
        None => serde_json::Value::Null,
    };
    vars.insert("payload".into(), payload);
    vars.insert("meta".into(), meta);
    Ok(minijinja::Value::from(minijinja::value::Serde(vars)))
}

#[cfg(all(test, feature = "mapping-template"))]
mod tests {
    use super::*;
    use crate::modules::mapping::{MappingSpec, Schemas, compile, value};
    use flwrs_plugin::schema::payload::SchemaDefinition;
    use serde_json::json;

    fn render(text: &str, payload: serde_json::Value) -> Result<String, String> {
        let t = Templates::compile(&[(0, text)]).map_err(|e| e.join("; "))?;
        let meta = EventMetadata {
            hops: 2,
            origin_node_id: "n1".into(),
            ..Default::default()
        };
        t.render(0, &value::from_json(&payload, None).unwrap(), Some(&meta))
    }

    #[test]
    fn templates_render_fields_logic_and_meta() {
        let payload = json!({"name": "Ada", "status": "error", "temp": 21.456,
            "items": [{"sku": "a", "qty": 2}, {"sku": "b", "qty": 1}]});
        let out = render(
            r#"Hello {{ name | upper }} {% if status == "error" %}ALERT{% else %}ok{% endif %} {% for i in items %}{{ loop.index0 }}: {{ i.sku }} x{{ i.qty }}{% if not loop.last %}, {% endif %}{% endfor %} {{ location | default("unknown") }} {{ temp | round(1) }} {{ meta.hops }}/{{ meta.origin_node_id }} {{ payload.items | length }} <{{ nope.deeper }}>"#,
            payload,
        )
        .unwrap();
        assert_eq!(
            out,
            "Hello ADA ALERT 0: a x2, 1: b x1 unknown 21.5 2/n1 2 <>"
        );
        // `tojson` writes valid JSON, with <, > and & escaped (\u003c …).
        let text = render("{{ x | tojson }}", json!({"x": {"a": [1, "<b>"]}})).unwrap();
        let back: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(back, json!({"a": [1, "<b>"]}));
    }

    #[test]
    fn digest_and_bytes_filters() {
        let out = render(
            r#"{{ body | hash }} {{ body | hash("crc32", encoding="number") }} {{ body | hash("sha256", encoding="base64") }} {{ body | b64encode }} {{ "hi?>" | b64encode(url=true) }} {{ "aGk_Pg" | b64decode(url=true) }} {{ data | b64decode | hexencode }} {{ "6869" | hexdecode }} {{ data | b64decode | hash("xxh64") }}"#,
            json!({"body": "abc", "data": "+/8A"}),
        )
        .unwrap();
        assert_eq!(
            out,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad 891568578 ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0= YWJj aGk_Pg hi?> fbff00 hi ".to_string()
                + &flwrs_types::digest::TextEncoding::Hex
                    .encode(&flwrs_types::digest::Algorithm::Xxh64.digest(&[0xfb, 0xff, 0]))
        );
        let e = render("{{ x | hash('md5') }}", json!({"x": "a"})).unwrap_err();
        assert!(e.contains("unknown hash \"md5\""), "{e}");
        let e = render("{{ x | hexdecode }}", json!({"x": "zz"})).unwrap_err();
        assert!(e.contains("not hex"), "{e}");
    }

    #[test]
    fn syntax_errors_and_runaways_are_caught() {
        let e = Templates::compile(&[(3, "{% if %}")]).unwrap_err();
        assert!(
            e[0].starts_with("mapping.rules[3].template: syntax error"),
            "{e:?}"
        );
        let e = render(
            "{% for i in range(10000) %}{% for j in range(10000) %}x{% endfor %}{% endfor %}",
            json!({}),
        )
        .unwrap_err();
        assert!(e.contains("fuel"), "{e}");
    }

    #[test]
    fn template_rules_fill_string_and_bytes_targets() {
        let target: SchemaDefinition = serde_json::from_value(json!({"fields": [
            {"key": "text", "type": "STRING"}, {"key": "raw", "type": "BYTES"}, {"key": "n", "type": "U32"}]}))
        .unwrap();
        let spec = MappingSpec::parse(&json!({"mode": "replace", "rules": [
            {"target": "text", "template": "{{ a }}!"}, {"target": "raw", "template": "{{ a }}"}]}))
        .unwrap()
        .unwrap();
        let schemas = Schemas {
            source: None,
            target: Some(&target),
        };
        let m = compile(&spec, schemas).unwrap();
        let input = value::from_json(&json!({"a": "hi"}), None)
            .unwrap()
            .into_payload()
            .unwrap();
        let out = value::Value::from_payload(&m.apply(&input, None).unwrap().unwrap());
        assert_eq!(
            out,
            value::Value::Object(vec![
                ("text".into(), value::Value::String("hi!".into())),
                ("raw".into(), value::Value::Bytes(b"hi".to_vec())),
            ])
        );
        let bad = MappingSpec::parse(&json!({"rules": [{"target": "n", "template": "1"}]}))
            .unwrap()
            .unwrap();
        assert!(compile(&bad, schemas).unwrap_err()[0].contains("STRING or BYTES"));
    }
}

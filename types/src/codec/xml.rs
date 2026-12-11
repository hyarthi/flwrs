//! XML: a document is its root element's content. An element with only text
//! is that text (an empty one is null); otherwise an object: attributes under
//! `attribute_prefix` + name (`@id`), child elements by name (repeated ones
//! as an array), and text that isn't only spaces under `text_key` (`#text`).
//! Whether one child is a list can't be told from the document; shaping to a
//! schema with [`super::Shaping::wrap`] makes a single element a one-item
//! array where an ARRAY is declared. Namespace prefixes are dropped unless
//! `keep_namespaces`. No DTDs: only the predefined entities and character
//! references are expanded, so nothing is fetched or expanded beyond the
//! document. Encoding is the reverse, under a root element (`root`).

use super::XmlOptions;
use crate::value::Value;

#[cfg(feature = "xml")]
mod imp {
    use super::super::{MAX_DEPTH, text_of};
    use super::*;
    use quick_xml::events::{BytesStart, Event};
    use quick_xml::reader::Reader;

    /// An element being read: its attributes, children and text.
    #[derive(Default)]
    struct Element {
        fields: Vec<(String, Value)>,
        text: String,
        has_children: bool,
        /// Children seen more than once (their value is an array).
        repeated: Vec<String>,
    }

    impl Element {
        fn add_child(&mut self, name: String, value: Value) {
            self.has_children = true;
            match self.fields.iter_mut().find(|(k, _)| *k == name) {
                Some((_, Value::Array(items))) if self.repeated.contains(&name) => {
                    items.push(value)
                }
                Some((_, existing)) => {
                    let first = std::mem::replace(existing, Value::Null);
                    *existing = Value::Array(vec![first, value]);
                    self.repeated.push(name);
                }
                None => self.fields.push((name, value)),
            }
        }

        fn finish(self, options: &XmlOptions) -> Value {
            if self.fields.is_empty() {
                return if self.text.trim().is_empty() {
                    Value::Null
                } else {
                    Value::String(self.text)
                };
            }
            let mut fields = self.fields;
            if !self.text.trim().is_empty() {
                let text = if self.has_children {
                    self.text.trim().to_string()
                } else {
                    self.text
                };
                fields.push((options.text_key.clone(), Value::String(text)));
            }
            Value::Object(fields)
        }
    }

    pub fn decode(input: &[u8], options: &XmlOptions) -> Result<Value, String> {
        let input = input.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(input);
        let text = std::str::from_utf8(input).map_err(|e| format!("not UTF-8 text: {e}"))?;
        let mut reader = Reader::from_str(text);
        let mut stack: Vec<(String, Element)> = vec![];
        let mut root: Option<Value> = None;
        let at = |reader: &Reader<&[u8]>| reader.buffer_position();
        loop {
            let event = reader
                .read_event()
                .map_err(|e| format!("at byte {}: {e}", at(&reader)))?;
            match event {
                Event::Start(start) => {
                    if stack.len() >= MAX_DEPTH {
                        return Err(format!("nested deeper than {MAX_DEPTH} levels"));
                    }
                    if root.is_some() {
                        return Err("content after the root element".into());
                    }
                    let element = open(&start, options)?;
                    stack.push((name_of(start.name().as_ref(), options)?, element));
                }
                Event::Empty(start) => {
                    if root.is_some() && stack.is_empty() {
                        return Err("content after the root element".into());
                    }
                    let element = open(&start, options)?;
                    let name = name_of(start.name().as_ref(), options)?;
                    close(&mut stack, &mut root, name, element.finish(options));
                }
                Event::End(_) => {
                    let (name, element) = stack.pop().ok_or("an end tag without a start")?;
                    close(&mut stack, &mut root, name, element.finish(options));
                }
                Event::Text(t) => match stack.last_mut() {
                    Some((_, e)) => e.text.push_str(&t.xml10_content()),
                    None if t.xml10_content().trim().is_empty() => {}
                    None => return Err("text outside the root element".into()),
                },
                Event::CData(c) => match stack.last_mut() {
                    Some((_, e)) => e.text.push_str(&c.xml10_content()),
                    None => return Err("CDATA outside the root element".into()),
                },
                Event::GeneralRef(r) => {
                    let c = match r.resolve_char_ref().map_err(|e| e.to_string())? {
                        Some(c) => c.to_string(),
                        None => match r.xml10_content().as_ref() {
                            "lt" => "<".into(),
                            "gt" => ">".into(),
                            "amp" => "&".into(),
                            "apos" => "'".into(),
                            "quot" => "\"".into(),
                            other => {
                                return Err(format!(
                                    "the entity &{other}; isn't defined (no DTDs)"
                                ));
                            }
                        },
                    };
                    match stack.last_mut() {
                        Some((_, e)) => e.text.push_str(&c),
                        None => return Err("text outside the root element".into()),
                    }
                }
                Event::Eof => break,
                // Declarations, comments, processing instructions, DOCTYPE.
                _ => {}
            }
        }
        if !stack.is_empty() {
            return Err(format!(
                "the element <{}> isn't closed",
                stack[stack.len() - 1].0
            ));
        }
        root.ok_or_else(|| "no root element".to_string())
    }

    fn close(
        stack: &mut [(String, Element)],
        root: &mut Option<Value>,
        name: String,
        value: Value,
    ) {
        match stack.last_mut() {
            Some((_, parent)) => parent.add_child(name, value),
            None => *root = Some(value),
        }
    }

    fn open(start: &BytesStart, options: &XmlOptions) -> Result<Element, String> {
        let mut element = Element::default();
        for attribute in start.attributes() {
            let attribute = attribute.map_err(|e| e.to_string())?;
            let key = attribute.key.as_ref();
            if (key == "xmlns" || key.starts_with("xmlns:")) && !options.keep_namespaces {
                continue;
            }
            let name = format!("{}{}", options.attribute_prefix, name_of(key, options)?);
            let value = attribute
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map_err(|e| e.to_string())?;
            element
                .fields
                .push((name, Value::String(value.into_owned())));
        }
        Ok(element)
    }

    fn name_of(name: &str, options: &XmlOptions) -> Result<String, String> {
        Ok(match name.split_once(':') {
            Some((_, local)) if !options.keep_namespaces => local.to_string(),
            _ => name.to_string(),
        })
    }

    pub fn encode(value: &Value, options: &XmlOptions) -> Result<Vec<u8>, String> {
        let mut out = String::new();
        if options.declaration {
            out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
        }
        let root = options.root.as_deref().unwrap_or("root");
        check_name(root)?;
        element(&mut out, root, value, options, 0)?;
        Ok(out.into_bytes())
    }

    fn element(
        out: &mut String,
        name: &str,
        value: &Value,
        options: &XmlOptions,
        depth: usize,
    ) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err(format!("nested deeper than {MAX_DEPTH} levels"));
        }
        let fields: Vec<(String, Value)> = match value {
            Value::Object(f) => f.clone(),
            Value::Map(m) => m.clone().into_iter().collect(),
            Value::Null => {
                out.push_str(&format!("<{name}/>"));
                return Ok(());
            }
            scalar => {
                let text = text_of(scalar)?;
                out.push_str(&format!(
                    "<{name}>{}</{name}>",
                    quick_xml::escape::escape(&text)
                ));
                return Ok(());
            }
        };
        out.push('<');
        out.push_str(name);
        let mut text = None;
        let mut children = vec![];
        for (key, v) in &fields {
            if let Some(attribute) = key
                .strip_prefix(options.attribute_prefix.as_str())
                .filter(|_| !options.attribute_prefix.is_empty())
            {
                check_name(attribute)?;
                if *v != Value::Null {
                    out.push_str(&format!(
                        " {attribute}=\"{}\"",
                        quick_xml::escape::escape(&text_of(v)?)
                    ));
                }
            } else if *key == options.text_key {
                text = Some(text_of(v)?);
            } else {
                check_name(key)?;
                children.push((key, v));
            }
        }
        if text.is_none() && children.is_empty() {
            out.push_str("/>");
            return Ok(());
        }
        out.push('>');
        if let Some(text) = text {
            out.push_str(&quick_xml::escape::escape(&text));
        }
        for (key, v) in children {
            match v {
                Value::Array(items) => {
                    for item in items {
                        element(out, key, item, options, depth + 1)?;
                    }
                }
                Value::Packed(p) => {
                    for item in p.to_values() {
                        element(out, key, &item, options, depth + 1)?;
                    }
                }
                other => element(out, key, other, options, depth + 1)?,
            }
        }
        out.push_str(&format!("</{name}>"));
        Ok(())
    }

    /// A name an element or attribute can have (a practical subset of XML's).
    fn check_name(name: &str) -> Result<(), String> {
        let mut chars = name.chars();
        let ok = chars.next().is_some_and(|c| c.is_alphabetic() || c == '_')
            && chars.all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
            && !name.to_ascii_lowercase().starts_with("xml");
        if ok {
            Ok(())
        } else {
            Err(format!(
                "{name:?} can't be an XML element or attribute name"
            ))
        }
    }
}

#[cfg(feature = "xml")]
pub use imp::{decode, encode};

#[cfg(not(feature = "xml"))]
pub fn decode(_: &[u8], _: &XmlOptions) -> Result<Value, String> {
    Err(super::not_built("XML"))
}

#[cfg(not(feature = "xml"))]
pub fn encode(_: &Value, _: &XmlOptions) -> Result<Vec<u8>, String> {
    Err(super::not_built("XML"))
}

#[cfg(all(test, feature = "xml"))]
mod tests {
    use super::*;

    fn s(t: &str) -> Value {
        Value::String(t.into())
    }

    #[test]
    fn elements_attributes_text_and_repeats() {
        let doc = r#"<?xml version="1.0"?>
<!-- a feed -->
<feed xmlns:g="urn:x" version="2">
  <title>News &amp; notes</title>
  <item id="1"><g:price>3.5</g:price></item>
  <item id="2"><g:price>4</g:price><tag/></item>
  <note lang="en">Hello <![CDATA[<world>]]> &#65;</note>
</feed>"#;
        let v = decode(doc.as_bytes(), &XmlOptions::default()).unwrap();
        assert_eq!(
            v,
            Value::Object(vec![
                ("@version".into(), s("2")),
                ("title".into(), s("News & notes")),
                (
                    "item".into(),
                    Value::Array(vec![
                        Value::Object(vec![("@id".into(), s("1")), ("price".into(), s("3.5"))]),
                        Value::Object(vec![
                            ("@id".into(), s("2")),
                            ("price".into(), s("4")),
                            ("tag".into(), Value::Null),
                        ]),
                    ])
                ),
                (
                    "note".into(),
                    Value::Object(vec![
                        ("@lang".into(), s("en")),
                        ("#text".into(), s("Hello <world> A"))
                    ])
                ),
            ])
        );
    }

    #[test]
    fn refuses_entities_and_broken_documents() {
        let e = decode(
            b"<!DOCTYPE a [<!ENTITY x \"boom\">]><a>&x;</a>",
            &XmlOptions::default(),
        )
        .unwrap_err();
        assert!(e.contains("&x;"), "{e}");
        assert!(decode(b"<a><b></a>", &XmlOptions::default()).is_err());
        assert!(
            decode(b"<a/><b/>", &XmlOptions::default())
                .unwrap_err()
                .contains("after the root")
        );
        assert!(
            decode(b"", &XmlOptions::default())
                .unwrap_err()
                .contains("no root")
        );
        let deep = "<a>".repeat(40) + &"</a>".repeat(40);
        assert!(
            decode(deep.as_bytes(), &XmlOptions::default())
                .unwrap_err()
                .contains("deeper")
        );
    }

    #[test]
    fn encodes_the_reverse() {
        let v = Value::Object(vec![
            ("@version".into(), Value::I64(2)),
            ("title".into(), s("A & B")),
            (
                "item".into(),
                Value::Array(vec![Value::I64(1), Value::I64(2)]),
            ),
            ("empty".into(), Value::Null),
            (
                "note".into(),
                Value::Object(vec![("@lang".into(), s("en")), ("#text".into(), s("<hi>"))]),
            ),
        ]);
        let options = XmlOptions {
            root: Some("feed".into()),
            declaration: false,
            ..Default::default()
        };
        let xml = String::from_utf8(encode(&v, &options).unwrap()).unwrap();
        assert_eq!(
            xml,
            "<feed version=\"2\"><title>A &amp; B</title><item>1</item><item>2</item><empty/><note lang=\"en\">&lt;hi&gt;</note></feed>"
        );
        // And back.
        let back = decode(xml.as_bytes(), &options).unwrap();
        assert_eq!(
            back,
            Value::Object(vec![
                ("@version".into(), s("2")),
                ("title".into(), s("A & B")),
                ("item".into(), Value::Array(vec![s("1"), s("2")])),
                ("empty".into(), Value::Null),
                (
                    "note".into(),
                    Value::Object(vec![("@lang".into(), s("en")), ("#text".into(), s("<hi>"))])
                ),
            ])
        );
        assert!(encode(&Value::Object(vec![("1bad".into(), Value::Null)]), &options).is_err());
    }
}

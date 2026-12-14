//! MySQL's partial JSON updates (`binlog_row_value_options = PARTIAL_JSON`):
//! an update that changes part of a JSON document with `JSON_SET`,
//! `JSON_REPLACE` or `JSON_REMOVE` is logged as diffs against the old
//! document (a path, an operation, a value). With a full before image
//! (`binlog_row_image = FULL`) the old document is in the row event, and
//! the new one is the diffs applied to it, as the server applies them.

use serde_json::Value as Json;

/// What a diff does at its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    /// The value at the path becomes the diff's.
    Replace,
    /// The diff's value is added at the path (a new member, or an array
    /// element shifting the rest; past an array's end: appended).
    Insert,
    /// The value at the path goes.
    Remove,
}

/// One step of a path.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Leg {
    Member(String),
    Cell(usize),
}

/// A path as MySQL writes it in diffs: `$`, then `.key`, `."quoted key"`
/// and `[n]` legs.
fn parse(path: &str) -> Result<Vec<Leg>, String> {
    let bad = || format!("JSON path {path:?}");
    let mut chars = path.trim().chars().peekable();
    if chars.next() != Some('$') {
        return Err(bad());
    }
    let mut legs = vec![];
    while let Some(c) = chars.next() {
        match c {
            ' ' => {}
            '.' => {
                while chars.peek() == Some(&' ') {
                    chars.next();
                }
                if chars.peek() == Some(&'"') {
                    // A JSON string: its escapes are JSON's.
                    let mut text = String::from('"');
                    chars.next();
                    let mut escaped = false;
                    loop {
                        let c = chars.next().ok_or_else(bad)?;
                        text.push(c);
                        if escaped {
                            escaped = false;
                        } else if c == '\\' {
                            escaped = true;
                        } else if c == '"' {
                            break;
                        }
                    }
                    let key: String = serde_json::from_str(&text).map_err(|_| bad())?;
                    legs.push(Leg::Member(key));
                } else {
                    let mut key = String::new();
                    while let Some(&c) = chars.peek() {
                        if c == '.' || c == '[' || c == ' ' {
                            break;
                        }
                        key.push(c);
                        chars.next();
                    }
                    if key.is_empty() {
                        return Err(bad());
                    }
                    legs.push(Leg::Member(key));
                }
            }
            '[' => {
                let mut n = String::new();
                loop {
                    match chars.next().ok_or_else(bad)? {
                        ']' => break,
                        ' ' => {}
                        c => n.push(c),
                    }
                }
                legs.push(Leg::Cell(n.parse().map_err(|_| bad())?));
            }
            _ => return Err(bad()),
        }
    }
    Ok(legs)
}

/// `doc` with the diff applied.
pub fn apply(doc: &mut Json, path: &str, op: Operation, value: Option<Json>) -> Result<(), String> {
    let legs = parse(path)?;
    let missing = || format!("{op:?} at {path}: the document has nothing there");
    let Some((last, parents)) = legs.split_last() else {
        // The whole document.
        return match (op, value) {
            (Operation::Replace, Some(v)) => {
                *doc = v;
                Ok(())
            }
            _ => Err(format!("{op:?} of the whole document")),
        };
    };
    let mut parent = &mut *doc;
    for leg in parents {
        parent = match (leg, parent) {
            (Leg::Member(k), Json::Object(m)) => m.get_mut(k).ok_or_else(missing)?,
            (Leg::Cell(i), Json::Array(a)) => a.get_mut(*i).ok_or_else(missing)?,
            _ => return Err(missing()),
        };
    }
    let need =
        |value: Option<Json>| value.ok_or_else(|| format!("{op:?} at {path} without a value"));
    match (op, last, parent) {
        (Operation::Replace, Leg::Member(k), Json::Object(m)) => {
            *m.get_mut(k).ok_or_else(missing)? = need(value)?;
        }
        (Operation::Replace, Leg::Cell(i), Json::Array(a)) => {
            *a.get_mut(*i).ok_or_else(missing)? = need(value)?;
        }
        (Operation::Insert, Leg::Member(k), Json::Object(m)) => {
            m.insert(k.clone(), need(value)?);
        }
        (Operation::Insert, Leg::Cell(i), Json::Array(a)) => {
            let i = (*i).min(a.len());
            a.insert(i, need(value)?);
        }
        (Operation::Remove, Leg::Member(k), Json::Object(m)) => {
            m.remove(k).ok_or_else(missing)?;
        }
        (Operation::Remove, Leg::Cell(i), Json::Array(a)) => {
            if *i >= a.len() {
                return Err(missing());
            }
            a.remove(*i);
        }
        _ => return Err(missing()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn paths() {
        assert_eq!(parse("$").unwrap(), []);
        assert_eq!(
            parse(r#"$.a[2]."b c".d"#).unwrap(),
            [
                Leg::Member("a".into()),
                Leg::Cell(2),
                Leg::Member("b c".into()),
                Leg::Member("d".into())
            ]
        );
        assert_eq!(parse(r#"$."q\"x""#).unwrap(), [Leg::Member("q\"x".into())]);
        for bad in ["a", "$.", "$[x]", "$[1", "$x"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn operations() {
        let mut doc = json!({"a": [1, 2, 3], "b": {"c": "x"}});
        apply(&mut doc, "$.b.c", Operation::Replace, Some(json!("y"))).unwrap();
        apply(&mut doc, "$.a[1]", Operation::Replace, Some(json!(20))).unwrap();
        apply(&mut doc, "$.b.d", Operation::Insert, Some(json!(true))).unwrap();
        apply(&mut doc, "$.a[0]", Operation::Insert, Some(json!(0))).unwrap();
        apply(&mut doc, "$.a[9]", Operation::Insert, Some(json!(9))).unwrap();
        apply(&mut doc, "$.a[2]", Operation::Remove, None).unwrap();
        assert_eq!(doc, json!({"a": [0, 1, 3, 9], "b": {"c": "y", "d": true}}));
        apply(&mut doc, "$.b", Operation::Remove, None).unwrap();
        assert_eq!(doc, json!({"a": [0, 1, 3, 9]}));
        apply(&mut doc, "$", Operation::Replace, Some(json!(1))).unwrap();
        assert_eq!(doc, json!(1));
        let mut doc = json!({"a": 1});
        for (path, op) in [
            ("$.x", Operation::Replace),
            ("$.x", Operation::Remove),
            ("$.a.b", Operation::Insert),
            ("$[0]", Operation::Replace),
        ] {
            assert!(apply(&mut doc, path, op, Some(json!(1))).is_err(), "{path}");
        }
    }
}

//! An edge's `when` condition, compiled once against the source's output
//! schema (paths checked, constants converted to the field's type) and
//! evaluated per event in Rust (no Lua).
//!
//! Comparisons: numbers compare by value across their types; strings,
//! booleans, datetimes and bytes compare with their own kind; anything else
//! is unequal and unordered. A field that isn't there (or is null) fails
//! every comparison but `ne`, `not_in` and `missing`.

use super::path::Path;
use super::value::{self, Value};
use super::{Condition, Op, op_name};
use flwrs_plugin::schema::payload::{
    FieldDefinition, SchemaDefinition, field_type::Enum as FieldType,
};
use regex::Regex;
use std::cmp::Ordering;

/// A compiled condition.
#[derive(Debug)]
pub(crate) enum When {
    All(Vec<When>),
    Any(Vec<When>),
    Not(Box<When>),
    Compare { field: Path, test: Test },
}

#[derive(Debug)]
pub(crate) enum Test {
    Cmp(Op, Value),
    In(Vec<Value>, bool),
    Contains(Value),
    StartsWith(String),
    EndsWith(String),
    Matches(Regex),
    Exists,
    Missing,
}

/// A regular expression as `matches` takes it (size-limited).
pub(crate) fn pattern(text: &str) -> Result<Regex, String> {
    regex::RegexBuilder::new(text)
        .size_limit(1 << 20)
        .build()
        .map_err(|e| format!("not a valid regular expression: {e}"))
}

/// Compiles `condition` (already validated) against the input schema when
/// it's known; returns every problem.
pub(crate) fn compile(
    condition: &Condition,
    schema: Option<&SchemaDefinition>,
) -> Result<When, Vec<String>> {
    let mut errors = vec![];
    let when = build(condition, "mapping.when", schema, &mut errors);
    match when {
        Some(w) if errors.is_empty() => Ok(w),
        _ => Err(errors),
    }
}

fn build(
    c: &Condition,
    label: &str,
    schema: Option<&SchemaDefinition>,
    errors: &mut Vec<String>,
) -> Option<When> {
    let list = |name: &str, list: &[Condition], errors: &mut Vec<String>| {
        list.iter()
            .enumerate()
            .map(|(i, c)| build(c, &format!("{label}.{name}[{i}]"), schema, errors))
            .collect::<Option<Vec<_>>>()
    };
    if let Some(all) = &c.all {
        return list("all", all, errors).map(When::All);
    }
    if let Some(any) = &c.any {
        return list("any", any, errors).map(When::Any);
    }
    if let Some(not) = &c.not {
        return build(not, &format!("{label}.not"), schema, errors).map(|w| When::Not(Box::new(w)));
    }
    let (Some(field), Some(op)) = (&c.field, c.op) else {
        errors.push(format!("{label}: a comparison needs a field and an op"));
        return None;
    };
    let field = match Path::parse(field) {
        Ok(p) => p,
        Err(e) => {
            errors.push(format!("{label}.field: {e}"));
            return None;
        }
    };
    let def = match schema.map(|s| field.resolve(s)).transpose() {
        Ok(def) => def,
        Err(e) => {
            errors.push(format!("{label}.field: {e} (source's output schema)"));
            return None;
        }
    };
    match test(op, c.value.as_ref(), def) {
        Ok(test) => Some(When::Compare { field, test }),
        Err(e) => {
            errors.push(format!("{label}: {e}"));
            None
        }
    }
}

/// A constant for a field of `def`'s type (plain JSON when unknown).
fn constant(json: &serde_json::Value, def: Option<&FieldDefinition>) -> Result<Value, String> {
    value::from_json(json, def).map_err(|e| format!("value: {e}"))
}

fn is_ordered(t: FieldType) -> bool {
    !matches!(
        t,
        FieldType::Bool | FieldType::Bytes | FieldType::Array | FieldType::Map | FieldType::Object
    ) && value::element_type(t).is_none()
}

fn test(
    op: Op,
    json: Option<&serde_json::Value>,
    def: Option<&FieldDefinition>,
) -> Result<Test, String> {
    let ty = def.map(|d| d.r#type());
    let name = op_name(op);
    let needs_text = |what: &str| -> Result<String, String> {
        if let Some(t) = ty
            && t != FieldType::String
        {
            return Err(format!(
                "{name} works on STRING fields; this one is {}",
                t.as_str_name()
            ));
        }
        json.and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| format!("{name} needs a string {what}"))
    };
    Ok(match op {
        Op::Exists => Test::Exists,
        Op::Missing => Test::Missing,
        Op::Eq | Op::Ne | Op::Gt | Op::Gte | Op::Lt | Op::Lte => {
            if op.ordered()
                && let Some(t) = ty
                && !is_ordered(t)
            {
                return Err(format!("{name}: a {} field has no order", t.as_str_name()));
            }
            let json = json.ok_or_else(|| format!("{name} needs a value"))?;
            Test::Cmp(op, constant(json, def)?)
        }
        Op::In | Op::NotIn => {
            let items = json
                .and_then(|v| v.as_array())
                .ok_or_else(|| format!("{name} needs an array value"))?;
            let values = items
                .iter()
                .map(|v| constant(v, def))
                .collect::<Result<Vec<_>, _>>()?;
            Test::In(values, op == Op::NotIn)
        }
        Op::Contains => {
            let json = json.ok_or_else(|| "contains needs a value".to_string())?;
            match ty {
                None => Test::Contains(constant(json, None)?),
                Some(FieldType::String) => Test::Contains(Value::String(
                    json.as_str()
                        .ok_or("contains on a STRING field needs a string value")?
                        .to_string(),
                )),
                Some(FieldType::Array) => {
                    let element = def.and_then(|d| d.nested_type_definition.as_deref());
                    Test::Contains(constant(json, element)?)
                }
                Some(t) if value::element_type(t).is_some() => {
                    let element = FieldDefinition {
                        r#type: value::element_type(t).unwrap_or(t) as i32,
                        ..Default::default()
                    };
                    Test::Contains(constant(json, Some(&element))?)
                }
                Some(t) => {
                    return Err(format!(
                        "contains works on STRING and ARRAY fields; this one is {}",
                        t.as_str_name()
                    ));
                }
            }
        }
        Op::StartsWith => Test::StartsWith(needs_text("value")?),
        Op::EndsWith => Test::EndsWith(needs_text("value")?),
        Op::Matches => Test::Matches(pattern(&needs_text("pattern")?)?),
    })
}

impl When {
    /// Whether `input` (the source's payload) meets the condition.
    pub(crate) fn holds(&self, input: &Value) -> bool {
        match self {
            When::All(list) => list.iter().all(|w| w.holds(input)),
            When::Any(list) => list.iter().any(|w| w.holds(input)),
            When::Not(w) => !w.holds(input),
            When::Compare { field, test } => {
                let found = field.get(input).filter(|v| **v != Value::Null);
                test.check(found)
            }
        }
    }
}

impl Test {
    fn check(&self, found: Option<&Value>) -> bool {
        match (self, found) {
            (Test::Exists, found) => found.is_some(),
            (Test::Missing, found) => found.is_none(),
            (Test::Cmp(Op::Ne, _), None) | (Test::In(_, true), None) => true,
            (_, None) => false,
            (Test::Cmp(op, c), Some(v)) => {
                let ord = compare(v, c);
                match op {
                    Op::Eq => ord == Some(Ordering::Equal),
                    Op::Ne => ord != Some(Ordering::Equal),
                    Op::Gt => ord == Some(Ordering::Greater),
                    Op::Gte => matches!(ord, Some(Ordering::Greater | Ordering::Equal)),
                    Op::Lt => ord == Some(Ordering::Less),
                    Op::Lte => matches!(ord, Some(Ordering::Less | Ordering::Equal)),
                    _ => false,
                }
            }
            (Test::In(list, negated), Some(v)) => {
                list.iter().any(|c| compare(v, c) == Some(Ordering::Equal)) != *negated
            }
            (Test::Contains(Value::String(part)), Some(Value::String(s))) => {
                s.contains(part.as_str())
            }
            (Test::Contains(c), Some(Value::Array(items))) => {
                items.iter().any(|i| compare(i, c) == Some(Ordering::Equal))
            }
            (Test::Contains(c), Some(Value::Packed(p))) => p
                .to_values()
                .iter()
                .any(|i| compare(i, c) == Some(Ordering::Equal)),
            (Test::StartsWith(p), Some(Value::String(s))) => s.starts_with(p.as_str()),
            (Test::EndsWith(p), Some(Value::String(s))) => s.ends_with(p.as_str()),
            (Test::Matches(re), Some(Value::String(s))) => re.is_match(s),
            _ => false,
        }
    }
}

/// A number as an exact integer, if it is one.
fn integer(v: &Value) -> Option<i128> {
    Some(match v {
        Value::I32(n) => *n as i128,
        Value::I64(n) => *n as i128,
        Value::U32(n) => *n as i128,
        Value::U64(n) => *n as i128,
        _ => return None,
    })
}

fn float(v: &Value) -> Option<f64> {
    match v {
        Value::F32(n) => Some(*n as f64),
        Value::F64(n) => Some(*n),
        other => integer(other).map(|n| n as f64),
    }
}

/// How `a` compares with `b`; `None` when they don't compare.
pub(crate) fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    if let (Some(x), Some(y)) = (integer(a), integer(b)) {
        return Some(x.cmp(&y));
    }
    if let (Some(x), Some(y)) = (float(a), float(b)) {
        return x.partial_cmp(&y);
    }
    match (a, b) {
        (Value::String(x), Value::String(y)) => Some(x.cmp(y)),
        (Value::Bool(x), Value::Bool(y)) => (x == y).then_some(Ordering::Equal),
        (Value::Bytes(x), Value::Bytes(y)) => (x == y).then_some(Ordering::Equal),
        (Value::DateTime(x), Value::DateTime(y)) => {
            Some((x.seconds, x.nanos).cmp(&(y.seconds, y.nanos)))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::mapping::MappingSpec;
    use serde_json::json;

    fn schema() -> SchemaDefinition {
        serde_json::from_value(json!({"fields": [
            {"key": "status", "type": "STRING"},
            {"key": "temp", "type": "F64"},
            {"key": "count", "type": "U32"},
            {"key": "seen", "type": "DATETIME"},
            {"key": "ok", "type": "BOOL"},
            {"key": "tags", "type": "ARRAY", "nestedTypeDefinition": {"type": "STRING"}},
        ]}))
        .unwrap()
    }

    fn when(
        condition: serde_json::Value,
        schema: Option<&SchemaDefinition>,
    ) -> Result<When, Vec<String>> {
        let spec = MappingSpec::parse(&json!({"when": condition}))?.unwrap();
        compile(spec.when.as_ref().unwrap(), schema)
    }

    fn input(v: serde_json::Value) -> Value {
        value::from_json(&v, None).unwrap()
    }

    #[test]
    fn comparisons_hold_as_written() {
        let s = schema();
        let cases = [
            (
                json!({"field": "status", "op": "eq", "value": "error"}),
                true,
            ),
            (
                json!({"field": "status", "op": "ne", "value": "error"}),
                false,
            ),
            (json!({"field": "temp", "op": "gt", "value": 30}), true),
            (json!({"field": "temp", "op": "lte", "value": 30.5}), false),
            (json!({"field": "count", "op": "gte", "value": 3}), true),
            (
                json!({"field": "count", "op": "in", "value": [1, 2, 3]}),
                true,
            ),
            (
                json!({"field": "status", "op": "not_in", "value": ["ok"]}),
                true,
            ),
            (
                json!({"field": "status", "op": "starts_with", "value": "err"}),
                true,
            ),
            (
                json!({"field": "status", "op": "matches", "value": "^e.+r$"}),
                true,
            ),
            (
                json!({"field": "tags", "op": "contains", "value": "hot"}),
                true,
            ),
            (
                json!({"field": "status", "op": "contains", "value": "rro"}),
                true,
            ),
            (
                json!({"field": "seen", "op": "gt", "value": "2026-01-01T00:00:00+02:00"}),
                true,
            ),
            (json!({"field": "ok", "op": "eq", "value": false}), false),
            (json!({"field": "missing_one", "op": "missing"}), true),
            (json!({"field": "status", "op": "exists"}), true),
            (
                json!({"all": [{"field": "temp", "op": "gt", "value": 30}, {"not": {"field": "ok", "op": "eq", "value": false}}]}),
                true,
            ),
            (
                json!({"any": [{"field": "count", "op": "lt", "value": 1}, {"field": "status", "op": "eq", "value": "x"}]}),
                false,
            ),
        ];
        let mut lax = s.clone();
        lax.fields
            .push(serde_json::from_value(json!({"key": "missing_one", "type": "STRING"})).unwrap());
        let payload = input(
            json!({"status": "error", "temp": 31.5, "count": 3, "ok": true, "tags": ["hot", "new"]}),
        );
        let mut payload = payload;
        if let Value::Object(fields) = &mut payload {
            fields.push((
                "seen".into(),
                value::from_json(&json!("2026-01-01T00:00:00Z"), Some(&s.fields[3])).unwrap(),
            ));
        }
        for (condition, expected) in cases {
            let w = when(condition.clone(), Some(&lax)).unwrap();
            assert_eq!(w.holds(&payload), expected, "{condition}");
            // Without a schema, the same answers (but datetimes, typed by it).
            if !condition.to_string().contains("seen") {
                let w = when(condition.clone(), None).unwrap();
                assert_eq!(w.holds(&payload), expected, "untyped {condition}");
            }
        }
    }

    #[test]
    fn a_missing_field_fails_all_but_ne_not_in_and_missing() {
        let empty = input(json!({}));
        for (op, value, expected) in [
            ("eq", json!(1), false),
            ("gt", json!(1), false),
            ("ne", json!(1), true),
            ("not_in", json!([1]), true),
            ("contains", json!("a"), false),
        ] {
            let w = when(json!({"field": "x", "op": op, "value": value}), None).unwrap();
            assert_eq!(w.holds(&empty), expected, "{op}");
        }
    }

    #[test]
    fn problems_are_found_up_front() {
        let s = schema();
        let problems = |c: serde_json::Value| match MappingSpec::parse(&json!({"when": c})) {
            Err(e) => e,
            Ok(spec) => compile(spec.unwrap().when.as_ref().unwrap(), Some(&s))
                .err()
                .unwrap_or_default(),
        };
        assert!(problems(json!({"field": "nope", "op": "eq", "value": 1}))[0].contains("nope"));
        assert!(
            problems(json!({"field": "temp", "op": "eq", "value": "hot"}))[0].contains("value")
        );
        assert!(
            problems(json!({"field": "ok", "op": "gt", "value": true}))[0].contains("no order")
        );
        assert!(
            problems(json!({"field": "temp", "op": "starts_with", "value": "1"}))[0]
                .contains("STRING")
        );
        assert!(
            problems(json!({"field": "status", "op": "matches", "value": "("}))[0]
                .contains("regular expression")
        );
        assert!(
            problems(json!({"field": "status", "op": "in", "value": "x"}))[0].contains("array")
        );
        assert!(
            problems(json!({"field": "status", "op": "exists", "value": 1}))[0]
                .contains("no value")
        );
        assert!(problems(json!({"field": "status", "op": "eq"}))[0].contains("needs a value"));
        assert!(problems(json!({"all": []}))[0].contains("empty"));
        assert!(
            problems(json!({"all": [{"field": "a", "op": "exists"}], "field": "b"}))[0]
                .contains("exactly one")
        );
    }
}

//! A payload schema from sample values: what a configurator proposes for a
//! decoder's output from a CSV header and rows, a JSON, YAML or XML sample,
//! a MessagePack message. Types widen across samples (an integer column
//! with one decimal is F64; one word makes it STRING), fields are the union
//! of the samples' in first-seen order, and a field only ever seen empty is
//! STRING. The result is a starting point the user edits (e.g. an object
//! with keys that vary is better declared a MAP).

use super::shape::guess_text;
use crate::value::Value;
use flwrs_plugin::schema::payload::{FieldDefinition, field_type::Enum as FieldType};

/// What's known about one field across the samples.
#[derive(Debug, Clone, PartialEq)]
enum Guess {
    /// Only nulls (or empty text) so far.
    Empty,
    Bool,
    /// Integers; `negative`: one was below zero, `large`: one beyond i64.
    Int {
        negative: bool,
        large: bool,
    },
    Float,
    DateTime,
    Text,
    Bytes,
    Array(Box<Guess>),
    Object(Vec<(String, Guess)>),
    Packed(FieldType),
    /// Values that no single type holds (an object here, a number there).
    Mixed,
}

/// The fields of the object samples (rows, documents). `text`: strings are
/// guessed as numbers, booleans and datetimes (CSV, XML). Warnings name the
/// fields whose samples disagreed beyond widening; they're typed STRING.
pub fn infer_fields(samples: &[Value], text: bool) -> (Vec<FieldDefinition>, Vec<String>) {
    let mut guess = Guess::Empty;
    for sample in samples {
        guess = merge(guess, of(sample, text));
    }
    let mut warnings = vec![];
    let fields = match guess {
        Guess::Object(fields) => fields
            .into_iter()
            .map(|(key, g)| definition(key.clone(), g, &key, &mut warnings))
            .collect(),
        Guess::Empty => vec![],
        _ => {
            warnings.push("the samples aren't objects: there are no fields to propose".into());
            vec![]
        }
    };
    (fields, warnings)
}

fn of(value: &Value, text: bool) -> Guess {
    match value {
        Value::Null => Guess::Empty,
        Value::Bool(_) => Guess::Bool,
        Value::I32(n) => int(i64::from(*n) < 0, false),
        Value::I64(n) => int(*n < 0, false),
        Value::U32(_) => int(false, false),
        Value::U64(n) => int(false, *n > i64::MAX as u64),
        Value::F32(_) | Value::F64(_) => Guess::Float,
        Value::DateTime(_) => Guess::DateTime,
        Value::String(s) if text => match guess_text(s) {
            Value::String(_) => Guess::Text,
            other => of(&other, false),
        },
        Value::String(_) => Guess::Text,
        Value::Bytes(_) | Value::Blob(_) => Guess::Bytes,
        Value::Array(items) => Guess::Array(Box::new(
            items
                .iter()
                .fold(Guess::Empty, |g, v| merge(g, of(v, text))),
        )),
        Value::Map(m) => Guess::Object(m.iter().map(|(k, v)| (k.clone(), of(v, text))).collect()),
        Value::Object(f) => {
            Guess::Object(f.iter().map(|(k, v)| (k.clone(), of(v, text))).collect())
        }
        Value::Packed(p) => Guess::Packed(p.field_type()),
    }
}

fn int(negative: bool, large: bool) -> Guess {
    Guess::Int { negative, large }
}

fn merge(a: Guess, b: Guess) -> Guess {
    use Guess::*;
    match (a, b) {
        (Empty, x) | (x, Empty) => x,
        (Mixed, _) | (_, Mixed) => Mixed,
        (
            Int {
                negative: n1,
                large: l1,
            },
            Int {
                negative: n2,
                large: l2,
            },
        ) => Int {
            negative: n1 || n2,
            large: l1 || l2,
        },
        (Int { .. } | Float, Int { .. } | Float) => Float,
        (Array(x), Array(y)) => Array(Box::new(merge(*x, *y))),
        (Packed(x), Packed(y)) if x == y => Packed(x),
        (Packed(_) | Array(_), Packed(_) | Array(_)) => Array(Box::new(Float)),
        (Object(mut x), Object(y)) => {
            for (key, g) in y {
                match x.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, have)) => *have = merge(std::mem::replace(have, Empty), g),
                    None => x.push((key, g)),
                }
            }
            Object(x)
        }
        (x, y) if x == y => x,
        // Scalars that disagree are text; text and anything nested isn't.
        (x, y) if is_scalar(&x) && is_scalar(&y) => Text,
        _ => Mixed,
    }
}

fn is_scalar(g: &Guess) -> bool {
    matches!(
        g,
        Guess::Bool
            | Guess::Int { .. }
            | Guess::Float
            | Guess::DateTime
            | Guess::Text
            | Guess::Bytes
    )
}

fn definition(
    key: String,
    guess: Guess,
    path: &str,
    warnings: &mut Vec<String>,
) -> FieldDefinition {
    let typed = |t: FieldType| FieldDefinition {
        key: key.clone(),
        r#type: t as i32,
        ..Default::default()
    };
    match guess {
        Guess::Empty | Guess::Text => typed(FieldType::String),
        Guess::Bool => typed(FieldType::Bool),
        Guess::Int {
            negative: false,
            large: true,
        } => typed(FieldType::U64),
        Guess::Int { large: true, .. } | Guess::Float => typed(FieldType::F64),
        Guess::Int { .. } => typed(FieldType::I64),
        Guess::DateTime => typed(FieldType::Datetime),
        Guess::Bytes => typed(FieldType::Bytes),
        Guess::Packed(t) => typed(t),
        Guess::Mixed => {
            warnings.push(format!(
                "{path}: the samples hold different kinds of values here (typed STRING: declare it yourself)"
            ));
            typed(FieldType::String)
        }
        Guess::Array(element) => FieldDefinition {
            nested_type_definition: Some(Box::new(definition(
                String::new(),
                *element,
                &format!("{path}[]"),
                warnings,
            ))),
            ..typed(FieldType::Array)
        },
        Guess::Object(fields) => FieldDefinition {
            object_fields: fields
                .into_iter()
                .map(|(k, g)| {
                    let p = format!("{path}.{k}");
                    definition(k, g, &p, warnings)
                })
                .collect(),
            ..typed(FieldType::Object)
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(cells: &[(&str, &str)]) -> Value {
        Value::Object(
            cells
                .iter()
                .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
                .collect(),
        )
    }

    fn types(fields: &[FieldDefinition]) -> Vec<(String, FieldType)> {
        fields.iter().map(|f| (f.key.clone(), f.r#type())).collect()
    }

    #[test]
    fn csv_like_rows_widen_per_column() {
        let rows = [
            row(&[
                ("id", "1"),
                ("price", "3"),
                ("ok", "true"),
                ("when", "2026-12-10"),
                ("code", "007"),
                ("note", ""),
            ]),
            row(&[
                ("id", "2"),
                ("price", "3.5"),
                ("ok", "false"),
                ("when", "2026-12-11"),
                ("code", "8"),
                ("note", ""),
            ]),
            row(&[
                ("id", "x"),
                ("price", "-1"),
                ("ok", "true"),
                ("when", "2026-12-12 08:00:00"),
                ("code", "9"),
                ("note", ""),
            ]),
        ];
        let (fields, warnings) = infer_fields(&rows, true);
        assert!(warnings.is_empty());
        assert_eq!(
            types(&fields),
            vec![
                ("id".into(), FieldType::String),
                ("price".into(), FieldType::F64),
                ("ok".into(), FieldType::Bool),
                ("when".into(), FieldType::Datetime),
                ("code".into(), FieldType::String),
                ("note".into(), FieldType::String),
            ]
        );
        // Without guessing, text is text.
        let (fields, _) = infer_fields(&rows[..1], false);
        assert!(fields.iter().all(|f| f.r#type() == FieldType::String));
    }

    #[test]
    fn documents_merge_nested_fields_and_flag_clashes() {
        let a = Value::Object(vec![
            ("n".into(), Value::I64(1)),
            ("tags".into(), Value::Array(vec![Value::String("a".into())])),
            (
                "inner".into(),
                Value::Object(vec![("x".into(), Value::I64(1))]),
            ),
            ("odd".into(), Value::I64(1)),
        ]);
        let b = Value::Object(vec![
            ("n".into(), Value::U64(u64::MAX)),
            (
                "inner".into(),
                Value::Object(vec![("y".into(), Value::Bool(true))]),
            ),
            ("odd".into(), Value::Object(vec![])),
            ("late".into(), Value::Null),
        ]);
        let (fields, warnings) = infer_fields(&[a, b], false);
        assert_eq!(
            types(&fields),
            vec![
                ("n".into(), FieldType::U64),
                ("tags".into(), FieldType::Array),
                ("inner".into(), FieldType::Object),
                ("odd".into(), FieldType::String),
                ("late".into(), FieldType::String),
            ]
        );
        assert_eq!(
            fields[1].nested_type_definition.as_ref().unwrap().r#type(),
            FieldType::String
        );
        assert_eq!(
            types(&fields[2].object_fields),
            vec![("x".into(), FieldType::I64), ("y".into(), FieldType::Bool)]
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].starts_with("odd:"), "{warnings:?}");
    }
}

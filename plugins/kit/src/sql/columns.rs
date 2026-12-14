//! The columns a statement returns, as payload fields: by default each
//! column's type as the back-end maps it; a declared `row_schema` may give
//! columns other types (JSON text decoded into an OBJECT, a number widened,
//! a column left out), checked against what the statement returns.

use flwrs_plugin::schema::payload::{
    FieldDefinition, SchemaDefinition, field_type::Enum as FieldType,
};
use flwrs_types::value::{Value, coerce, convertible};

/// A returned column: its name and the field its values are.
#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    pub name: String,
    /// The back-end's type, for messages.
    pub db_type: String,
    /// The field the back-end's values come as.
    pub field: FieldDefinition,
    /// The back-end doesn't know its type (SQLite: an expression, or a
    /// column declared without one): its values come as stored
    /// ([`from_dynamic`]), as text unless `row_schema` gives a type.
    pub dynamic: bool,
}

/// How a column's value becomes its field's.
#[derive(Debug, Clone, PartialEq)]
enum Convert {
    /// As it comes.
    Keep,
    /// Converted (`flwrs_types::value::coerce`).
    Coerce,
    /// JSON text decoded into the field.
    Json,
    /// A value as stored, read as the field ([`from_dynamic`]).
    Dynamic,
    /// An integer 0 or 1 as a boolean (MySQL's comparisons and flags).
    Flag,
}

/// The columns' plan: which go into a row, as what.
#[derive(Debug, Clone, PartialEq)]
pub struct Rows {
    /// Per returned column: where it goes in the row (None: left out).
    places: Vec<Option<(usize, Convert)>>,
    /// The row's fields, in order.
    pub fields: Vec<FieldDefinition>,
}

impl Rows {
    /// The plan for `columns`; with `declared`, its fields in its order
    /// (every one a returned column), else every column. Problems and
    /// warnings.
    pub fn plan(
        columns: &[Column],
        declared: Option<&SchemaDefinition>,
    ) -> Result<(Rows, Vec<String>), Vec<String>> {
        let mut problems = vec![];
        let mut warnings = vec![];
        for (i, c) in columns.iter().enumerate() {
            if columns[..i].iter().any(|o| o.name == c.name) {
                problems.push(format!(
                    "column {:?} comes twice: name them apart (AS …)",
                    c.name
                ));
            }
            if c.name.is_empty() || c.name == "?column?" {
                problems.push(format!("column {} has no name: name it (AS …)", i + 1));
            }
        }
        let Some(declared) = declared else {
            if !problems.is_empty() {
                return Err(problems);
            }
            for c in columns.iter().filter(|c| c.dynamic) {
                warnings.push(format!(
                    "column {:?} has no declared type: its values come as text (row_schema can give it one)",
                    c.name
                ));
            }
            return Ok((
                Rows {
                    places: (0..columns.len())
                        .map(|i| {
                            let convert = if columns[i].dynamic {
                                Convert::Dynamic
                            } else {
                                Convert::Keep
                            };
                            Some((i, convert))
                        })
                        .collect(),
                    fields: columns.iter().map(|c| c.field.clone()).collect(),
                },
                warnings,
            ));
        };
        let mut places = vec![None; columns.len()];
        for (at, def) in declared.fields.iter().enumerate() {
            let Some(i) = columns.iter().position(|c| c.name == def.key) else {
                problems.push(format!(
                    "row_schema: {:?} isn't a column the statement returns ({})",
                    def.key,
                    columns
                        .iter()
                        .map(|c| c.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                continue;
            };
            let column = &columns[i];
            let from = column.field.r#type();
            let to = def.r#type();
            let convert = if column.dynamic {
                Convert::Dynamic
            } else if same(&column.field, def) {
                Convert::Keep
            } else if from == FieldType::String
                && matches!(to, FieldType::Object | FieldType::Array | FieldType::Map)
                && column.db_type.contains("json")
            {
                Convert::Json
            } else if convertible(from, to) {
                Convert::Coerce
            } else if to == FieldType::Bool
                && matches!(
                    from,
                    FieldType::I32 | FieldType::I64 | FieldType::U32 | FieldType::U64
                )
            {
                Convert::Flag
            } else {
                problems.push(format!(
                    "row_schema: {:?} is a {} column ({from:?}): it can't be a {to:?}",
                    def.key, column.db_type
                ));
                continue;
            };
            places[i] = Some((at, convert));
        }
        for (c, place) in columns.iter().zip(&places) {
            if place.is_none() && declared.fields.iter().all(|d| d.key != c.name) {
                warnings.push(format!("column {:?} isn't in row_schema: left out", c.name));
            }
        }
        if problems.is_empty() {
            Ok((
                Rows {
                    places,
                    fields: declared.fields.clone(),
                },
                warnings,
            ))
        } else {
            Err(problems)
        }
    }

    /// A row's values (one per returned column) as the row's fields.
    pub fn row(&self, values: Vec<Value>) -> Result<Vec<(String, Value)>, String> {
        let mut out: Vec<(String, Value)> = self
            .fields
            .iter()
            .map(|f| (f.key.clone(), Value::Null))
            .collect();
        for (value, place) in values.into_iter().zip(&self.places) {
            let Some((at, convert)) = place else { continue };
            let def = &self.fields[*at];
            out[*at].1 = match (convert, value) {
                (_, Value::Null) => Value::Null,
                (Convert::Keep, v) => v,
                (Convert::Coerce, v) => coerce(v, def).map_err(|e| format!("{}: {e}", def.key))?,
                (Convert::Json, Value::String(text)) => {
                    flwrs_types::json::decode(text.as_bytes(), Some(def))
                        .map_err(|e| format!("{}: {e}", def.key))?
                }
                (Convert::Json, v) => v,
                (Convert::Dynamic, v) => {
                    from_dynamic(v, def).map_err(|e| format!("{}: {e}", def.key))?
                }
                (Convert::Flag, v) => match v {
                    Value::I32(0) | Value::I64(0) | Value::U32(0) | Value::U64(0) => {
                        Value::Bool(false)
                    }
                    Value::I32(1) | Value::I64(1) | Value::U32(1) | Value::U64(1) => {
                        Value::Bool(true)
                    }
                    other => {
                        return Err(format!("{}: {other:?} isn't a boolean (0 or 1)", def.key));
                    }
                },
            };
        }
        Ok(out)
    }
}

/// A value as a dynamically typed database stores it (SQLite: null, an
/// integer, a float, text or bytes) read as `def`: numbers converted
/// losslessly, text parsed (numbers, booleans, datetimes, JSON for
/// objects, arrays and maps), integers as booleans (0 is false) and as
/// datetimes (Unix seconds), floats as datetimes (Julian days), anything
/// as text.
pub fn from_dynamic(value: Value, def: &FieldDefinition) -> Result<Value, String> {
    use flwrs_types::codec::shape::{parse_bool, parse_datetime, parse_number};
    let to = def.r#type();
    let numeric = matches!(
        to,
        FieldType::I32
            | FieldType::I64
            | FieldType::U32
            | FieldType::U64
            | FieldType::F32
            | FieldType::F64
    );
    let kind = |v: &Value| match v {
        Value::I64(_) => "an integer",
        Value::F64(_) => "a float",
        Value::String(_) => "text",
        Value::Bytes(_) => "bytes",
        _ => "a value",
    };
    let refuse = |v: &Value| Err(format!("{} can't be a {to:?}", kind(v)));
    match (value, to) {
        (Value::Null, _) => Ok(Value::Null),
        (Value::String(s), FieldType::String) => Ok(Value::String(s)),
        (Value::I64(n), FieldType::String) => Ok(Value::String(n.to_string())),
        (Value::F64(n), FieldType::String) => Ok(Value::String(n.to_string())),
        (Value::Bytes(b), FieldType::String) => String::from_utf8(b)
            .map(Value::String)
            .map_err(|_| "bytes that aren't UTF-8 text can't be a String".to_string()),
        (Value::Bytes(b), FieldType::Bytes) => Ok(Value::Bytes(b)),
        (Value::String(s), FieldType::Bytes) => Ok(Value::Bytes(s.into_bytes())),
        (Value::I64(n), FieldType::Bool) => Ok(Value::Bool(n != 0)),
        (Value::F64(n), FieldType::Bool) => Ok(Value::Bool(n != 0.0)),
        (Value::String(s), FieldType::Bool) => parse_bool(&s).map(Value::Bool),
        (v @ (Value::I64(_) | Value::F64(_)), _) if numeric => coerce(v, def),
        (Value::String(s), _) if numeric => coerce(parse_number(&s)?, def),
        (Value::String(s), FieldType::Datetime) => parse_datetime(&s).map(Value::DateTime),
        (Value::I64(n), FieldType::Datetime) => Ok(Value::DateTime(pbjson_types::Timestamp {
            seconds: n,
            nanos: 0,
        })),
        (Value::F64(jd), FieldType::Datetime) => {
            // Julian day 2440587.5 is the Unix epoch.
            let micros = ((jd - 2_440_587.5) * 86_400_000_000.0).round();
            if !micros.is_finite() || micros.abs() > 1e17 {
                return Err(format!("{jd} isn't a Julian day"));
            }
            let micros = micros as i64;
            Ok(Value::DateTime(pbjson_types::Timestamp {
                seconds: micros.div_euclid(1_000_000),
                nanos: (micros.rem_euclid(1_000_000) * 1000) as i32,
            }))
        }
        (Value::String(s), _) if !matches!(to, FieldType::Bytes) => {
            flwrs_types::json::decode(s.as_bytes(), Some(def))
        }
        (v, _) => refuse(&v),
    }
}

/// Two fields of the same shape (names inside objects included).
fn same(a: &FieldDefinition, b: &FieldDefinition) -> bool {
    let schema = |f: &FieldDefinition| SchemaDefinition {
        fields: vec![FieldDefinition {
            key: String::new(),
            description: String::new(),
            ..f.clone()
        }],
    };
    flwrs_plugin::schema::rules::diff(&schema(a), &schema(b)).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(key: &str, t: FieldType) -> FieldDefinition {
        FieldDefinition {
            key: key.into(),
            r#type: t as i32,
            ..Default::default()
        }
    }

    fn column(name: &str, db: &str, t: FieldType) -> Column {
        Column {
            name: name.into(),
            db_type: db.into(),
            field: field(name, t),
            dynamic: false,
        }
    }

    #[test]
    fn every_column_by_default() {
        let columns = [
            column("id", "int8", FieldType::I64),
            column("name", "text", FieldType::String),
        ];
        let (rows, warnings) = Rows::plan(&columns, None).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(
            rows.row(vec![Value::I64(1), Value::Null]).unwrap(),
            [("id".into(), Value::I64(1)), ("name".into(), Value::Null)]
        );
    }

    #[test]
    fn a_declared_row() {
        let columns = [
            column("id", "int4", FieldType::I32),
            column("doc", "jsonb", FieldType::String),
            column("extra", "text", FieldType::String),
        ];
        let doc = FieldDefinition {
            object_fields: vec![field("a", FieldType::I64)],
            ..field("doc", FieldType::Object)
        };
        let declared = SchemaDefinition {
            fields: vec![doc, field("id", FieldType::I64)],
        };
        let (rows, warnings) = Rows::plan(&columns, Some(&declared)).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let row = rows
            .row(vec![
                Value::I32(7),
                Value::String(r#"{"a": 5, "b": 1}"#.into()),
                Value::String("x".into()),
            ])
            .unwrap();
        assert_eq!(
            row,
            [
                (
                    "doc".into(),
                    Value::Object(vec![("a".into(), Value::I64(5))])
                ),
                ("id".into(), Value::I64(7)),
            ]
        );
    }

    #[test]
    fn refusals() {
        let columns = [
            column("id", "int4", FieldType::I32),
            column("id", "text", FieldType::String),
            column("?column?", "int4", FieldType::I32),
        ];
        let declared = SchemaDefinition {
            fields: vec![
                field("nope", FieldType::String),
                field("id", FieldType::Bytes),
            ],
        };
        let all = Rows::plan(&columns, Some(&declared))
            .unwrap_err()
            .join("\n");
        for needle in [
            "comes twice",
            "has no name",
            "\"nope\" isn't a column",
            "can't be a Bytes",
        ] {
            assert!(all.contains(needle), "{needle}: {all}");
        }
    }

    #[test]
    fn integers_as_booleans() {
        let columns = [column("over", "bigint", FieldType::I64)];
        let declared = SchemaDefinition {
            fields: vec![field("over", FieldType::Bool)],
        };
        let (rows, _) = Rows::plan(&columns, Some(&declared)).unwrap();
        assert_eq!(
            rows.row(vec![Value::I64(1)]).unwrap(),
            [("over".into(), Value::Bool(true))]
        );
        assert_eq!(
            rows.row(vec![Value::I64(0)]).unwrap(),
            [("over".into(), Value::Bool(false))]
        );
        assert!(rows.row(vec![Value::I64(2)]).is_err());
    }

    #[test]
    fn dynamic_columns() {
        let columns = [Column {
            dynamic: true,
            ..column("n", "", FieldType::String)
        }];
        let (rows, warnings) = Rows::plan(&columns, None).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(
            rows.row(vec![Value::I64(3)]).unwrap(),
            [("n".into(), Value::String("3".into()))]
        );
        let declared = SchemaDefinition {
            fields: vec![field("n", FieldType::U32)],
        };
        let (rows, warnings) = Rows::plan(&columns, Some(&declared)).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(
            rows.row(vec![Value::String("7".into())]).unwrap(),
            [("n".into(), Value::U32(7))]
        );
        assert!(rows.row(vec![Value::I64(-1)]).is_err());

        let at = |t: FieldType, v: Value| from_dynamic(v, &field("x", t));
        assert_eq!(at(FieldType::Bool, Value::I64(0)), Ok(Value::Bool(false)));
        let time = |seconds, nanos| Ok(Value::DateTime(pbjson_types::Timestamp { seconds, nanos }));
        assert_eq!(at(FieldType::Datetime, Value::I64(60)), time(60, 0));
        assert_eq!(
            at(FieldType::Datetime, Value::F64(2_440_588.0)),
            time(43_200, 0)
        );
        assert_eq!(
            at(
                FieldType::Datetime,
                Value::String("1970-01-01 00:01:00.5".into())
            ),
            time(60, 500_000_000)
        );
        let obj = FieldDefinition {
            object_fields: vec![field("a", FieldType::I64)],
            ..field("x", FieldType::Object)
        };
        assert_eq!(
            from_dynamic(Value::String(r#"{"a":1}"#.into()), &obj),
            Ok(Value::Object(vec![("a".into(), Value::I64(1))]))
        );
        assert!(at(FieldType::I64, Value::Bytes(vec![1])).is_err());
        assert!(at(FieldType::String, Value::Bytes(vec![0xff])).is_err());
    }
}

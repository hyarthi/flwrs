//! The configurator: the statement described against the database → the
//! node's payload schemas. In: `in_schema`. Out: the same with the result
//! (the row's columns added, or `output`), plus `error_field` with
//! `on_error: emit`. The pre-flight check: the database answers, and the
//! statement still prepares.

use crate::settings::{Form, OnError, ResultMode, Settings};
use flwrs_plugin::schema::payload::{
    FieldDefinition, SchemaDefinition, field_type::Enum as FieldType,
};
use flwrs_plugin_kit::configurator::{Problem, schema_value};
use flwrs_plugin_kit::sql::args::{block_on, problem};
use flwrs_plugin_kit::sql::bind;
use flwrs_plugin_kit::sql::db::Database;
use flwrs_plugin_kit::sql::{Described, SqlError};
use serde_json::{Map, Value as Json, json};

pub type Answer = Result<(Map<String, Json>, Vec<String>), Vec<String>>;

pub fn field(key: &str, t: FieldType) -> FieldDefinition {
    FieldDefinition {
        key: key.into(),
        r#type: t as i32,
        ..Default::default()
    }
}

/// The statement as the database describes it. `Err(Ok(problems))`: the
/// settings are wrong; `Err(Err(e))`: the database couldn't be asked.
pub async fn describe(settings: &Settings) -> Result<Described, Result<Vec<String>, SqlError>> {
    let credentials = settings.connection.credentials().map_err(Ok)?;
    let db = Database::connect(&settings.connection.connection, &credentials)
        .await
        .map_err(Err)?;
    db.describe_sql(&settings.query)
        .await
        .map_err(|e| e.map(|p| p.into_iter().map(|m| format!("query: {m}")).collect()))
}

/// The configured fields' values (`schemas`) and warnings.
pub fn configure(launch_args: &Json) -> Answer {
    let settings = Form::parse(launch_args)?.check()?;
    let described = block_on(describe(&settings)).map_err(|e| match e {
        Ok(problems) => problems,
        Err(e) => vec![format!(
            "the database couldn't be asked about the query ({}): the payload schemas come from it",
            e.message
        )],
    })?;
    let (input, output, warnings) = schemas(&settings, &described)?;
    let mut values = Map::new();
    values.insert(
        "schemas".into(),
        json!({"in": schema_value(&input), "out": schema_value(&output)}),
    );
    Ok((values, warnings))
}

/// The payload schemas for the settings and the statement, with warnings.
pub fn schemas(
    settings: &Settings,
    described: &Described,
) -> Result<(SchemaDefinition, SchemaDefinition, Vec<String>), Vec<String>> {
    let input = settings.in_schema.clone();
    let mut problems: Vec<String> = bind::check(&described.refs(), &input, false)
        .into_iter()
        .map(|p| format!("query: {p}"))
        .collect();
    let mut warnings = vec![];
    let mut output = input.clone();
    let put = |output: &mut SchemaDefinition, def: FieldDefinition| match output
        .fields
        .iter_mut()
        .find(|f| f.key == def.key)
    {
        Some(f) => *f = def,
        None => output.fields.push(def),
    };
    if settings.result == ResultMode::Count {
        put(
            &mut output,
            field(settings.output.as_deref().expect("checked"), FieldType::I64),
        );
    } else if described.columns.is_empty() {
        problems.push(
            "query: returns no rows (a statement without RETURNING): use result count".into(),
        );
    } else {
        match described.rows(settings.row_schema.as_ref()) {
            Ok((rows, w)) => {
                warnings.extend(w);
                let row = rows.fields;
                match (settings.result, settings.output.as_deref()) {
                    (ResultMode::All, Some(name)) => put(
                        &mut output,
                        FieldDefinition {
                            nested_type_definition: Some(Box::new(FieldDefinition {
                                object_fields: row,
                                ..field("", FieldType::Object)
                            })),
                            ..field(name, FieldType::Array)
                        },
                    ),
                    (_, Some(name)) => put(
                        &mut output,
                        FieldDefinition {
                            object_fields: row,
                            ..field(name, FieldType::Object)
                        },
                    ),
                    (_, None) => {
                        for def in row {
                            if input.fields.iter().any(|f| f.key == def.key) {
                                warnings.push(format!(
                                    "column {:?} replaces the event's field of that name",
                                    def.key
                                ));
                            }
                            put(&mut output, def);
                        }
                    }
                }
            }
            Err(p) => problems.extend(p),
        }
    }
    if settings.on_error == OnError::Emit {
        let name = settings.error_field.as_str();
        if output.fields.iter().any(|f| f.key == name) {
            problems.push(format!("error_field: {name:?} is already a field"));
        }
        output.fields.push(field(name, FieldType::String));
    }
    if problems.is_empty() {
        Ok((input, output, warnings))
    } else {
        Err(problems)
    }
}

/// The pre-flight check: the database answers (else retryable), and the
/// statement prepares and gives the configured schemas.
pub fn preflight(launch_args: &Json) -> (Vec<Problem>, Vec<String>) {
    let settings = match Form::parse(launch_args).and_then(Form::check) {
        Ok(s) => s,
        Err(e) => return (e.into_iter().map(Problem::permanent).collect(), vec![]),
    };
    match block_on(describe(&settings)) {
        Err(Err(e)) => (vec![problem("the database", &e)], vec![]),
        Err(Ok(p)) => (p.into_iter().map(Problem::permanent).collect(), vec![]),
        Ok(described) => match (schemas(&settings, &described), &settings.schemas) {
            (Err(p), _) => (p.into_iter().map(Problem::permanent).collect(), vec![]),
            (Ok((_, out, _)), Some((_, configured))) => {
                let diff = flwrs_plugin::schema::rules::diff(&out, configured);
                if diff.is_empty() {
                    (vec![], vec![])
                } else {
                    (
                        vec![Problem::permanent(format!(
                            "the query's rows changed since the node was configured ({}): configure it again",
                            diff.join("; ")
                        ))],
                        vec![],
                    )
                }
            }
            (Ok(_), None) => (vec![], vec![]),
        },
    }
}

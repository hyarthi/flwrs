//! The configurator: the statement the node runs per event (`sql`), made
//! from the settings (table mode: the table's columns asked from the
//! database) and checked against the database and the input's fields. The
//! pre-flight check: the database answers, and the same statement still
//! comes out and prepares.

use crate::settings::{Form, Op, Settings, Target};
use flwrs_plugin_kit::configurator::Problem;
use flwrs_plugin_kit::sql::args::{block_on, problem};
use flwrs_plugin_kit::sql::bind;
use flwrs_plugin_kit::sql::db::Database;
use flwrs_plugin_kit::sql::{Described, SqlError};
use serde_json::{Map, Value as Json, json};

pub type Answer = Result<(Map<String, Json>, Vec<String>), Vec<String>>;

/// A field's name as a parameter, if it can be one.
fn as_param(name: &str) -> Option<&str> {
    (!name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
    .then_some(name)
}

/// The statement for the settings and its description, with warnings.
/// `Err(Ok(problems))`: the settings are wrong; `Err(Err(e))`: the
/// database couldn't be asked.
pub async fn plan(
    settings: &Settings,
) -> Result<(String, Described, Vec<String>), Result<Vec<String>, SqlError>> {
    let credentials = settings.connection.credentials().map_err(Ok)?;
    let db = Database::connect(&settings.connection.connection, &credentials)
        .await
        .map_err(Err)?;
    let mut warnings = vec![];
    let sql = match &settings.target {
        Target::Statement(s) => s.clone(),
        Target::Table {
            table,
            op,
            keys,
            columns,
        } => {
            let d = db.dialect();
            let quoted = d.table(table).map_err(|e| Ok(vec![e]))?;
            let described = db
                .describe_sql(&format!("SELECT * FROM {quoted}"))
                .await
                .map_err(|e| e.map(|p| p.into_iter().map(|m| format!("table: {m}")).collect()))?;
            let names: Vec<&str> = described.columns.iter().map(|c| c.name.as_str()).collect();
            let mapped: Vec<(String, String)> = match columns {
                Some(columns) => {
                    let missing: Vec<String> = columns
                        .keys()
                        .filter(|c| !names.contains(&c.as_str()))
                        .map(|c| format!("columns: {table} has no column {c:?}"))
                        .collect();
                    if !missing.is_empty() {
                        return Err(Ok(missing));
                    }
                    columns
                        .iter()
                        .map(|(c, f)| (c.clone(), f.clone()))
                        .collect()
                }
                None => {
                    let mut mapped = vec![];
                    for f in &settings.in_schema.fields {
                        match (names.contains(&f.key.as_str()), as_param(&f.key)) {
                            (true, Some(p)) => mapped.push((f.key.clone(), p.to_string())),
                            (true, None) => warnings.push(format!(
                                "field {:?} isn't written: map it in columns (its name can't be a parameter)",
                                f.key
                            )),
                            (false, _) => warnings.push(format!(
                                "field {:?} isn't written: {table} has no such column",
                                f.key
                            )),
                        }
                    }
                    if mapped.is_empty() {
                        return Err(Ok(vec![format!(
                            "no field of in_schema is a column of {table}: map them in columns"
                        )]));
                    }
                    mapped
                }
            };
            let missing: Vec<String> = keys
                .iter()
                .filter(|k| !mapped.iter().any(|(c, _)| c == *k))
                .map(|k| format!("keys: {k:?} isn't written (no field of that name)"))
                .collect();
            if !missing.is_empty() {
                return Err(Ok(missing));
            }
            match op {
                Op::Insert => d.insert(&quoted, &mapped, None),
                Op::Upsert => d.insert(&quoted, &mapped, Some(keys)),
                Op::Delete => {
                    let keys: Vec<(String, String)> = mapped
                        .into_iter()
                        .filter(|(c, _)| keys.contains(c))
                        .collect();
                    d.delete(&quoted, &keys)
                }
            }
        }
    };
    let described = db
        .describe_sql(&sql)
        .await
        .map_err(|e| e.map(|p| p.into_iter().map(|m| format!("statement: {m}")).collect()))?;
    let problems: Vec<String> = bind::check(&described.refs(), &settings.in_schema, false)
        .into_iter()
        .map(|p| format!("statement: {p}"))
        .collect();
    if !problems.is_empty() {
        return Err(Ok(problems));
    }
    Ok((sql, described, warnings))
}

/// The configured field's value (`sql`) and warnings.
pub fn configure(launch_args: &Json) -> Answer {
    let settings = Form::parse(launch_args)?.check()?;
    let (sql, _, warnings) = block_on(plan(&settings)).map_err(|e| match e {
        Ok(problems) => problems,
        Err(e) => vec![format!(
            "the database couldn't be asked about the statement ({})",
            e.message
        )],
    })?;
    let mut values = Map::new();
    values.insert("sql".into(), json!(sql));
    Ok((values, warnings))
}

/// The pre-flight check: the database answers (else retryable), and the
/// settings still make the configured statement, which prepares.
pub fn preflight(launch_args: &Json) -> (Vec<Problem>, Vec<String>) {
    let settings = match Form::parse(launch_args).and_then(Form::check) {
        Ok(s) => s,
        Err(e) => return (e.into_iter().map(Problem::permanent).collect(), vec![]),
    };
    match block_on(plan(&settings)) {
        Err(Err(e)) => (vec![problem("the database", &e)], vec![]),
        Err(Ok(p)) => (p.into_iter().map(Problem::permanent).collect(), vec![]),
        Ok((sql, _, _)) if settings.sql.as_ref().is_some_and(|s| *s != sql) => (
            vec![Problem::permanent(
                "the table changed since the node was configured: configure it again",
            )],
            vec![],
        ),
        Ok(_) => (vec![], vec![]),
    }
}

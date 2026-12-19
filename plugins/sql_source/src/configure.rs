//! The configurator: the query described against the database → the out
//! schema (the rows' fields). The pre-flight check: the database answers,
//! and the query still prepares and gives the configured schema.

use crate::engine::Plan;
use crate::settings::{Form, Settings};
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin_kit::configurator::{Problem, schema_value};
use flwrs_plugin_kit::sql::SqlError;
use flwrs_plugin_kit::sql::args::{block_on, problem};
use flwrs_plugin_kit::sql::db::Database;
use serde_json::{Map, Value as Json};

pub type Answer = Result<(Map<String, Json>, Vec<String>), Vec<String>>;

/// The out schema and warnings. `Err(Ok(problems))`: the settings are
/// wrong; `Err(Err(e))`: the database couldn't be asked.
pub async fn out_schema(
    settings: &Settings,
) -> Result<(SchemaDefinition, Vec<String>), Result<Vec<String>, SqlError>> {
    let credentials = settings.connection.credentials().map_err(Ok)?;
    let db = Database::connect(&settings.connection.connection, &credentials)
        .await
        .map_err(Err)?;
    let described = db
        .describe_sql(&settings.query)
        .await
        .map_err(|e| e.map(|p| p.into_iter().map(|m| format!("query: {m}")).collect()))?;
    let (plan, warnings) = Plan::new(settings, described).map_err(Ok)?;
    Ok((plan.out_schema(), warnings))
}

/// The configured field's value (`out_schema`) and warnings.
pub fn configure(launch_args: &Json) -> Answer {
    let settings = Form::parse(launch_args)?.check()?;
    let (schema, warnings) = block_on(out_schema(&settings)).map_err(|e| match e {
        Ok(problems) => problems,
        Err(e) => vec![format!(
            "the database couldn't be asked about the query ({}): the out schema comes from it",
            e.message
        )],
    })?;
    let mut values = Map::new();
    values.insert("out_schema".into(), schema_value(&schema));
    Ok((values, warnings))
}

/// The pre-flight check: the database answers (else retryable), and the
/// query still gives the configured schema.
pub fn preflight(launch_args: &Json) -> (Vec<Problem>, Vec<String>) {
    let (mut problems, warnings) = query_preflight(launch_args);
    // Where the progress is kept: a database answers, its schema is there
    // or may be made.
    problems.extend(flwrs_plugin_kit::state::node::preflight_args(launch_args));
    (problems, warnings)
}

fn query_preflight(launch_args: &Json) -> (Vec<Problem>, Vec<String>) {
    let settings = match Form::parse(launch_args).and_then(Form::check) {
        Ok(s) => s,
        Err(e) => return (e.into_iter().map(Problem::permanent).collect(), vec![]),
    };
    match block_on(out_schema(&settings)) {
        Err(Err(e)) => (vec![problem("the database", &e)], vec![]),
        Err(Ok(p)) => (p.into_iter().map(Problem::permanent).collect(), vec![]),
        Ok((schema, _)) => match &settings.out_schema {
            Some(configured) => {
                let diff = flwrs_plugin::schema::rules::diff(&schema, configured);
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
            None => (vec![], vec![]),
        },
    }
}

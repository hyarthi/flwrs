//! The configurator: the node's in schema (`in_schema`) from its settings
//! (with a codec, the record's fields: declared, from the format's own
//! schema, a schema registry or an uploaded sample). Also the pre-flight
//! check: the brokers answer, a fixed topic exists.

use crate::schema::in_schema;
use crate::settings::{Form, Settings};
use flwrs_plugin_kit::configurator::{Problem, schema_value};
use flwrs_plugin_kit::kafka::{self, PASSWORD_ENV};
use serde_json::{Map, Value as Json};
use std::path::Path;

/// A configurator's answer: the configured values and warnings, or errors.
pub type Answer = Result<(Map<String, Json>, Vec<String>), Vec<String>>;

fn settings(launch_args: &Json, config_dir: &Path) -> Result<Settings, Vec<String>> {
    Form::parse(launch_args)?.check_in(config_dir, std::env::var(PASSWORD_ENV).ok())
}

/// The configured values (`in_schema`) and warnings for the launch args,
/// with uploads in `config_dir`.
pub fn configure(launch_args: &Json, config_dir: &Path) -> Answer {
    let settings = settings(launch_args, config_dir)?;
    let mut warnings = vec![];
    let schema = in_schema(&settings, config_dir, &mut warnings)?;
    let mut values = Map::new();
    values.insert("in_schema".into(), schema_value(&schema));
    Ok((values, warnings))
}

/// The pre-flight check: unreachable brokers are retryable, a missing fixed
/// topic (topics are never created) permanent.
pub fn preflight(launch_args: &Json, config_dir: &Path) -> (Vec<Problem>, Vec<String>) {
    let settings = match settings(launch_args, config_dir) {
        Ok(s) => s,
        Err(problems) => {
            return (
                problems.into_iter().map(Problem::permanent).collect(),
                vec![],
            );
        }
    };
    let topics: Vec<String> = settings.topic.iter().cloned().collect();
    let problems = kafka::block_on(kafka::preflight(
        &settings.connection,
        "configurator",
        &topics,
        false,
    ));
    (problems, vec![])
}

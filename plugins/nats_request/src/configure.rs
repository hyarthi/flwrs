//! The configurator: the node's in and out schemas (`schemas`) from its
//! settings (the codecs' record fields included), and the pre-flight check.

use crate::schema;
use crate::settings::Form;
use flwrs_plugin_kit::configurator::{Problem, schema_value};
use flwrs_plugin_kit::nats;
use serde_json::{Map, Value as Json, json};
use std::path::Path;

/// A configurator's answer: the configured values and warnings, or errors.
pub type Answer = Result<(Map<String, Json>, Vec<String>), Vec<String>>;

/// The configured values (`schemas`) and warnings, uploads in `dir`.
pub fn configure(launch_args: &Json, dir: &Path) -> Answer {
    let mut args = launch_args.clone();
    if let Some(o) = args.as_object_mut() {
        o.remove("schemas");
    }
    let settings = Form::parse(&args)?.check()?;
    let s = schema::schemas(&settings, dir)?;
    let mut warnings = s.warnings;
    if settings.subject.is_none() && settings.allowed_subjects.is_empty() {
        warnings.push(
            "no subject and no allowed_subjects: every event is refused (set one of them)".into(),
        );
    }
    let mut values = Map::new();
    values.insert(
        "schemas".into(),
        json!({"in": schema_value(&s.input), "out": schema_value(&s.out)}),
    );
    Ok((values, warnings))
}

/// Can the node run now: the settings hold, the schemas are still theirs,
/// and the server answers.
pub fn preflight(launch_args: &Json, dir: &Path) -> (Vec<Problem>, Vec<String>) {
    let settings = match Form::parse(launch_args).and_then(|f| f.check()) {
        Ok(s) => s,
        Err(e) => return (e.into_iter().map(Problem::permanent).collect(), vec![]),
    };
    let mut problems = vec![];
    match (schema::schemas(&settings, dir), &settings.schemas) {
        (Err(e), _) => problems.extend(e.into_iter().map(Problem::permanent)),
        (Ok(s), Some((input, out))) => {
            let mut diff = flwrs_plugin::schema::rules::diff(input, &s.input);
            diff.extend(flwrs_plugin::schema::rules::diff(out, &s.out));
            if !diff.is_empty() {
                problems.push(Problem::permanent(format!(
                    "schemas don't fit the settings (configure the node again): {}",
                    diff.join("; ")
                )));
            }
        }
        (Ok(_), None) => problems.push(Problem::permanent(
            "schemas are missing: the node isn't configured",
        )),
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => return (vec![Problem::retryable(e.to_string())], vec![]),
    };
    if let Err(p) = runtime.block_on(nats::preflight_connect(&settings.connection, dir)) {
        problems.push(p);
    }
    (problems, vec![])
}

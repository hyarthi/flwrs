//! The configurator: the node's in schema (`in_schema`) from its settings
//! (the codec's record fields included), and the pre-flight check.

use crate::schema;
use crate::settings::{Form, Mode};
use flwrs_plugin_kit::configurator::{Problem, schema_value};
use flwrs_plugin_kit::nats;
use serde_json::{Map, Value as Json};
use std::path::Path;

/// A configurator's answer: the configured values and warnings, or errors.
pub type Answer = Result<(Map<String, Json>, Vec<String>), Vec<String>>;

/// The configured values (`in_schema`) and warnings, uploads in `dir`.
pub fn configure(launch_args: &Json, dir: &Path) -> Answer {
    let mut args = launch_args.clone();
    if let Some(o) = args.as_object_mut() {
        o.remove("in_schema");
    }
    let settings = Form::parse(&args)?.check()?;
    let (input, _, mut warnings) = schema::schemas(&settings, dir)?;
    if settings.mode.has_subject()
        && settings.subject.is_none()
        && settings.allowed_subjects.is_empty()
    {
        warnings.push(
            "no subject and no allowed_subjects: every event is refused (set one of them)".into(),
        );
    }
    let mut values = Map::new();
    values.insert("in_schema".into(), schema_value(&input));
    Ok((values, warnings))
}

/// Can the node run now: the settings hold, the in schema is still theirs,
/// the server answers, and the bucket (or the expected stream) is there.
pub fn preflight(launch_args: &Json, dir: &Path) -> (Vec<Problem>, Vec<String>) {
    let settings = match Form::parse(launch_args).and_then(|f| f.check()) {
        Ok(s) => s,
        Err(e) => return (e.into_iter().map(Problem::permanent).collect(), vec![]),
    };
    let mut problems = vec![];
    match (schema::schemas(&settings, dir), &settings.in_schema) {
        (Err(e), _) => problems.extend(e.into_iter().map(Problem::permanent)),
        (Ok((expected, _, _)), Some(configured)) => {
            let diff = flwrs_plugin::schema::rules::diff(configured, &expected);
            if !diff.is_empty() {
                problems.push(Problem::permanent(format!(
                    "in_schema doesn't fit the settings (configure the node again): {}",
                    diff.join("; ")
                )));
            }
        }
        (Ok(_), None) => problems.push(Problem::permanent(
            "in_schema is missing: the node isn't configured",
        )),
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => return (vec![Problem::retryable(e.to_string())], vec![]),
    };
    problems.extend(runtime.block_on(async {
        let (_, js) = match nats::preflight_connect(&settings.connection, dir).await {
            Ok(c) => c,
            Err(p) => return vec![p],
        };
        let bucket = settings.bucket.clone().unwrap_or_default();
        let found = match settings.mode {
            Mode::Kv => {
                nats::check_stream(&js, &format!("KV_{bucket}"), &format!("bucket {bucket}")).await
            }
            Mode::Object => {
                nats::check_stream(
                    &js,
                    &format!("OBJ_{bucket}"),
                    &format!("object store {bucket}"),
                )
                .await
            }
            Mode::Jetstream => match &settings.expected_stream {
                Some(s) => nats::check_stream(&js, s, &format!("stream {s}")).await,
                None => None,
            },
            _ => None,
        };
        found.into_iter().collect::<Vec<_>>()
    }));
    (problems, vec![])
}

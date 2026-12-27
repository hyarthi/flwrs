//! The configurator: the node's out schema (`out_schema`) from its settings
//! (the codec's record fields included), and the pre-flight check.

use crate::schema;
use crate::settings::{Form, Mode};
use flwrs_plugin_kit::configurator::{Problem, schema_value};
use flwrs_plugin_kit::nats;
use serde_json::{Map, Value as Json};
use std::path::Path;

/// A configurator's answer: the configured values and warnings, or errors.
pub type Answer = Result<(Map<String, Json>, Vec<String>), Vec<String>>;

/// The node id isn't known here: a durable consumer's default name doesn't
/// change the schema.
const NODE: &str = "node";

/// The configured values (`out_schema`) and warnings, uploads in `dir`.
pub fn configure(launch_args: &Json, dir: &Path) -> Answer {
    let mut args = launch_args.clone();
    if let Some(o) = args.as_object_mut() {
        o.remove("out_schema");
    }
    let settings = Form::parse(&args)?.check(NODE)?;
    let (out, warnings) = schema::out_schema(&settings, dir)?;
    let mut values = Map::new();
    values.insert("out_schema".into(), schema_value(&out));
    Ok((values, warnings))
}

/// Can the node run now: the settings hold, the out schema is still theirs,
/// the server answers, what it reads is there, and so is a watch's state
/// database.
pub fn preflight(launch_args: &Json, dir: &Path) -> (Vec<Problem>, Vec<String>) {
    let settings = match Form::parse(launch_args).and_then(|f| f.check(NODE)) {
        Ok(s) => s,
        Err(e) => return (e.into_iter().map(Problem::permanent).collect(), vec![]),
    };
    let mut problems = vec![];
    match (schema::out_schema(&settings, dir), &settings.out_schema) {
        (Err(e), _) => problems.extend(e.into_iter().map(Problem::permanent)),
        (Ok((expected, _)), Some(configured)) => {
            let diff = flwrs_plugin::schema::rules::diff(configured, &expected);
            if !diff.is_empty() {
                problems.push(Problem::permanent(format!(
                    "out_schema doesn't fit the settings (configure the node again): {}",
                    diff.join("; ")
                )));
            }
        }
        (Ok(_), None) => problems.push(Problem::permanent(
            "out_schema is missing: the node isn't configured",
        )),
    }
    // Where a watch's place is kept: a database answers, its schema is
    // there or may be made.
    problems.extend(flwrs_plugin_kit::state::node::preflight_args(launch_args));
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
        let found = match &settings.mode {
            Mode::Core { .. } => None,
            Mode::JetStream(s) => match nats::check_stream(&js, &s.stream, &format!("stream {}", s.stream)).await {
                Some(p) => Some(p),
                None if s.bind => {
                    let name = s.consumer.clone().unwrap_or_default();
                    match js.get_consumer_from_stream::<nats::async_nats::jetstream::consumer::pull::Config, _, _>(&name, &s.stream).await {
                        Ok(_) => None,
                        Err(e) => Some(Problem::permanent(format!("consumer {name} (bind): {e}"))),
                    }
                }
                None => None,
            },
            Mode::Kv { bucket, .. } => {
                nats::check_stream(&js, &format!("KV_{bucket}"), &format!("bucket {bucket}")).await
            }
            Mode::Object { bucket, .. } => {
                nats::check_stream(&js, &format!("OBJ_{bucket}"), &format!("object store {bucket}"))
                    .await
            }
        };
        found.into_iter().collect::<Vec<_>>()
    }));
    (problems, vec![])
}

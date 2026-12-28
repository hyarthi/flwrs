use clap::Parser;
use flwrs_file_source::engine::Engine;
use flwrs_file_source::plugin::FileSource;
use flwrs_file_source::settings::{Args, Form, Read};
use flwrs_file_source::state::{self, State};
use flwrs_plugin::source::runner::{SourceRunner, SourceRunnerConfig};
use flwrs_plugin_kit::state::node::NodeStore;
use flwrs_plugin_kit::storage::LocationConfig;
use std::path::Path;
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};

fn main() -> ExitCode {
    let args = Args::parse();
    // A state kept by the server or a database is waited for on the
    // runtime (block_in_place): it needs a second thread.
    let blocks = args
        .form()
        .and_then(|f| Form::parse(&f))
        .is_ok_and(|f| f.state.blocks());
    let threads = match blocks {
        true => Some(args.bootstrap.threads.unwrap_or(0).max(2)),
        false => args.bootstrap.threads,
    };
    match flwrs_plugin::rt::runtime(threads) {
        Ok(runtime) => runtime.block_on(run(args)),
        Err(e) => {
            eprintln!("Failed to start the runtime: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The engine from the settings, and the node's state store (`server`,
/// `database`); every problem.
fn engine(args: &Args) -> Result<(Engine, Option<Arc<NodeStore>>), Vec<String>> {
    let settings = args
        .form()
        .and_then(|f| Form::parse(&f))
        .and_then(Form::check)?;
    // The records' fields, as the configurator set them in the out schema.
    let record = match (&settings.read, &settings.out_schema) {
        (Read::Records { .. }, None) => {
            return Err(vec![
                "--out-schema is missing: the node isn't configured (its configurator sets it)"
                    .into(),
            ]);
        }
        (_, Some(out)) => out
            .fields
            .iter()
            .find(|f| f.key == "record")
            .map(|f| f.object_fields.clone()),
        (_, None) => None,
    };
    flwrs_plugin_kit::storage::args::check_reservations(
        &settings.location,
        settings.reservations.as_deref().unwrap_or_default(),
    )
    .map_err(|e| vec![e])?;
    // A folder in the node's own folder is made; one elsewhere must exist.
    if let LocationConfig::Local { root, .. } = &settings.location
        && Path::new(root).is_relative()
    {
        std::fs::create_dir_all(root).map_err(|e| vec![format!("location: {root}: {e}")])?;
    }
    let secrets = args.location_args.secrets()?;
    let location = settings
        .location
        .open_with(Path::new("."), &secrets)
        .map_err(|e| vec![format!("location: {e}")])?;
    let node = settings
        .state
        .open(&args.bootstrap.id, &args.state_db.credentials()?)
        .map_err(|e| vec![e])?;
    let state = match &node {
        Some(node) => State::node(node.clone()),
        None => State::open(Path::new(state::FILE)).map_err(|e| vec![e])?,
    };
    let engine = Engine::new(settings.clone(), location, state, record);
    if let Some(out) = &settings.out_schema {
        let diff = flwrs_plugin::schema::rules::diff(out, engine.out_schema());
        if !diff.is_empty() {
            return Err(vec![format!(
                "--out-schema doesn't fit the settings (configure the node again): {}",
                diff.join("; ")
            )]);
        }
    }
    Ok((engine, node))
}

async fn run(args: Args) -> ExitCode {
    let (engine, node) = match engine(&args) {
        Ok(e) => e,
        Err(problems) => {
            for problem in problems {
                eprintln!("{problem}");
            }
            return ExitCode::from(2);
        }
    };
    let config = SourceRunnerConfig {
        plugin_id: args.bootstrap.id.clone(),
        log_level: args.bootstrap.log_level(),
        hub_connection: args.bootstrap.connection(),
    };
    if let Some(node) = &node {
        log::info!("progress kept in {}", node.describe());
    }
    // On several hosts at once, each reads its slots' share of the files.
    let slots = flwrs_plugin::plugin::slots::Slots::new();
    let source = FileSource {
        engine: engine.with_slots(slots.clone()),
        sink: OnceLock::new(),
        node,
        slots,
    };
    let mut runner = match SourceRunner::initialize(source, config).await {
        Ok(runner) => runner,
        Err(err) => {
            eprintln!("Failed to initialize the source runner: {err}");
            return ExitCode::FAILURE;
        }
    };
    match runner.run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            log::error!("Plugin stopped with an error: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Keeps the package files (`manifest.json`, `schema/launch_args.json`) in
/// sync with the code.
#[cfg(test)]
mod package_tests {
    use clap::CommandFactory;
    use flwrs_file_source::settings::{Args, Form};
    use flwrs_plugin::cli::Bootstrap;
    use std::collections::BTreeSet;

    fn json(path: &str) -> serde_json::Value {
        let text =
            std::fs::read_to_string(format!("{}/{path}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn manifest_matches_the_crate() {
        let manifest = json("manifest.json");
        assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(manifest["type"], "SOURCE");
        assert_eq!(
            manifest["executable"],
            format!("bin/{}", env!("CARGO_PKG_NAME"))
        );
        assert_eq!(
            manifest["configurator"]["executable"],
            "bin/flwrs-file-source-config"
        );
        assert_eq!(
            manifest["configurator"]["fields"],
            serde_json::json!(["out_schema", "reservations"])
        );
    }

    /// The state's parts are the kit's (`FLWRS_UPDATE=1` rewrites them), and
    /// the manifest says where each backend keeps the node's progress.
    #[test]
    fn state_parts_are_the_kits() {
        flwrs_plugin_kit::state::node::check_schema_file(std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/schema/launch_args.json"
        )));
        assert_eq!(
            json("manifest.json")["state"],
            flwrs_plugin_kit::state::node::manifest_state(false)
        );
    }

    /// The location's parts are the kit's (`FLWRS_UPDATE=1` rewrites them).
    #[test]
    fn location_parts_are_the_kits() {
        flwrs_plugin_kit::storage::args::check_schema_file(std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/schema/launch_args.json"
        )));
    }

    #[test]
    fn launch_args_schema_matches_the_cli() {
        use flwrs_plugin::package::{LaunchSpec, Manifest};
        let manifest: Manifest = serde_json::from_value(json("manifest.json")).unwrap();
        let schema = json("schema/launch_args.json");
        let (spec, report) = LaunchSpec::new(&manifest, Some(&schema));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        let from_schema: BTreeSet<String> = spec
            .fields()
            .filter(|f| f.via != flwrs_plugin::package::Via::Env)
            .map(|f| f.target.clone())
            .collect();
        let from_cli: BTreeSet<String> = Args::command()
            .get_arguments()
            .filter_map(|a| a.get_long().map(str::to_string))
            .filter(|l| !Bootstrap::NAMES.contains(&l.as_str()))
            .collect();
        assert_eq!(from_schema, from_cli);
    }

    /// `binary_as` is the kit's setting.
    #[test]
    fn binary_as_is_the_kits() {
        assert_eq!(
            json("schema/launch_args.json")["properties"]["binary_as"],
            flwrs_plugin_kit::binary::BinaryAs::schema_property()
        );
    }

    /// Settings the schema accepts are parsed back by the plugin, and the
    /// test settings fit the schema.
    #[test]
    fn settings_round_trip() {
        use clap::Parser;
        use flwrs_plugin::package::{ConfigContent, LaunchSpec, Manifest};
        use serde_json::json;
        let manifest: Manifest = serde_json::from_value(json("manifest.json")).unwrap();
        let schema = json("schema/launch_args.json");
        let validator = jsonschema::validator_for(&schema).unwrap();
        for file in [
            "audit", "records", "lines", "sample", "unknown", "s3", "blob",
        ] {
            let args = json(&format!("tests/trellis/{file}.json"));
            assert!(
                validator.is_valid(&args),
                "{file}: {:?}",
                validator
                    .iter_errors(&args)
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
            );
        }
        let args = json!({
            "location": {"type": "local", "root": "/data/in", "follow_links": true},
            "recursive": true, "include": ["**/*.csv"], "exclude": ["tmp/**"],
            "trigger": "cron", "cron": "*/5 * * * *", "timezone": "Europe/Berlin",
            "emit": "changes", "min_age": "5s", "read": "records", "format": "csv",
            "csv": {"delimiter": ";"}, "records_path": "", "max_document_bytes": 1000,
            "record_schema": {"fields": [{"key": "a", "type": "STRING"}]},
            "after": "move", "move_to": "done", "run_end": true, "on_error": "emit",
            "max_in_flight": 10
        });
        assert!(validator.is_valid(&args));
        let (spec, _) = LaunchSpec::new(&manifest, Some(&schema));
        let dir = tempfile::tempdir().unwrap();
        let plan = spec.plan(&args, dir.path()).unwrap();
        for file in &plan.files {
            let ConfigContent::Data(bytes) = &file.content else {
                panic!()
            };
            std::fs::write(dir.path().join(&file.name), bytes).unwrap();
        }
        let mut argv = vec![
            "file-source".to_string(),
            "--id".into(),
            "n".into(),
            "--port".into(),
            "1".into(),
        ];
        argv.extend(plan.argv);
        let form = Args::try_parse_from(argv).unwrap().form().unwrap();
        let mut expected = args.clone();
        expected["records_path"] = json!("");
        assert_eq!(form, expected);
        Form::parse(&form).unwrap().check().unwrap();
    }
}

use clap::Parser;
use flwrs_file_sink::engine::{Engine, SPOOL};
use flwrs_file_sink::plugin::FileSink;
use flwrs_file_sink::settings::{Args, Form};
use flwrs_plugin::sink::runner::{SinkRunner, SinkRunnerConfig};
use flwrs_plugin_kit::storage::LocationConfig;
use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args = Args::parse();
    match flwrs_plugin::rt::runtime(args.bootstrap.threads) {
        Ok(runtime) => runtime.block_on(run(args)),
        Err(e) => {
            eprintln!("Failed to start the runtime: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The plugin from the settings; every problem.
fn plugin(args: &Args) -> Result<FileSink, Vec<String>> {
    let settings = args
        .form()
        .and_then(|f| Form::parse(&f))
        .and_then(Form::check)?;
    let Some(in_schema) = settings.in_schema.clone() else {
        return Err(vec![
            "--in-schema is missing: the node isn't configured (its configurator sets it)".into(),
        ]);
    };
    // The schema the configurator worked out from these settings now.
    let expected =
        flwrs_file_sink::configure::in_schema(&settings, Path::new("config"), &mut vec![]).ok();
    if let Some(expected) = &expected {
        let diff = flwrs_plugin::schema::rules::diff(expected, &in_schema);
        if !diff.is_empty() {
            return Err(vec![format!(
                "--in-schema doesn't fit the settings (configure the node again): {}",
                diff.join("; ")
            )]);
        }
    }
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
    let engine = Engine::new(
        settings,
        location,
        args.bootstrap.id.clone(),
        in_schema.fields.clone(),
        SPOOL.into(),
    )
    .map_err(|e| vec![e])?;
    Ok(FileSink::new(engine, in_schema))
}

async fn run(args: Args) -> ExitCode {
    let plugin = match plugin(&args) {
        Ok(p) => p,
        Err(problems) => {
            for problem in problems {
                eprintln!("{problem}");
            }
            return ExitCode::from(2);
        }
    };
    let config = SinkRunnerConfig::new(
        args.bootstrap.id.clone(),
        args.bootstrap.log_level(),
        args.bootstrap.connection(),
    );
    let mut runner = match SinkRunner::initialize(plugin, config).await {
        Ok(runner) => runner,
        Err(err) => {
            eprintln!("Failed to initialize the sink runner: {err}");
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
    use flwrs_file_sink::settings::{Args, Form};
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
        assert_eq!(manifest["type"], "SINK");
        assert_eq!(
            manifest["executable"],
            format!("bin/{}", env!("CARGO_PKG_NAME"))
        );
        assert_eq!(
            manifest["configurator"]["executable"],
            "bin/flwrs-file-sink-config"
        );
        assert_eq!(
            manifest["configurator"]["fields"],
            serde_json::json!(["in_schema", "reservations"])
        );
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

    /// The location's parts are the kit's (`FLWRS_UPDATE=1` rewrites them).
    #[test]
    fn location_parts_are_the_kits() {
        flwrs_plugin_kit::storage::args::check_schema_file(std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/schema/launch_args.json"
        )));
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
            "audit",
            "per_event",
            "batch",
            "sample",
            "unknown",
            "s3",
            "blob",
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
            "location": {"type": "local", "root": "/data/out"},
            "path": "{device}/{time:%Y/%m/%d}/{ulid}.csv", "mode": "batch", "write": "record",
            "format": "csv", "csv": {"delimiter": ";"}, "if_exists": "unique",
            "record_schema": {"fields": [{"key": "device", "type": "STRING"}]},
            "max_records": 100, "max_bytes": 1000, "max_age": "30s", "timezone": "Europe/Berlin"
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
            "file-sink".to_string(),
            "--id".into(),
            "n".into(),
            "--port".into(),
            "1".into(),
        ];
        argv.extend(plan.argv);
        let form = Args::try_parse_from(argv).unwrap().form().unwrap();
        assert_eq!(form, args);
        Form::parse(&form).unwrap().check().unwrap();
    }
}

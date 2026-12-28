use clap::Parser;
use flwrs_file_ops::engine::{Engine, STAGING, clean_staging};
use flwrs_file_ops::plugin::FileOps;
use flwrs_file_ops::settings::{Args, Form};
use flwrs_plugin::transform::runner::{TransformRunner, TransformRunnerConfig};
use flwrs_plugin_kit::storage::LocationConfig;
use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args = Args::parse();
    // Steps block in place on the runtime: it needs a second thread.
    match flwrs_plugin::rt::runtime(args.bootstrap.threads.map(|n| n.max(2))) {
        Ok(runtime) => runtime.block_on(run(args)),
        Err(e) => {
            eprintln!("Failed to start the runtime: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The plugin from the settings; every problem.
fn plugin(args: &Args) -> Result<FileOps, Vec<String>> {
    let settings = args
        .form()
        .and_then(|f| Form::parse(&f))
        .and_then(Form::check)?;
    let Some((input, output)) = settings.schemas.clone() else {
        return Err(vec![
            "--schemas is missing: the node isn't configured (its configurator sets them)".into(),
        ]);
    };
    // The configured schemas must still be what the settings give.
    let (_, expected) = flwrs_file_ops::configure::schemas(&settings)?;
    let diff = flwrs_plugin::schema::rules::diff(&expected, &output);
    if !diff.is_empty() {
        return Err(vec![format!(
            "--schemas: configured for other settings ({}): configure the node again",
            diff.join("; ")
        )]);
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
    // The node's folder is the working directory.
    let location = settings
        .location
        .open_with(Path::new("."), &secrets)
        .map_err(|e| vec![format!("location: {e}")])?;
    clean_staging(Path::new(STAGING));
    let engine = Engine::new(
        location,
        settings,
        output.clone(),
        args.bootstrap.id.clone(),
    );
    Ok(FileOps {
        engine,
        input,
        output,
    })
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
    log::info!("file operations on {}", plugin.engine.describe());
    let config = TransformRunnerConfig::new(
        args.bootstrap.id.clone(),
        args.bootstrap.log_level(),
        args.bootstrap.connection(),
    );
    let mut runner = match TransformRunner::initialize(plugin, config).await {
        Ok(runner) => runner,
        Err(err) => {
            eprintln!("Failed to initialize the transform runner: {err}");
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
    use clap::{CommandFactory, Parser};
    use flwrs_file_ops::settings::{Args, Form};
    use flwrs_plugin::cli::Bootstrap;
    use flwrs_plugin::package::{ConfigContent, LaunchSpec, Manifest, Via};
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
        assert_eq!(manifest["type"], "TRANSFORM");
        assert_eq!(
            manifest["executable"],
            format!("bin/{}", env!("CARGO_PKG_NAME"))
        );
        assert_eq!(
            manifest["configurator"]["executable"],
            "bin/flwrs-file-ops-config"
        );
        assert_eq!(
            manifest["configurator"]["fields"],
            serde_json::json!(["schemas", "reservations"])
        );
    }

    #[test]
    fn launch_args_schema_matches_the_cli() {
        let manifest: Manifest = serde_json::from_value(json("manifest.json")).unwrap();
        let schema = json("schema/launch_args.json");
        let (spec, report) = LaunchSpec::new(&manifest, Some(&schema));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        let from_schema: BTreeSet<String> = spec
            .fields()
            .filter(|f| f.via != Via::Env)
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

    /// The test settings are valid, configure, are planned like the server
    /// plans them and parsed back by the plugin.
    #[test]
    fn settings_round_trip() {
        let manifest: Manifest = serde_json::from_value(json("manifest.json")).unwrap();
        let schema = json("schema/launch_args.json");
        let validator = jsonschema::validator_for(&schema).unwrap();
        for file in ["ops", "s3", "blob"] {
            // The tests' variables, filled in.
            let text = std::fs::read_to_string(format!(
                "{}/tests/trellis/{file}.json",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap()
            .replace("${dir}", "files")
            .replace("${endpoint}", "http://127.0.0.1:9000")
            .replace("${secret}", "s");
            let mut args: serde_json::Value = serde_json::from_str(&text).unwrap();
            let (values, _) = flwrs_file_ops::configure::configure(&args)
                .unwrap_or_else(|e| panic!("{file}: {e:?}"));
            for (k, v) in values {
                args[k] = v;
            }
            assert!(
                validator.is_valid(&args),
                "{file}: {:?}",
                validator
                    .iter_errors(&args)
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
            );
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
                "file-ops".to_string(),
                "--id".into(),
                "n".into(),
                "--port".into(),
                "1".into(),
            ];
            argv.extend(plan.argv);
            let form = Args::try_parse_from(argv).unwrap().form().unwrap();
            let settings = Form::parse(&form).unwrap().check().unwrap();
            assert!(settings.schemas.is_some(), "{file}");
        }
    }
}

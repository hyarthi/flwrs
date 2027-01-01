use clap::Parser;
use flwrs_plugin::transform::runner::{TransformRunner, TransformRunnerConfig};
use flwrs_validate::engine::Engine;
use flwrs_validate::plugin::Validate;
use flwrs_validate::settings::{Args, Form};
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

async fn run(args: Args) -> ExitCode {
    let engine = args
        .form()
        .and_then(|form| Form::parse(&form))
        .and_then(Form::check)
        .and_then(|s| match s.schemas.clone() {
            Some((input, output)) => Engine::new(&s, output.clone())
                .map(|e| (e, input, output))
                .map_err(|e| vec![e]),
            None => Err(vec![
                "--schemas is missing: the node isn't configured (its configurator sets them)"
                    .into(),
            ]),
        });
    let (engine, input, output) = match engine {
        Ok(e) => e,
        Err(problems) => {
            for problem in problems {
                eprintln!("{problem}");
            }
            return ExitCode::from(2);
        }
    };
    let config = TransformRunnerConfig::new(
        args.bootstrap.id.clone(),
        args.bootstrap.log_level(),
        args.bootstrap.connection(),
    )
    .with_max_concurrent(args.bootstrap.threads.unwrap_or(1));
    let plugin = Validate {
        engine: engine.into(),
        input,
        output,
    };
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

/// Keeps the package files (`manifest.json`, `schema/launch_args.json`,
/// `templates/`) in sync with the code.
#[cfg(test)]
mod package_tests {
    use clap::CommandFactory;
    use flwrs_plugin::cli::Bootstrap;
    use flwrs_validate::settings::Args;
    use std::collections::BTreeSet;

    fn text(path: &str) -> String {
        std::fs::read_to_string(format!("{}/{path}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    fn json(path: &str) -> serde_json::Value {
        serde_json::from_str(&text(path)).unwrap()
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
            "bin/flwrs-validate-config"
        );
        assert_eq!(
            manifest["configurator"]["fields"],
            serde_json::json!(["schemas"])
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
        let from_schema: BTreeSet<String> = spec.fields().map(|f| f.target.clone()).collect();
        let from_cli: BTreeSet<String> = Args::command()
            .get_arguments()
            .filter_map(|a| a.get_long().map(str::to_string))
            .filter(|l| !Bootstrap::NAMES.contains(&l.as_str()))
            .collect();
        assert_eq!(from_schema, from_cli);
    }

    /// The editor's template configures as it is, and settings planned like
    /// the server plans them are parsed back by the plugin.
    #[test]
    fn the_template_configures_and_round_trips() {
        use clap::Parser;
        use flwrs_plugin::package::{ConfigContent, LaunchSpec, Manifest};
        use flwrs_validate::settings::Form;
        use serde_json::json;
        let manifest: Manifest = serde_json::from_value(json("manifest.json")).unwrap();
        let schema = json("schema/launch_args.json");
        let validator = jsonschema::validator_for(&schema).unwrap();
        let mut args = json!({
            "schema": text("templates/schema.yaml"),
            "on_invalid": "annotate", "valid_field": "ok", "max_errors": 3, "ignore_formats": true
        });
        assert!(validator.is_valid(&args));
        let (configured, warnings) = flwrs_validate::configure::configure(&args).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let fields: Vec<_> = configured["schemas"]["in"]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["key"].as_str().unwrap())
            .collect();
        assert_eq!(fields, ["device", "temp", "unit"]);
        args["schemas"] = configured["schemas"].clone();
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
            "validate".to_string(),
            "--id".into(),
            "n".into(),
            "--port".into(),
            "1".into(),
        ];
        argv.extend(plan.argv);
        let form = Args::try_parse_from(argv).unwrap().form().unwrap();
        let settings = Form::parse(&form).unwrap().check().unwrap();
        assert_eq!(settings.valid_field, "ok");
        assert_eq!(settings.max_errors, 3);
        assert!(!settings.check_formats);
        assert_eq!(settings.schema["required"], json!(["device", "temp"]));
        // The schema as an object (written as JSON) reads the same.
        args["schema"] = settings.schema.clone();
        let plan = spec.plan(&args, dir.path()).unwrap();
        for file in &plan.files {
            let ConfigContent::Data(bytes) = &file.content else {
                panic!()
            };
            std::fs::write(dir.path().join(&file.name), bytes).unwrap();
        }
        let mut argv = vec![
            "validate".to_string(),
            "--id".into(),
            "n".into(),
            "--port".into(),
            "1".into(),
        ];
        argv.extend(plan.argv);
        let form = Args::try_parse_from(argv).unwrap().form().unwrap();
        let again = Form::parse(&form).unwrap().check().unwrap();
        assert_eq!(again.schema, settings.schema);
    }
}

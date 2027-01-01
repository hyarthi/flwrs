use clap::Parser;
use flwrs_codec::engine::Engine;
use flwrs_codec::plugin::Codec;
use flwrs_codec::settings::{Args, Form};
use flwrs_plugin::transform::runner::{TransformRunner, TransformRunnerConfig};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args = Args::parse();
    // Blob reads and writes (and registry calls) wait in place: at least
    // two threads, so the connection's other work goes on meanwhile.
    let threads = args.bootstrap.threads.map(|n| if n == 1 { 2 } else { n });
    match flwrs_plugin::rt::runtime(threads) {
        Ok(runtime) => runtime.block_on(run(args)),
        Err(e) => {
            eprintln!("Failed to start the runtime: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> ExitCode {
    let settings = args
        .form()
        .and_then(|form| Form::parse(&form))
        .and_then(Form::check)
        .and_then(|s| match s.schemas.clone() {
            Some(schemas) => Ok((s, schemas)),
            None => Err(vec![
                "--schemas is missing: the node isn't configured (its configurator sets them)"
                    .into(),
            ]),
        });
    let (settings, (input, output)) = match settings {
        Ok(s) => s,
        Err(problems) => {
            for problem in problems {
                eprintln!("{problem}");
            }
            return ExitCode::from(2);
        }
    };
    let engine = match Engine::new(settings, &input, output.clone()) {
        Ok(engine) => engine,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let config = TransformRunnerConfig::new(
        args.bootstrap.id.clone(),
        args.bootstrap.log_level(),
        args.bootstrap.connection(),
    )
    .with_max_concurrent(args.bootstrap.threads.unwrap_or(1));
    let codec = Codec {
        engine: engine.into(),
        input,
        output,
    };
    let mut runner = match TransformRunner::initialize(codec, config).await {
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
    use clap::CommandFactory;
    use flwrs_codec::settings::Args;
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
        assert_eq!(manifest["type"], "TRANSFORM");
        assert_eq!(
            manifest["executable"],
            format!("bin/{}", env!("CARGO_PKG_NAME"))
        );
        assert_eq!(
            manifest["configurator"]["executable"],
            "bin/flwrs-codec-config"
        );
        assert_eq!(
            manifest["configurator"]["fields"],
            serde_json::json!(["schemas"])
        );
    }

    /// The flags the server passes are the CLI's; the package is valid
    /// manifest v2.
    #[test]
    fn launch_args_schema_matches_the_cli() {
        use flwrs_plugin::package::{LaunchSpec, Manifest};
        let manifest: Manifest = serde_json::from_value(json("manifest.json")).unwrap();
        let schema = json("schema/launch_args.json");
        let (spec, report) = LaunchSpec::new(&manifest, Some(&schema));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        // The registry's secret comes from the environment, not a flag.
        let from_schema: BTreeSet<String> = spec
            .fields()
            .filter(|f| f.via != flwrs_plugin::package::Via::Env)
            .map(|f| f.target.clone())
            .collect();
        let env: Vec<String> = spec
            .fields()
            .filter(|f| f.via == flwrs_plugin::package::Via::Env)
            .map(|f| f.target.clone())
            .collect();
        assert_eq!(env, [flwrs_codec::settings::REGISTRY_SECRET_ENV]);
        let from_cli: BTreeSet<String> = Args::command()
            .get_arguments()
            .filter_map(|a| a.get_long().map(str::to_string))
            .filter(|l| !Bootstrap::NAMES.contains(&l.as_str()))
            .collect();
        assert_eq!(from_schema, from_cli);
    }

    /// `binary_as` is the kit's property (with its place in the form).
    #[test]
    fn binary_as_is_the_kits() {
        let mut property = json("schema/launch_args.json")["properties"]["binary_as"].clone();
        property.as_object_mut().unwrap().remove("x-flwrs-order");
        assert_eq!(
            property,
            flwrs_plugin_kit::binary::BinaryAs::schema_property()
        );
    }

    /// Settings valid by the schema are planned like the server plans them,
    /// parsed back by the plugin, and configured.
    #[test]
    fn launch_args_schema_agrees_with_the_settings() {
        use clap::Parser;
        use flwrs_codec::settings::Form;
        use flwrs_plugin::package::{ConfigContent, LaunchSpec, Manifest};
        let manifest: Manifest = serde_json::from_value(json("manifest.json")).unwrap();
        let schema = json("schema/launch_args.json");
        let validator = jsonschema::validator_for(&schema).unwrap();
        let mut args = serde_json::json!({
            "mode": "decode", "format": "csv", "records": "split", "input": "body",
            "as_text": true, "csv": {"delimiter": ";", "trim": true},
            "record_schema": {"fields": [{"key": "a", "type": "I64"}]},
            "keep": {"fields": [{"key": "topic", "type": "STRING"}]},
            "validate": {"type": "object"}, "on_error": "emit", "error_field": "problem",
            "max_records": 50, "binary_as": "bytes"
        });
        assert!(
            validator.is_valid(&args),
            "{:?}",
            validator
                .iter_errors(&args)
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
        );
        let dir = tempfile::tempdir().unwrap();
        let (configured, _) = flwrs_codec::configure::configure(&args, dir.path()).unwrap();
        args["schemas"] = configured["schemas"].clone();
        assert!(validator.is_valid(&args));
        let (spec, _) = LaunchSpec::new(&manifest, Some(&schema));
        let plan = spec.plan(&args, dir.path()).unwrap();
        for file in &plan.files {
            let ConfigContent::Data(bytes) = &file.content else {
                panic!()
            };
            std::fs::write(dir.path().join(&file.name), bytes).unwrap();
        }
        let mut argv = vec![
            "codec".to_string(),
            "--id".into(),
            "n".into(),
            "--port".into(),
            "1".into(),
        ];
        argv.extend(plan.argv);
        let form = Args::try_parse_from(argv).unwrap().form().unwrap();
        let settings = Form::parse(&form).unwrap().check().unwrap();
        assert_eq!(settings.max_records, 50);
        assert_eq!(settings.error_field, "problem");
        assert!(settings.schemas.is_some());
        for (key, bad) in [
            ("format", serde_json::json!("toml")),
            ("records", serde_json::json!("many")),
            ("max_records", serde_json::json!(0)),
            ("csv", serde_json::json!({"delimiter": ";;"})),
            ("xml", serde_json::json!({"unknown": 1})),
            ("binary_as", serde_json::json!("file")),
        ] {
            let mut bad_args = args.clone();
            bad_args[key] = bad;
            assert!(!validator.is_valid(&bad_args), "{key}");
        }
    }
}

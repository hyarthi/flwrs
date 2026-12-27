use clap::Parser;
use flwrs_nats_request::engine::Engine;
use flwrs_nats_request::plugin::NatsRequest;
use flwrs_nats_request::schema;
use flwrs_nats_request::settings::{Args, Form};
use flwrs_plugin::transform::runner::{TransformRunner, TransformRunnerConfig};
use flwrs_plugin_kit::nats::{Secrets, Start};
use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args = Args::parse();
    // Requests block in place on the runtime: it needs a second thread.
    match flwrs_plugin::rt::runtime(Some(args.bootstrap.threads.unwrap_or(2).max(2))) {
        Ok(runtime) => runtime.block_on(run(args)),
        Err(e) => {
            eprintln!("Failed to start the runtime: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The transform from the settings; every problem.
async fn transform(args: &Args) -> Result<NatsRequest, Vec<String>> {
    let settings = args
        .form()
        .and_then(|f| Form::parse(&f))
        .and_then(|f| f.check())?;
    let dir = Path::new(".");
    let schemas = schema::schemas(&settings, dir)?;
    if let Some((input, out)) = &settings.schemas {
        let mut diff = flwrs_plugin::schema::rules::diff(input, &schemas.input);
        diff.extend(flwrs_plugin::schema::rules::diff(out, &schemas.out));
        if !diff.is_empty() {
            return Err(vec![format!(
                "--schemas don't fit the settings (configure the node again): {}",
                diff.join("; ")
            )]);
        }
    }
    // Connected in the background: requests are refused for now (retryable)
    // until the server answers.
    let client = settings
        .connection
        .connect(
            dir,
            &Secrets::from_env(),
            &format!("flwrs-nats-request-{}", args.bootstrap.id),
            Start::Background,
        )
        .await
        .map_err(|e| vec![e])?;
    let engine = Engine::new(settings, &schemas, dir, client)?;
    Ok(NatsRequest {
        engine,
        input: schemas.input,
        output: schemas.out,
    })
}

async fn run(args: Args) -> ExitCode {
    let transform = match transform(&args).await {
        Ok(t) => t,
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
    );
    let mut runner = match TransformRunner::initialize(transform, config).await {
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
    use flwrs_nats_request::settings::{Args, Form};
    use flwrs_plugin::cli::Bootstrap;
    use flwrs_plugin::package::{LaunchSpec, Manifest, Via};
    use std::collections::BTreeSet;
    use std::path::Path;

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
            "bin/flwrs-nats-request-config"
        );
        assert_eq!(
            manifest["configurator"]["fields"],
            serde_json::json!(["schemas"])
        );
    }

    /// The connection's and the codec's parts are the kit's
    /// (`FLWRS_UPDATE=1` rewrites them).
    #[test]
    fn nats_parts_are_the_kits() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        flwrs_plugin_kit::nats::parts::check_schema_file(
            &dir.join("schema/launch_args.json"),
            &dir.join("../codec/schema/launch_args.json"),
            &["codec", "request_codec"],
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
        let env: BTreeSet<(&str, bool)> = spec
            .fields()
            .filter(|f| f.via == Via::Env)
            .map(|f| (f.target.as_str(), f.secret))
            .collect();
        assert_eq!(
            env,
            BTreeSet::from([
                ("NATS_TOKEN", true),
                ("NATS_PASSWORD", true),
                ("NATS_NKEY_SEED", true),
                ("CODEC_REGISTRY_SECRET", true)
            ])
        );
    }

    /// Settings the schema accepts are parsed back by the plugin, and the
    /// test settings fit the schema.
    #[test]
    fn settings_round_trip() {
        use clap::Parser;
        use flwrs_plugin::package::ConfigContent;
        use serde_json::json;
        let manifest: Manifest = serde_json::from_value(json("manifest.json")).unwrap();
        let schema = json("schema/launch_args.json");
        let validator = jsonschema::validator_for(&schema).unwrap();
        let valid = |args: &serde_json::Value| {
            let errors: Vec<String> = validator.iter_errors(args).map(|e| e.to_string()).collect();
            assert!(errors.is_empty(), "{args}: {errors:?}");
        };
        for entry in
            std::fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/trellis")).unwrap()
        {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "json") {
                valid(&serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap());
            }
        }
        let args = json!({
            "url": "nats://a:4222", "token": "t",
            "subject": "svc.lookup", "allowed_subjects": ["svc.*"],
            "headers": {"x-source": "flwrs"}, "request_timeout_ms": 1500,
            "keep": {"fields": [{"key": "id", "type": "U64"}]},
            "on_error": "emit", "error_field": "err",
            "codec": {"format": "json"}, "request_codec": {"format": "json"}
        });
        valid(&args);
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
            "nats-request".to_string(),
            "--id".into(),
            "n".into(),
            "--port".into(),
            "1".into(),
        ];
        argv.extend(plan.argv);
        let form = Args::try_parse_from(argv).unwrap().form().unwrap();
        for (key, value) in args.as_object().unwrap() {
            if key == "token" {
                continue; // an env secret
            }
            assert_eq!(&form[key], value, "{key}");
        }
        Form::parse(&form).unwrap().check().unwrap();
    }
}

use clap::Parser;
use flwrs_crypto::engine::Engine;
use flwrs_crypto::plugin::Crypto;
use flwrs_crypto::settings::{Args, Form};
use flwrs_plugin::transform::runner::{TransformRunner, TransformRunnerConfig};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args = Args::parse();
    // Blobs are read and made in place (`block_in_place`): at least two
    // threads.
    match flwrs_plugin::rt::runtime(args.bootstrap.threads.map(|n| if n == 1 { 2 } else { n })) {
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
            Some((input, output)) => Engine::new(s, output.clone()).map(|e| (e, input, output)),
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
    let plugin = Crypto {
        engine: engine.into(),
        input,
        output,
        blobs: flwrs_crypto::blobs::Hub(Default::default()),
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

/// Keeps the package files (`manifest.json`, `schema/launch_args.json`) in
/// sync with the code.
#[cfg(test)]
mod package_tests {
    use clap::CommandFactory;
    use flwrs_crypto::settings::Args;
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
            "bin/flwrs-crypto-config"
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
        let from_schema: BTreeSet<String> = spec.fields().map(|f| f.target.clone()).collect();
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
    /// parsed back by the plugin, configured and run; settings it refuses
    /// the schema refuses too.
    #[test]
    fn launch_args_schema_agrees_with_the_settings() {
        use clap::Parser;
        use flwrs_crypto::settings::Form;
        use flwrs_plugin::package::{ConfigContent, LaunchSpec, Manifest};
        use serde_json::json;
        let manifest: Manifest = serde_json::from_value(json("manifest.json")).unwrap();
        let schema = json("schema/launch_args.json");
        let validator = jsonschema::validator_for(&schema).unwrap();
        let errors = |v: &serde_json::Value| {
            validator
                .iter_errors(v)
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
        };
        let mut args = json!({
            "in_schema": {"fields": [{"key": "data", "type": "BYTES"}, {"key": "id", "type": "STRING"}]},
            "steps": [
                {"op": "verify", "message": [{"field": "id"}, {"text": "."}, {"field": "data"}],
                 "signature": "id", "prefix": "v1=", "on_invalid": "flag", "output": "ok"},
                {"op": "hash", "input": ".", "output": "h", "algorithm": "xxh64", "encoding": "number"},
                {"op": "hmac", "input": "data", "key": "a", "encoding": "base64url"},
                {"op": "compress", "input": "data", "algorithm": "brotli", "level": 9},
                {"op": "encrypt", "input": "data", "key": "b", "aad": [{"field": "id"}], "algorithm": "chacha20_poly1305"},
                {"op": "decrypt", "input": "data", "output": "plain", "keys": ["b"], "algorithm": "chacha20_poly1305", "aad": [{"field": "id"}]},
                {"op": "decompress", "input": "plain", "algorithm": "brotli", "as_text": true},
                {"op": "encode", "input": "data", "encoding": "hex"},
                {"op": "decode", "input": "data", "output": "raw", "encoding": "hex"}
            ],
            "keys": {"a": "secret", "b": {"hex": "11".repeat(32)}},
            "on_error": "emit", "error_field": "problem", "max_output_bytes": 4096,
            "binary_as": "blob"
        });
        assert!(validator.is_valid(&args), "{:?}", errors(&args));
        let (configured, _) = flwrs_crypto::configure::configure(&args).unwrap();
        args["schemas"] = configured["schemas"].clone();
        assert!(validator.is_valid(&args), "{:?}", errors(&args));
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
            "crypto".to_string(),
            "--id".into(),
            "n".into(),
            "--port".into(),
            "1".into(),
        ];
        argv.extend(plan.argv);
        let form = Args::try_parse_from(argv).unwrap().form().unwrap();
        let settings = Form::parse(&form).unwrap().check().unwrap();
        assert_eq!(settings.max_output_bytes, 4096);
        assert_eq!(settings.binary_as, flwrs_plugin_kit::binary::BinaryAs::Blob);
        assert_eq!(settings.steps.len(), 9);
        assert_eq!(settings.keys.as_ref().unwrap().0.len(), 2);
        let output = settings.schemas.clone().unwrap().1;
        flwrs_crypto::engine::Engine::new(settings, output).unwrap();
        for (key, bad) in [
            ("steps", json!([])),
            ("steps", json!([{"op": "sign", "input": "data"}])),
            (
                "steps",
                json!([{"op": "hash", "input": "data", "key": "k"}]),
            ),
            (
                "steps",
                json!([{"op": "encode", "input": "data", "encoding": "bytes"}]),
            ),
            ("on_error", json!("retry")),
            ("binary_as", json!("file")),
            ("max_output_bytes", json!(0)),
            ("keys", json!({"k": {"base64": "AA", "hex": "00"}})),
        ] {
            let mut wrong = args.clone();
            wrong[key] = bad.clone();
            assert!(!validator.is_valid(&wrong), "{key} = {bad}");
            let refused = Form::parse(&wrong).and_then(Form::check);
            assert!(refused.is_err(), "{key} = {bad}");
        }
    }
}

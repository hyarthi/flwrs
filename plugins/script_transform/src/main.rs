use clap::Parser;
use flwrs_plugin::transform::runner::{TransformRunner, TransformRunnerConfig};
use flwrs_script_transform::config::Args;
use flwrs_script_transform::engine::Engine;
use flwrs_script_transform::plugin::ScriptTransform;
use flwrs_script_transform::store::{self, Backend, Store};
use std::path::Path;
use std::process::ExitCode;

/// The state file, in the working directory: the node's own folder.
const STATE_FILE: &str = "state.db";

fn main() -> ExitCode {
    let args = Args::parse();
    let settings = match args.settings() {
        Ok(settings) => settings,
        Err(problems) => {
            for problem in problems {
                eprintln!("{problem}");
            }
            return ExitCode::from(2);
        }
    };
    // `--threads` (optional, from the server) sizes the runtime; a state
    // store the plugin waits on needs a second thread (block_in_place).
    let threads = match settings.state.backend {
        Backend::Local => args.bootstrap.threads,
        _ => args.bootstrap.threads.map(|n| n.max(2)),
    };
    match flwrs_plugin::rt::runtime(threads) {
        Ok(runtime) => runtime.block_on(run(args, settings)),
        Err(e) => {
            eprintln!("Failed to start the runtime: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args, settings: flwrs_script_transform::config::Settings) -> ExitCode {
    if let Err(e) = store::check_database(&settings.state, &args.state_db).await {
        eprintln!("{e}");
        return ExitCode::from(2);
    }
    let node = match store::open_node(&settings.state, &args.bootstrap.id, &args.state_db) {
        Ok(node) => node,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let engine = Store::open_for(Path::new(STATE_FILE), settings.state.clone(), node.clone())
        .and_then(|store| {
            Engine::new(
                &settings.script,
                settings.output.clone(),
                settings.limits,
                store,
            )
        });
    let engine = match engine {
        Ok(engine) => engine,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let transform = ScriptTransform {
        engine,
        input: settings.input,
        output: settings.output,
        on_error: settings.on_error,
        node,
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
    use flwrs_plugin::cli::Bootstrap;
    use flwrs_script_transform::config::Args;
    use std::collections::BTreeSet;

    fn read(path: &str) -> String {
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/").to_string() + path)
            .unwrap()
    }

    fn json(path: &str) -> serde_json::Value {
        serde_json::from_str(&read(path)).unwrap()
    }

    /// The templates the editor offers (`x-flwrs-template`) fit the settings
    /// schema, and the script runs on the schemas' events as it is.
    #[test]
    fn the_templates_work_together() {
        use flwrs_plugin::schema::rules::parse_json;
        use flwrs_script_transform::engine::Engine;
        use flwrs_script_transform::store::{StateSettings, Store};
        use flwrs_types::value::Value;

        let schemas = json("templates/schemas.json");
        let script = read("templates/script.lua");
        let args = serde_json::json!({"schemas": schemas, "script": script});
        let schema = json("schema/launch_args.json");
        assert_eq!(
            schema["properties"]["schemas"]["x-flwrs-template"],
            "templates/schemas.json"
        );
        assert_eq!(
            schema["properties"]["script"]["x-flwrs-template"],
            "templates/script.lua"
        );
        let validator = jsonschema::validator_for(&schema).unwrap();
        let errors: Vec<_> = validator
            .iter_errors(&args)
            .map(|e| e.to_string())
            .collect();
        assert!(errors.is_empty(), "{errors:?}");

        let output = parse_json(&schemas["out"].to_string()).unwrap();
        let mut engine = Engine::new(
            &script,
            output,
            Default::default(),
            Store::memory(StateSettings::default()).unwrap(),
        )
        .unwrap();
        let reading = Value::Object(vec![
            ("device".into(), Value::String("d1".into())),
            ("temp_c".into(), Value::F64(35.0)),
        ])
        .into_payload()
        .unwrap();
        engine.process(&reading, None).unwrap();
        let out = engine.process(&reading, None).unwrap();
        let out = Value::from_payload(&out[0]);
        let text = format!("{out:?}");
        assert!(
            text.contains("95") && text.contains("Bool(true)") && text.contains("U64(2)"),
            "{text}"
        );
    }

    #[test]
    fn state_parts_match_the_kit() {
        use flwrs_plugin_kit::state::node;
        node::check_schema_file(std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/schema/launch_args.json"
        )));
        assert_eq!(json("manifest.json")["state"], node::manifest_state(false));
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
    }

    /// The flags the server passes (by the schema's delivery rules) are the
    /// CLI's, and the package is valid manifest v2.
    #[test]
    fn launch_args_schema_matches_the_cli() {
        use flwrs_plugin::package::{LaunchSpec, Manifest, Via};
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
        let env: Vec<(&str, bool)> = spec
            .fields()
            .filter(|f| f.via == Via::Env)
            .map(|f| (f.target.as_str(), f.secret))
            .collect();
        assert_eq!(env, [(flwrs_plugin_kit::state::node::PASSWORD_ENV, true)]);
        let from_cli: BTreeSet<String> = Args::command()
            .get_arguments()
            .filter_map(|a| a.get_long().map(str::to_string))
            .filter(|l| !Bootstrap::NAMES.contains(&l.as_str()))
            .collect();
        assert_eq!(from_schema, from_cli);
        let on_error: Vec<&str> = schema["properties"]["on_error"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(on_error, ["nack", "nack_retry", "drop"]);
    }

    /// Settings valid by the schema run: planned like the server, then parsed.
    #[test]
    fn launch_args_schema_agrees_with_the_cli() {
        use clap::Parser;
        use flwrs_plugin::package::{ConfigContent, LaunchSpec, Manifest};
        let manifest: Manifest = serde_json::from_value(json("manifest.json")).unwrap();
        let schema = json("schema/launch_args.json");
        let validator = jsonschema::validator_for(&schema).unwrap();
        let args = serde_json::json!({
            "schemas": {"in": {"fields": [{"key": "x", "type": "I64"}]},
                        "out": {"fields": [{"key": "y", "type": "I64"}]}},
            "script": "return { y = payload.x * 2 }",
            "limits": {"timeout_ms": 200},
            "state": {"backend": "local", "max_keys": 10, "sync": "full"},
            "on_error": "drop"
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
            "script".to_string(),
            "--id".into(),
            "n".into(),
            "--port".into(),
            "1".into(),
        ];
        argv.extend(plan.argv);
        let settings = Args::try_parse_from(argv).unwrap().settings().unwrap();
        assert_eq!(settings.limits.timeout.as_millis(), 200);
        assert_eq!(settings.state.max_keys, 10);
        assert_eq!(
            settings.state.backend,
            flwrs_script_transform::store::Backend::Local
        );
        // A database backend: its settings and the TLS files reach the CLI.
        let args = serde_json::json!({
            "schemas": {"in": {"fields": []}, "out": {"fields": []}},
            "script": "return nil",
            "state": {"backend": "database", "database": {
                "connection": {"type": "postgres", "url": "postgres://u@h/db"},
                "schema": "flwrs_nodes", "create_schema": false}},
            "state_tls_ca": "ca.pem"
        });
        assert!(
            validator.is_valid(&args),
            "{:?}",
            validator
                .iter_errors(&args)
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
        );
        let plan = spec.plan(&args, dir.path()).unwrap();
        for file in &plan.files {
            if let ConfigContent::Data(bytes) = &file.content {
                std::fs::write(dir.path().join(&file.name), bytes).unwrap();
            }
        }
        let mut argv = vec![
            "script".to_string(),
            "--id".into(),
            "n".into(),
            "--port".into(),
            "1".into(),
        ];
        argv.extend(plan.argv);
        let parsed = Args::try_parse_from(argv).unwrap();
        assert!(parsed.state_db.state_tls_ca.is_some());
        let settings = parsed.settings().unwrap();
        assert_eq!(
            settings.state.backend,
            flwrs_script_transform::store::Backend::Database
        );
        assert!(!settings.state.database.unwrap().create_schema);
        for bad in [
            serde_json::json!({"script": "x"}),
            serde_json::json!({"schemas": {"in": {}, "out": {}}, "script": "x", "on_error": "ignore"}),
            serde_json::json!({"schemas": {"in": {}, "out": {}}, "script": "x", "limits": {"timeout_ms": 0}}),
            serde_json::json!({"schemas": {"in": {}, "out": {}}, "script": "x", "state": {"sync": "sometimes"}}),
            serde_json::json!({"schemas": {"in": {}, "out": {}}, "script": "x", "state": {"backend": "nope"}}),
        ] {
            assert!(!validator.is_valid(&bad), "{bad}");
        }
    }
}

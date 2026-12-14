use clap::Parser;
use flwrs_plugin::transform::runner::{TransformRunner, TransformRunnerConfig};
use flwrs_plugin_kit::sql::db::Database;
use flwrs_sql_transform::engine::Engine;
use flwrs_sql_transform::plugin::SqlTransform;
use flwrs_sql_transform::settings::{Args, Form};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args = Args::parse();
    // Statements block in place on the runtime: it needs a second thread.
    match flwrs_plugin::rt::runtime(Some(args.bootstrap.threads.unwrap_or(2).max(2))) {
        Ok(runtime) => runtime.block_on(run(args)),
        Err(e) => {
            eprintln!("Failed to start the runtime: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> ExitCode {
    let ready = args
        .form()
        .and_then(|form| Form::parse(&form))
        .and_then(Form::check)
        .and_then(|s| {
            let Some((input, output)) = s.schemas.clone() else {
                return Err(vec![
                    "--schemas is missing: the node isn't configured (its configurator sets them)"
                        .into(),
                ]);
            };
            if !flwrs_plugin::schema::rules::diff(&s.in_schema, &input).is_empty() {
                return Err(vec![
                    "--schemas: configured for another in_schema: configure the node again".into(),
                ]);
            }
            let credentials = s.connection.credentials()?;
            // Connected when the first event needs it: the plugin starts while
            // the database is down, and its events are retried meanwhile.
            let db = Database::new(&s.connection.connection, &credentials)
                .map_err(|e| vec![e.message])?;
            Ok((Engine::new(db, s, output.clone()), input, output))
        });
    let (engine, input, output) = match ready {
        Ok(r) => r,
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
    log::info!("sql transform on {}", engine.describe());
    let plugin = SqlTransform {
        engine,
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

/// Keeps the package files (`manifest.json`, `schema/launch_args.json`) in
/// sync with the code.
#[cfg(test)]
mod package_tests {
    use clap::{CommandFactory, Parser};
    use flwrs_plugin::cli::Bootstrap;
    use flwrs_plugin::package::{ConfigContent, LaunchSpec, Manifest, Via};
    use flwrs_sql_transform::settings::{Args, Form};
    use serde_json::json;
    use std::collections::BTreeSet;

    fn path(p: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(p)
    }

    fn json(p: &str) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path(p)).unwrap()).unwrap()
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
            "bin/flwrs-sql-transform-config"
        );
        assert_eq!(manifest["configurator"]["fields"], json!(["schemas"]));
    }

    #[test]
    fn launch_args_schema_has_the_kits_parts() {
        flwrs_plugin_kit::sql::args::check_schema_file(&path("schema/launch_args.json"));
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
        let env: Vec<(&str, bool)> = spec
            .fields()
            .filter(|f| f.via == Via::Env)
            .map(|f| (f.target.as_str(), f.secret))
            .collect();
        assert_eq!(env, [(flwrs_plugin_kit::sql::PASSWORD_ENV, true)]);
        let from_cli: BTreeSet<String> = Args::command()
            .get_arguments()
            .filter_map(|a| a.get_long().map(str::to_string))
            .filter(|l| !Bootstrap::NAMES.contains(&l.as_str()))
            .collect();
        assert_eq!(from_schema, from_cli);
    }

    /// Settings planned like the server plans them are parsed back by the
    /// plugin, and the schema refuses what the plugin refuses.
    #[test]
    fn settings_round_trip() {
        let manifest: Manifest = serde_json::from_value(json("manifest.json")).unwrap();
        let schema = json("schema/launch_args.json");
        let validator = jsonschema::validator_for(&schema).unwrap();
        let args = json!({
            "connection": {"type": "postgres", "url": "postgres://flwrs@db/app", "statement_timeout_ms": 5000},
            "password": "hunter2",
            "query": "SELECT name, site FROM devices WHERE id = :device",
            "result": "first",
            "output": "device_info",
            "on_empty": "drop",
            "in_schema": json("templates/in_schema.json"),
            "schemas": {"in": {"fields": []}, "out": {"fields": []}},
        });
        assert!(
            validator.is_valid(&args),
            "{:?}",
            validator
                .iter_errors(&args)
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
        );
        let (spec, _) = LaunchSpec::new(&manifest, Some(&schema));
        let dir = tempfile::tempdir().unwrap();
        let plan = spec.plan(&args, dir.path()).unwrap();
        assert_eq!(
            plan.env,
            [("SQL_PASSWORD".to_string(), "hunter2".to_string())]
        );
        for file in &plan.files {
            let ConfigContent::Data(bytes) = &file.content else {
                panic!()
            };
            std::fs::write(dir.path().join(&file.name), bytes).unwrap();
        }
        let mut argv = vec![
            "t".to_string(),
            "--id".into(),
            "n".into(),
            "--port".into(),
            "1".into(),
        ];
        argv.extend(plan.argv);
        let form = Args::try_parse_from(argv).unwrap().form().unwrap();
        let settings = Form::parse(&form).unwrap().check().unwrap();
        assert_eq!(settings.output.as_deref(), Some("device_info"));
        assert!(settings.schemas.is_some());
        for (key, bad) in [
            ("result", json!("many")),
            ("connection", json!({"type": "mysql", "url": "x"})),
        ] {
            let mut a = args.clone();
            a[key] = bad;
            assert!(!validator.is_valid(&a), "{a}");
        }
    }
}

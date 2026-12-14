use clap::Parser;
use flwrs_plugin::sink::runner::{SinkRunner, SinkRunnerConfig};
use flwrs_plugin_kit::sql::db::Database;
use flwrs_sql_sink::engine::Engine;
use flwrs_sql_sink::plugin::SqlSink;
use flwrs_sql_sink::settings::{Args, Form, Target};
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
    let ready = args
        .form()
        .and_then(|form| Form::parse(&form))
        .and_then(Form::check)
        .and_then(|s| {
            let Some(sql) = s.sql.clone() else {
                return Err(vec![
                    "--sql is missing: the node isn't configured (its configurator sets it)".into(),
                ]);
            };
            if let Target::Statement(statement) = &s.target
                && *statement != sql
            {
                return Err(vec![
                    "--sql: configured for another statement: configure the node again".into(),
                ]);
            }
            let credentials = s.connection.credentials()?;
            // Connected when the first event needs it: the plugin starts while
            // the database is down, and its events are retried meanwhile.
            let db = Database::new(&s.connection.connection, &credentials)
                .map_err(|e| vec![e.message])?;
            Ok((Engine::new(db, &s, sql), s))
        });
    let (engine, settings) = match ready {
        Ok(r) => r,
        Err(problems) => {
            for problem in problems {
                eprintln!("{problem}");
            }
            return ExitCode::from(2);
        }
    };
    log::info!("sql sink on {}", engine.describe());
    let window = settings.batch_size.max(1);
    let (jobs, queue) = tokio::sync::mpsc::channel(window);
    let writer = tokio::spawn(engine.run(queue));
    let config = SinkRunnerConfig::new(
        args.bootstrap.id.clone(),
        args.bootstrap.log_level(),
        args.bootstrap.connection(),
    )
    .with_max_unacked(u32::try_from(window).unwrap_or(u32::MAX))
    .with_max_concurrent(window);
    let plugin = SqlSink {
        jobs,
        input: settings.in_schema,
    };
    let mut runner = match SinkRunner::initialize(plugin, config).await {
        Ok(runner) => runner,
        Err(err) => {
            eprintln!("Failed to initialize the sink runner: {err}");
            return ExitCode::FAILURE;
        }
    };
    let result = runner.run().await;
    drop(runner);
    let _ = writer.await;
    match result {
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
    use flwrs_sql_sink::settings::{Args, Form, Op, Target};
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
        assert_eq!(manifest["type"], "SINK");
        assert_eq!(
            manifest["executable"],
            format!("bin/{}", env!("CARGO_PKG_NAME"))
        );
        assert_eq!(
            manifest["configurator"]["executable"],
            "bin/flwrs-sql-sink-config"
        );
        assert_eq!(manifest["configurator"]["fields"], json!(["sql"]));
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
            "connection": {"type": "postgres", "url": "postgres://flwrs@db/app"},
            "password": "hunter2",
            "table": "app.readings",
            "op": "upsert",
            "keys": ["id"],
            "columns": {"id": "@event_id", "device": "device", "value": "value"},
            "batch_size": 50,
            "in_schema": json("templates/in_schema.json"),
            "sql": "INSERT INTO …",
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
            "s".to_string(),
            "--id".into(),
            "n".into(),
            "--port".into(),
            "1".into(),
        ];
        argv.extend(plan.argv);
        let form = Args::try_parse_from(argv).unwrap().form().unwrap();
        let settings = Form::parse(&form).unwrap().check().unwrap();
        assert!(matches!(
            settings.target,
            Target::Table { op: Op::Upsert, .. }
        ));
        assert_eq!(settings.batch_size, 50);
        assert_eq!(settings.sql.as_deref(), Some("INSERT INTO …"));
        for (key, bad) in [("op", json!("merge")), ("batch_size", json!(0))] {
            let mut a = args.clone();
            a[key] = bad;
            assert!(!validator.is_valid(&a), "{a}");
        }
    }
}

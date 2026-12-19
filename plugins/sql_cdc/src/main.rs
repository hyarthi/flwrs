use clap::Parser;
use flwrs_plugin::source::runner::{SourceRunner, SourceRunnerConfig};
use flwrs_plugin_kit::sql::mysql::Mysql;
use flwrs_plugin_kit::sql::postgres::Postgres;
use flwrs_plugin_kit::sql::postgres::cdc::Replication;
use flwrs_sql_cdc::engine::{CheckpointStore, Engine, STATE_FILE, Source};
use flwrs_sql_cdc::plugin::SqlCdc;
use flwrs_sql_cdc::settings::{Args, Form, Server, default_server_id, default_slot};
use std::process::ExitCode;
use std::sync::OnceLock;

fn main() -> ExitCode {
    let args = Args::parse();
    // A checkpoint kept by the server or a database is waited for on the
    // runtime (block_in_place): it needs a second thread.
    let blocks = args
        .form()
        .and_then(|f| Form::parse(&f))
        .and_then(Form::check)
        .is_ok_and(|s| s.state.blocks());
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

async fn run(args: Args) -> ExitCode {
    let ready = args
        .form()
        .and_then(|form| Form::parse(&form))
        .and_then(Form::check)
        .and_then(|s| {
            let Some(out) = s.out_schema.clone() else {
                return Err(vec![
                    "--out-schema is missing: the node isn't configured (its configurator sets it)"
                        .into(),
                ]);
            };
            let credentials = s.connection.credentials()?;
            let node = s
                .state
                .open(&args.bootstrap.id, &args.state_db.credentials()?)
                .map_err(|e| vec![e])?;
            let store = match &node {
                Some(node) => CheckpointStore::Node(node.clone()),
                None => CheckpointStore::File(STATE_FILE.into()),
            };
            // Connected when a run needs it: the plugin starts while the
            // database is down, and its runs are retried meanwhile.
            let source = match &s.server {
                Server::Postgres(config) => Source::Postgres {
                    pg: Postgres::new(config, &credentials).map_err(|e| vec![e.message])?,
                    replication: Replication::new(config, &credentials)
                        .map_err(|e| vec![e.message])?,
                    slot: s
                        .slot
                        .clone()
                        .unwrap_or_else(|| default_slot(&args.bootstrap.id)),
                    state: store,
                },
                Server::Mysql(config) => Source::Mysql {
                    my: Mysql::new(config, &credentials).map_err(|e| vec![e.message])?,
                    server_id: s
                        .server_id
                        .unwrap_or_else(|| default_server_id(&args.bootstrap.id)),
                    state: store,
                },
            };
            Ok((Engine::new(source, s, out), node))
        });
    let (engine, node) = match ready {
        Ok(r) => r,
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
    log::info!("sql cdc on {}", engine.describe());
    let plugin = SqlCdc {
        engine,
        sink: OnceLock::new(),
        node,
    };
    let mut runner = match SourceRunner::initialize(plugin, config).await {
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
    use clap::{CommandFactory, Parser};
    use flwrs_plugin::cli::Bootstrap;
    use flwrs_plugin::package::{ConfigContent, LaunchSpec, Manifest, Via};
    use flwrs_sql_cdc::settings::{Args, Form};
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
        assert_eq!(manifest["type"], "SOURCE");
        assert_eq!(
            manifest["executable"],
            format!("bin/{}", env!("CARGO_PKG_NAME"))
        );
        assert_eq!(
            manifest["configurator"]["executable"],
            "bin/flwrs-sql-cdc-config"
        );
        assert_eq!(manifest["configurator"]["fields"], json!(["out_schema"]));
    }

    /// The state's parts are the kit's (`FLWRS_UPDATE=1` rewrites them), and
    /// the manifest says where each backend keeps the node's checkpoint.
    #[test]
    fn state_parts_are_the_kits() {
        flwrs_plugin_kit::state::node::check_schema_file(&path("schema/launch_args.json"));
        assert_eq!(
            json("manifest.json")["state"],
            flwrs_plugin_kit::state::node::manifest_state(false)
        );
    }

    #[test]
    fn launch_args_schema_has_the_kits_parts() {
        flwrs_plugin_kit::sql::args::check_schema_file_for(
            &path("schema/launch_args.json"),
            &["postgres", "mysql"],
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
        let env: Vec<(&str, bool)> = spec
            .fields()
            .filter(|f| f.via == Via::Env)
            .map(|f| (f.target.as_str(), f.secret))
            .collect();
        assert_eq!(
            env,
            [
                (flwrs_plugin_kit::sql::PASSWORD_ENV, true),
                (flwrs_plugin_kit::state::node::PASSWORD_ENV, true)
            ]
        );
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
            "publication": "orders",
            "tables": ["public.orders", "items"],
            "slot": "orders_feed",
            "operations": ["insert", "update"],
            "max_in_flight": 64,
            "out_schema": {"fields": []},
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
        assert_eq!(settings.tables, ["public.orders", "items"]);
        assert_eq!(settings.slot.as_deref(), Some("orders_feed"));
        assert_eq!(settings.operations.len(), 2);
        assert_eq!(settings.max_in_flight, 64);
        for (key, bad) in [
            ("operations", json!(["upsert"])),
            ("publication", json!("Orders")),
            ("slot", json!("a-b")),
        ] {
            let mut a = args.clone();
            a[key] = bad;
            assert!(!validator.is_valid(&a), "{a}");
        }
    }
}

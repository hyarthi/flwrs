use clap::Parser;
use flwrs_plugin::source::runner::{SourceRunner, SourceRunnerConfig};
use flwrs_plugin_kit::sql::db::Database;
use flwrs_sql_source::engine::Engine;
use flwrs_sql_source::plugin::SqlSource;
use flwrs_sql_source::settings::{Args, Emit, Form};
use flwrs_sql_source::state::{FILE, State};
use std::process::ExitCode;
use std::sync::OnceLock;

fn main() -> ExitCode {
    let args = Args::parse();
    // A state kept by the server or a database is waited for on the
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
    // On several hosts at once, each emits its slots' share of the rows.
    let slots = flwrs_plugin::plugin::slots::Slots::new();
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
            // What the rows mean: when it changes, the state starts over.
            let basis = serde_json::json!({
                "query": s.query,
                "emit": match &s.emit {
                    Emit::All => serde_json::json!("all"),
                    Emit::New { column, .. } => serde_json::json!({"new": column}),
                    Emit::Changes { key } => serde_json::json!({"changes": key}),
                },
            })
            .to_string();
            let node = s
                .state
                .open(&args.bootstrap.id, &args.state_db.credentials()?)
                .map_err(|e| vec![e])?;
            let state = match &node {
                Some(node) => State::node(node.clone(), &basis),
                None => {
                    // The node's folder is the working directory.
                    let (state, reset) =
                        State::open(std::path::Path::new(FILE), &basis).map_err(|e| vec![e])?;
                    if reset {
                        log::warn!("the query or what it emits changed: starting over");
                    }
                    state
                }
            };
            let credentials = s.connection.credentials()?;
            // Connected when a run needs it: the plugin starts while the
            // database is down, and its runs are retried meanwhile.
            let db = Database::new(&s.connection.connection, &credentials)
                .map_err(|e| vec![e.message])?;
            Ok((
                Engine::new(db, s, out, state).with_slots(slots.clone()),
                node,
            ))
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
    log::info!("sql source on {}", engine.describe());
    if let Some(node) = &node {
        log::info!("progress kept in {}", node.describe());
    }
    let plugin = SqlSource {
        engine,
        sink: OnceLock::new(),
        node,
        slots,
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
    use flwrs_sql_source::settings::{Args, Emit, Form, Trigger};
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
            "bin/flwrs-sql-source-config"
        );
        assert_eq!(manifest["configurator"]["fields"], json!(["out_schema"]));
    }

    #[test]
    fn launch_args_schema_has_the_kits_parts() {
        flwrs_plugin_kit::sql::args::check_schema_file(&path("schema/launch_args.json"));
    }

    /// The state's parts are the kit's (`FLWRS_UPDATE=1` rewrites them), and
    /// the manifest says where each backend keeps the node's progress.
    #[test]
    fn state_parts_are_the_kits() {
        flwrs_plugin_kit::state::node::check_schema_file(&path("schema/launch_args.json"));
        assert_eq!(
            json("manifest.json")["state"],
            flwrs_plugin_kit::state::node::manifest_state(false)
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
            "query": std::fs::read_to_string(path("templates/query.sql")).unwrap(),
            "trigger": "listen",
            "channels": ["orders_changed"],
            "interval": "1m",
            "emit": "new",
            "cursor": "id",
            "cursor_start": 0,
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
        assert!(matches!(
            settings.trigger,
            Trigger::Listen { every: Some(_), .. }
        ));
        assert!(matches!(settings.emit, Emit::New { .. }));
        for (key, bad) in [("emit", json!("some")), ("trigger", json!("watch"))] {
            let mut a = args.clone();
            a[key] = bad;
            assert!(!validator.is_valid(&a), "{a}");
        }
    }
}

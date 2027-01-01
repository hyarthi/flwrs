use clap::Parser;
use flwrs_nats_source::checkpoint::{self, Checkpoint, Store};
use flwrs_nats_source::engine::Engine;
use flwrs_nats_source::plugin::NatsSource;
use flwrs_nats_source::schema;
use flwrs_nats_source::settings::{Args, Form, Mode};
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::source::runner::{SourceRunner, SourceRunnerConfig};
use flwrs_plugin_kit::nats::{self, Secrets, Start};
use flwrs_plugin_kit::state::node::NodeStore;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};

fn main() -> ExitCode {
    let args = Args::parse();
    // `--threads` (optional, from the server) sizes the runtime; a watch's
    // place kept by the server or a database is waited for on the runtime
    // (block_in_place): it needs a second thread.
    let blocks = args
        .form()
        .and_then(|f| Form::parse(&f))
        .and_then(|f| f.check(&args.bootstrap.id))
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

/// The engine from the settings, and the node's state store (`server`,
/// `database`); every problem.
async fn engine(args: &Args) -> Result<(Engine, Option<Arc<NodeStore>>), Vec<String>> {
    let id = &args.bootstrap.id;
    let mut settings = args
        .form()
        .and_then(|f| Form::parse(&f))
        .and_then(|f| f.check(id))?;
    if nats::spread() {
        settings.spread_over(id).map_err(|e| vec![e])?;
        log::info!("on several instances: messages shared between them");
    }
    let dir = Path::new(".");
    let (expected, _) = schema::out_schema(&settings, dir)?;
    let out = match &settings.out_schema {
        Some(configured) => {
            let diff = flwrs_plugin::schema::rules::diff(configured, &expected);
            if !diff.is_empty() {
                return Err(vec![format!(
                    "--out-schema doesn't fit the settings (configure the node again): {}",
                    diff.join("; ")
                )]);
            }
            configured.clone()
        }
        None => expected,
    };
    let codec = match schema::codec_settings(&settings, dir)? {
        Some(c) => {
            let input = SchemaDefinition {
                fields: schema::message_fields(&settings),
            };
            Some(flwrs_codec::engine::Engine::new(c, &input, out.clone()).map_err(|e| vec![e])?)
        }
        None => None,
    };
    let node = settings
        .state
        .open(id, &args.state_db.credentials()?)
        .map_err(|e| vec![e])?;
    let store = match &node {
        Some(node) => Store::Node(node.clone()),
        None => Store::File(PathBuf::from(checkpoint::FILE)),
    };
    let checkpoint = match &settings.mode {
        Mode::Kv { bucket, keys, .. } => {
            Checkpoint::open(store, format!("kv:{bucket}:{}", keys.join(",")))
        }
        Mode::Object { bucket, .. } => Checkpoint::open(store, format!("object:{bucket}")),
        _ => Checkpoint::none(),
    };
    // Connected in the background: the plugin starts while the server is
    // down, and reads once it answers.
    let client = settings
        .connection
        .connect(
            dir,
            &Secrets::from_env(),
            &format!("flwrs-nats-source-{id}"),
            Start::Background,
        )
        .await
        .map_err(|e| vec![e])?;
    Ok((Engine::new(settings, client, out, codec, checkpoint), node))
}

async fn run(args: Args) -> ExitCode {
    let (engine, node) = match engine(&args).await {
        Ok(e) => e,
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
    let source = NatsSource {
        engine,
        sink: OnceLock::new(),
        node,
    };
    let mut runner = match SourceRunner::initialize(source, config).await {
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
    use clap::CommandFactory;
    use flwrs_nats_source::settings::{Args, Form};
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
        assert_eq!(manifest["type"], "SOURCE");
        assert_eq!(
            manifest["executable"],
            format!("bin/{}", env!("CARGO_PKG_NAME"))
        );
        assert_eq!(
            manifest["configurator"]["executable"],
            "bin/flwrs-nats-source-config"
        );
        assert_eq!(
            manifest["configurator"]["fields"],
            serde_json::json!(["out_schema"])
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
            &["codec"],
        );
    }

    /// The state's parts are the kit's (`FLWRS_UPDATE=1` rewrites them), and
    /// the manifest says where each backend keeps a watch's place.
    #[test]
    fn state_parts_are_the_kits() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        flwrs_plugin_kit::state::node::check_schema_file(&dir.join("schema/launch_args.json"));
        // Core and JetStream nodes keep nothing in the node folder (their
        // place is on the NATS server), so a drained node moves losing
        // nothing; a kv / object watch on `local` starts over by `start`.
        let mut state = flwrs_plugin_kit::state::node::manifest_state(true);
        // Only the watches keep any.
        state["when"] = serde_json::json!({"setting": "/mode", "values": ["kv", "object"]});
        assert_eq!(json("manifest.json")["state"], state);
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
                ("CODEC_REGISTRY_SECRET", true),
                (flwrs_plugin_kit::state::node::PASSWORD_ENV, true)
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
        let jetstream = json!({
            "url": "nats://a:4222,nats://b:4222", "user": "u", "tls": "required",
            "mode": "jetstream", "stream": "ORDERS", "consumer": "c1", "bind": false,
            "filter_subjects": ["orders.*", "returns.>"], "deliver": "by_start_sequence",
            "start_sequence": 10, "ack_wait_ms": 5000, "max_deliver": 5, "max_ack_pending": 10,
            "nak_delay_ms": 200, "max_in_flight": 8,
            "codec": {"format": "json", "on_error": "drop"}
        });
        let kv = json!({
            "url": "nats://a:4222", "mode": "kv", "bucket": "config", "keys": ["a.>"],
            "start": "history",
            "state": {"backend": "database", "database": {
                "connection": {"type": "postgres", "url": "postgres://flwrs@db/app"},
                "schema": "nats_state"}},
            "state_password": "hunter2"
        });
        let (spec, _) = LaunchSpec::new(&manifest, Some(&schema));
        for args in [jetstream, kv] {
            valid(&args);
            let dir = tempfile::tempdir().unwrap();
            let plan = spec.plan(&args, dir.path()).unwrap();
            for file in &plan.files {
                let ConfigContent::Data(bytes) = &file.content else {
                    panic!()
                };
                std::fs::write(dir.path().join(&file.name), bytes).unwrap();
            }
            let mut argv = vec![
                "nats-source".to_string(),
                "--id".into(),
                "n".into(),
                "--port".into(),
                "1".into(),
            ];
            argv.extend(plan.argv);
            let form = Args::try_parse_from(argv).unwrap().form().unwrap();
            for (key, value) in args.as_object().unwrap() {
                // The password comes in the environment.
                if key != "state_password" {
                    assert_eq!(&form[key], value, "{key}");
                }
            }
            Form::parse(&form).unwrap().check("n").unwrap();
        }
    }
}

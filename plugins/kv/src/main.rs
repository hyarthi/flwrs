use clap::Parser;
use flwrs_kv::engine::Engine;
use flwrs_kv::plugin::Kv;
use flwrs_kv::settings::{Args, DATABASE_PASSWORD_ENV, Form, PASSWORD_ENV};
use flwrs_plugin::transform::runner::{TransformRunner, TransformRunnerConfig};
use flwrs_plugin_kit::kv::BackendConfig;
use flwrs_plugin_kit::kv::node::{NodeKv, OUTBOX_WINDOW};
use flwrs_plugin_kit::state::node::NodeStore;
use std::process::ExitCode;
use std::sync::Arc;

fn main() -> ExitCode {
    let args = Args::parse();
    // The server and database backends wait on the runtime (block_in_place):
    // it needs a second thread.
    let node_state = args
        .form()
        .and_then(|form| Form::parse(&form))
        .is_ok_and(|f| {
            matches!(
                f.backend,
                BackendConfig::Server {} | BackendConfig::Database(_)
            )
        });
    let threads = match node_state {
        true => args.bootstrap.threads.map(|n| n.max(2)),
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
            let Some((input, output)) = s.schemas.clone() else {
                return Err(vec![
                    "--schemas is missing: the node isn't configured (its configurator sets them)"
                        .into(),
                ]);
            };
            // The configured schemas must still be what the settings give.
            let (_, expected) = flwrs_kv::configure::schemas(&s)?;
            let diff = flwrs_plugin::schema::rules::diff(&expected, &output);
            if !diff.is_empty() {
                return Err(vec![format!(
                    "--schemas: configured for other settings ({}): configure the node again",
                    diff.join("; ")
                )]);
            }
            let node = match &s.backend {
                BackendConfig::Server {} => Some(NodeStore::server(
                    OUTBOX_WINDOW,
                    u64::try_from(s.applied_window.as_millis()).unwrap_or(u64::MAX),
                )),
                BackendConfig::Database(db) => {
                    let credentials =
                        s.database_credentials(std::env::var(DATABASE_PASSWORD_ENV).ok())?;
                    Some(
                        NodeStore::database(db, &credentials, &args.bootstrap.id)
                            .map_err(|e| vec![e])?,
                    )
                }
                _ => None,
            }
            .map(Arc::new);
            let kv: Box<dyn flwrs_plugin_kit::kv::KvBackend> = match &node {
                Some(node) => Box::new(NodeKv::new(node.clone())),
                None => {
                    let auth = s.redis_auth(std::env::var(PASSWORD_ENV).ok())?;
                    // The node's folder is the working directory.
                    s.backend
                        .open(std::path::Path::new("."), auth)
                        .map_err(|e| vec![e.message])?
                }
            };
            Ok((Engine::new(kv, s, output.clone()), input, output, node))
        });
    let (engine, input, output, node) = match ready {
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
    log::info!("kv on {}", engine.describe());
    let plugin = Kv {
        engine,
        input,
        output,
        node,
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
    use clap::{CommandFactory, Parser};
    use flwrs_kv::settings::{Args, Form};
    use flwrs_plugin::cli::Bootstrap;
    use flwrs_plugin::package::{ConfigContent, LaunchSpec, Manifest, Via};
    use serde_json::json;
    use std::collections::BTreeSet;

    fn text(path: &str) -> String {
        std::fs::read_to_string(format!("{}/{path}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    fn json(path: &str) -> serde_json::Value {
        serde_json::from_str(&text(path)).unwrap()
    }

    /// The server and database backends are the kit's; the manifest says
    /// where each backend keeps the node's keys.
    #[test]
    fn node_state_backends_match_the_kit() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/schema/launch_args.json");
        let schema = json("schema/launch_args.json");
        let mut expected = schema.clone();
        let variants = expected["properties"]["backend"]["oneOf"]
            .as_array_mut()
            .unwrap();
        variants.truncate(2);
        variants.extend(flwrs_plugin_kit::kv::node::schema_variants());
        if expected != schema {
            if std::env::var_os("FLWRS_UPDATE").is_some() {
                let text = serde_json::to_string_pretty(&expected).unwrap() + "\n";
                std::fs::write(path, text).unwrap();
            } else {
                panic!("{path}: the node state backends differ from the kit's (FLWRS_UPDATE=1)");
            }
        }
        assert_eq!(
            json("manifest.json")["state"],
            json!({"setting": "/backend/type", "default": "local", "values": {
                "sqlite": "local", "redis": "durable", "server": "server", "database": "durable"}})
        );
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
            "bin/flwrs-kv-config"
        );
        assert_eq!(manifest["configurator"]["fields"], json!(["schemas"]));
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
                (flwrs_kv::settings::DATABASE_PASSWORD_ENV, true),
                (flwrs_kv::settings::PASSWORD_ENV, true)
            ]
        );
        // A SQLite file is reserved (the default one too); a Redis server isn't.
        let claims = |backend: serde_json::Value| -> Vec<String> {
            spec.resource_claims(&serde_json::json!({ "backend": backend }))
                .into_iter()
                .map(|c| c.value)
                .collect()
        };
        assert_eq!(claims(serde_json::json!({"type": "sqlite"})), ["kv.db"]);
        assert_eq!(
            claims(serde_json::json!({"type": "sqlite", "path": "/data/kv.db"})),
            ["/data/kv.db"]
        );
        assert!(claims(serde_json::json!({"type": "redis", "urls": ["redis://h"]})).is_empty());
        let from_cli: BTreeSet<String> = Args::command()
            .get_arguments()
            .filter_map(|a| a.get_long().map(str::to_string))
            .filter(|l| !Bootstrap::NAMES.contains(&l.as_str()))
            .collect();
        assert_eq!(from_schema, from_cli);
    }

    /// The templates configure as they are, settings planned like the
    /// server plans them are parsed back by the plugin, and the settings
    /// the schema accepts are the ones the plugin takes.
    #[test]
    fn templates_configure_and_round_trip() {
        let manifest: Manifest = serde_json::from_value(json("manifest.json")).unwrap();
        let schema = json("schema/launch_args.json");
        let validator = jsonschema::validator_for(&schema).unwrap();
        let mut args = json!({
            "backend": {"type": "redis", "urls": ["rediss://cache:6380/1"], "username": "flwrs", "timeout_ms": 2000},
            "namespace": "plant-1",
            "in_schema": json("templates/in_schema.json"),
            "steps": json("templates/steps.json"),
            "applied_window": "30m",
            "on_stopped": "emit",
            "redis_password": "hunter2",
        });
        assert!(
            validator.is_valid(&args),
            "{:?}",
            validator
                .iter_errors(&args)
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
        );
        let (configured, warnings) = flwrs_kv::configure::configure(&args).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        args["schemas"] = configured["schemas"].clone();
        assert!(validator.is_valid(&args));
        let (spec, _) = LaunchSpec::new(&manifest, Some(&schema));
        let dir = tempfile::tempdir().unwrap();
        let plan = spec.plan(&args, dir.path()).unwrap();
        assert_eq!(
            plan.env,
            [("KV_REDIS_PASSWORD".to_string(), "hunter2".to_string())]
        );
        for file in &plan.files {
            let ConfigContent::Data(bytes) = &file.content else {
                panic!()
            };
            std::fs::write(dir.path().join(&file.name), bytes).unwrap();
        }
        let mut argv = vec![
            "kv".to_string(),
            "--id".into(),
            "n".into(),
            "--port".into(),
            "1".into(),
        ];
        argv.extend(plan.argv);
        let form = Args::try_parse_from(argv).unwrap().form().unwrap();
        let settings = Form::parse(&form).unwrap().check().unwrap();
        assert_eq!(settings.namespace, "plant-1");
        assert_eq!(settings.steps.len(), 3);
        assert!(settings.schemas.is_some());
        // Bad settings the schema refuses too.
        for bad in [
            json!({"op": "nope", "key": "k"}),
            json!({"op": "get", "key": "k", "output": "x", "value": 1}),
        ] {
            let mut a = args.clone();
            a["steps"] = json!([bad]);
            assert!(!validator.is_valid(&a), "{a}");
        }
    }
}

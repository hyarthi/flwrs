//! flwrs sink plugin: each event becomes a Kafka record, written by the
//! idempotent producer or in transactions, acknowledged once the brokers
//! have it.

use clap::Parser;
use flwrs_codec::engine::Engine;
use flwrs_kafka_sink::plugin::KafkaSink;
use flwrs_kafka_sink::schema::in_schema;
use flwrs_kafka_sink::settings::Args;
use flwrs_plugin::sink::runner::{SinkRunner, SinkRunnerConfig};
use flwrs_plugin_kit::kafka::SPREAD_ENV;
use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args = Args::parse();
    // `--threads` (optional, from the server) sizes the runtime.
    match flwrs_plugin::rt::runtime(args.hub.threads) {
        Ok(runtime) => runtime.block_on(run(args)),
        Err(e) => {
            eprintln!("Failed to start the runtime: {e}");
            ExitCode::FAILURE
        }
    }
}

fn refuse(problems: Vec<String>) -> ExitCode {
    for problem in problems {
        eprintln!("{problem}");
    }
    ExitCode::from(2)
}

async fn run(args: Args) -> ExitCode {
    let settings = match args.settings() {
        Ok(s) => s,
        Err(problems) => return refuse(problems),
    };
    if settings.connection.tls.as_ref().is_some_and(|t| t.insecure) {
        eprintln!(
            "WARNING: insecure_skip_verify is on: any broker certificate is accepted (development only)"
        );
    }
    let schema = match &settings.in_schema {
        Some(s) => s.clone(),
        None => match in_schema(&settings, Path::new("."), &mut vec![]) {
            Ok(s) => s,
            Err(problems) => return refuse(problems),
        },
    };
    let codec = match &settings.codec {
        Some(codec) => {
            let output = match flwrs_kafka_sink::codec::schemas(codec, Path::new("."), &mut vec![])
            {
                Ok((_, output)) => output,
                Err(problems) => return refuse(problems),
            };
            match Engine::new(codec.clone(), &schema, output) {
                Ok(e) => Some(e),
                Err(e) => return refuse(vec![format!("codec: {e}")]),
            }
        }
        None => None,
    };
    // One transactional id per node (and instance, when the node runs on
    // several at once): a newer producer with it fences an older one.
    let transactional_id = match std::env::var(SPREAD_ENV) {
        Ok(instance) if !instance.is_empty() => format!("flwrs-{}-{instance}", args.hub.id),
        _ => format!("flwrs-{}", args.hub.id),
    };
    let window = settings.transactions.map_or(settings.max_in_flight, |t| {
        t.events.max(settings.max_in_flight)
    });
    let config = SinkRunnerConfig::new(
        args.hub.id.clone(),
        args.hub.log_level(),
        args.hub.connection(),
    )
    .with_max_unacked(u32::try_from(window).unwrap_or(u32::MAX))
    .with_max_concurrent(window);
    let plugin = KafkaSink::new(
        settings,
        schema,
        codec,
        args.hub.id.clone(),
        transactional_id,
    );
    let mut runner = match SinkRunner::initialize(plugin, config).await {
        Ok(runner) => runner,
        Err(err) => {
            eprintln!("Failed to initialize the sink runner: {err}");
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

/// Keeps the package files in sync with the code.
#[cfg(test)]
mod package_tests {
    use clap::CommandFactory;
    use flwrs_kafka_sink::settings::{Acks, Args};
    use flwrs_plugin::cli::Bootstrap;
    use flwrs_plugin::package::{LaunchSpec, Manifest, Via};
    use flwrs_plugin_kit::kafka::PASSWORD_ENV;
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
        assert_eq!(manifest["type"], "SINK");
        assert_eq!(
            manifest["executable"],
            format!("bin/{}", env!("CARGO_PKG_NAME"))
        );
        assert_eq!(
            manifest["configurator"]["executable"],
            format!("bin/{}-config", env!("CARGO_PKG_NAME"))
        );
    }

    /// The connection's properties are the kit's.
    #[test]
    fn the_connection_parts_are_the_kits() {
        flwrs_plugin_kit::kafka::check_schema_file(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("schema/launch_args.json"),
        );
    }

    /// The codec's sub-schemas are the codec plugin's own.
    #[test]
    fn the_codec_options_are_the_codecs() {
        let ours = json("schema/launch_args.json");
        let text = std::fs::read_to_string(format!(
            "{}/../codec/schema/launch_args.json",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let codec: serde_json::Value = serde_json::from_str(&text).unwrap();
        let props = &ours["properties"]["codec"]["properties"];
        for key in [
            "format",
            "csv",
            "xml",
            "avro",
            "protobuf",
            "registry",
            "record_schema",
            "validate",
            "on_error",
        ] {
            let mut theirs = codec["properties"][key].clone();
            for annotation in [
                "x-flwrs-group",
                "x-flwrs-order",
                "x-flwrs-advanced",
                "x-flwrs-launch",
                "x-flwrs-template",
                "title",
                "description",
                "enum",
                "default",
            ] {
                if let Some(o) = theirs.as_object_mut() {
                    o.remove(annotation);
                }
            }
            let mut mine = props[key].clone();
            for annotation in ["title", "description", "enum", "default"] {
                if let Some(o) = mine.as_object_mut() {
                    o.remove(annotation);
                }
            }
            assert_eq!(mine, theirs, "codec.{key}");
        }
        let own: BTreeSet<&str> = props
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let allowed: BTreeSet<&str> = codec["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert!(own.is_subset(&allowed), "{own:?}");
    }

    /// `binary_as` is the kit's setting.
    #[test]
    fn binary_as_is_the_kits() {
        let mut ours = json("schema/launch_args.json")["properties"]["binary_as"].clone();
        ours.as_object_mut().unwrap().remove("x-flwrs-order");
        assert_eq!(ours, flwrs_plugin_kit::binary::BinaryAs::schema_property());
    }

    #[test]
    fn launch_args_schema_matches_the_cli() {
        let manifest: Manifest = serde_json::from_value(json("manifest.json")).unwrap();
        let schema = json("schema/launch_args.json");
        let (spec, report) = LaunchSpec::new(&manifest, Some(&schema));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        let flags: BTreeSet<String> = spec
            .fields()
            .filter(|f| f.via != Via::Env)
            .map(|f| f.target.clone())
            .collect();
        let from_cli: BTreeSet<String> = Args::command()
            .get_arguments()
            .filter_map(|a| a.get_long().map(str::to_string))
            .filter(|l| !Bootstrap::NAMES.contains(&l.as_str()))
            .collect();
        assert_eq!(flags, from_cli);
        let env: BTreeSet<(&str, bool)> = spec
            .fields()
            .filter(|f| f.via == Via::Env)
            .map(|f| (f.target.as_str(), f.secret))
            .collect();
        assert_eq!(
            env,
            BTreeSet::from([
                (PASSWORD_ENV, true),
                (flwrs_codec::settings::REGISTRY_SECRET_ENV, true)
            ])
        );
        let key = spec.fields().find(|f| f.name == "tls_key").unwrap();
        assert!(key.secret && key.upload);
    }

    /// Settings valid by the schema run: planned like the server, then parsed.
    #[test]
    fn launch_args_schema_agrees_with_the_cli() {
        use clap::Parser;
        use flwrs_plugin::package::ConfigContent;
        let manifest: Manifest = serde_json::from_value(json("manifest.json")).unwrap();
        let schema = json("schema/launch_args.json");
        let validator = jsonschema::validator_for(&schema).unwrap();
        let args = serde_json::json!({
            "bootstrap": "k0:9092,k1:9092",
            "sasl_mechanism": "plain",
            "username": "u",
            "password": "p",
            "allowed_topics": ["orders", "audit-*"],
            "key_as_text": true,
            "binary_as": "bytes",
            "acks": "all",
            "compression": "zstd",
            "linger_ms": 5,
            "transactional": true,
            "transaction_events": 50,
            "codec": {"format": "avro", "avro": {"schema": {"type": "record", "name": "R", "fields": [{"name": "n", "type": "long"}]}, "framing": "datum"}}
        });
        let errors: Vec<_> = validator
            .iter_errors(&args)
            .map(|e| e.to_string())
            .collect();
        assert!(errors.is_empty(), "{errors:?}");
        let (spec, _) = LaunchSpec::new(&manifest, Some(&schema));
        let dir = tempfile::tempdir().unwrap();
        let plan = spec.plan(&args, dir.path()).unwrap();
        for file in &plan.files {
            let ConfigContent::Data(bytes) = &file.content else {
                panic!()
            };
            std::fs::write(dir.path().join(&file.name), bytes).unwrap();
        }
        let password = plan
            .env
            .iter()
            .find(|(k, _)| k == PASSWORD_ENV)
            .map(|(_, v)| v.clone());
        let mut argv = vec![
            "s".to_string(),
            "--id".into(),
            "n".into(),
            "--port".into(),
            "1".into(),
        ];
        argv.extend(plan.argv);
        let s = Args::try_parse_from(argv)
            .unwrap()
            .settings_with(password)
            .unwrap();
        assert_eq!(
            (s.acks, s.idempotent, s.key_as_text),
            (Acks::All, true, true)
        );
        assert!(s.allowed_topics.allows("audit-x"));
        assert_eq!(s.transactions.map(|t| t.events), Some(50));
        assert!(s.codec.is_some());
        for bad in [
            serde_json::json!({"topic": "a"}),
            serde_json::json!({"bootstrap": "k:1", "acks": "some"}),
            serde_json::json!({"bootstrap": "k:1", "codec": {"format": "parquet"}}),
            serde_json::json!({"bootstrap": "k:1", "max_in_flight": 0}),
            serde_json::json!({"bootstrap": "k:1", "binary_as": "file"}),
        ] {
            assert!(!validator.is_valid(&bad), "{bad}");
        }
    }
}

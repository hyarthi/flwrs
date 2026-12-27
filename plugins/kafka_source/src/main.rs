//! flwrs source plugin: Kafka records become events (consumer groups, share
//! groups or assigned partitions), committed once the hub has them.

use clap::Parser;
use flwrs_codec::engine::Engine;
use flwrs_kafka_source::plugin::KafkaSource;
use flwrs_kafka_source::schema::{metadata_fields, out_schema};
use flwrs_kafka_source::settings::{Args, Mode};
use flwrs_plugin::schema::payload::{SchemaDefinition, field_type::Enum as FieldType};
use flwrs_plugin::source::runner::{SourceRunner, SourceRunnerConfig};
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
    if settings.mode == Mode::Assign && std::env::var(SPREAD_ENV).is_ok_and(|s| !s.is_empty()) {
        return refuse(vec![
            "mode assign reads its partitions alone: it can't run on several instances at once \
             (set the node to run on one host, or use mode group or share)"
                .into(),
        ]);
    }
    if settings.connection.tls.as_ref().is_some_and(|t| t.insecure) {
        eprintln!(
            "WARNING: insecure_skip_verify is on: any broker certificate is accepted (development only)"
        );
    }
    let schema = match &settings.out_schema {
        Some(s) => s.clone(),
        None => match out_schema(&settings, Path::new("."), &mut vec![]) {
            Ok(s) => s,
            Err(problems) => return refuse(problems),
        },
    };
    let codec = match &settings.codec {
        Some(codec) => {
            let mut input = metadata_fields(settings.key_as_text);
            input.push(flwrs_kafka_source::schema::value_field(false));
            debug_assert_eq!(
                input.last().map(|f| f.r#type),
                Some(FieldType::Bytes as i32)
            );
            match Engine::new(
                codec.clone(),
                &SchemaDefinition { fields: input },
                schema.clone(),
            ) {
                Ok(e) => Some(e),
                Err(e) => return refuse(vec![format!("codec: {e}")]),
            }
        }
        None => None,
    };
    let config = SourceRunnerConfig {
        plugin_id: args.hub.id.clone(),
        log_level: args.hub.log_level(),
        hub_connection: args.hub.connection(),
    };
    let plugin = KafkaSource::new(settings, schema, codec, args.hub.id.clone());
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

/// Keeps the package files in sync with the code.
#[cfg(test)]
mod package_tests {
    use clap::CommandFactory;
    use flwrs_kafka_source::settings::{Args, Mode, Start, Topics};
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
        assert_eq!(manifest["type"], "SOURCE");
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
            "error_field",
            "records_path",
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
            "sasl_mechanism": "scram_sha256",
            "username": "u",
            "password": "p",
            "mode": "group",
            "topics": ["orders", "refunds"],
            "group_id": "g",
            "start": "earliest",
            "isolation": "read_uncommitted",
            "max_in_flight": 32,
            "key_as_text": true,
            "codec": {"format": "json", "record_schema": {"fields": [{"key": "n", "type": "I64"}]}, "on_error": "emit"}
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
        assert_eq!(s.mode, Mode::Group);
        assert_eq!(
            s.topics,
            Topics::Names(vec!["orders".into(), "refunds".into()])
        );
        assert_eq!(
            (s.start, s.max_in_flight, s.key_as_text),
            (Start::Earliest, 32, true)
        );
        assert!(s.codec.is_some());
        let assign = serde_json::json!({"bootstrap": "k:1", "mode": "assign",
            "partitions": [{"topic": "a", "partitions": [0, 1]}], "start": "timestamp",
            "start_time": "2026-01-01T00:00:00Z"});
        assert!(validator.is_valid(&assign));
        for bad in [
            serde_json::json!({"topics": ["a"]}),
            serde_json::json!({"bootstrap": "k:1", "mode": "later"}),
            serde_json::json!({"bootstrap": "k:1", "topics": ["a"], "codec": {"format": "parquet"}}),
            serde_json::json!({"bootstrap": "k:1", "topics": ["a"], "max_in_flight": 0}),
        ] {
            assert!(!validator.is_valid(&bad), "{bad}");
        }
    }
}

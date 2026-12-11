use clap::CommandFactory;
use flwrs_plugin::schema::rules;
use flwrs_plugin_kit::serial::event::in_schema;
use flwrs_plugin_kit::serial::package::{self, read_json};
use flwrs_plugin_kit::serial::packet::Packet;
use flwrs_serial_sink::config::Args;
use flwrs_serial_sink::{PARTS, TEMPLATE};
use serde_json::json;
use std::path::Path;

fn dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn json(path: &str) -> serde_json::Value {
    read_json(dir(), path)
}

#[test]
fn manifest_matches_the_crate() {
    package::manifest_matches(
        dir(),
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        "SINK",
    );
}

#[test]
fn the_remote_definition_follows_the_package() {
    package::remote_definition_follows(dir(), "serial-sink-remote", "Serial sink (remote)");
}

#[test]
fn the_launch_args_schema_is_the_kits() {
    package::launch_args_file_is_current(dir(), "Serial sink", PARTS, Some(TEMPLATE));
}

#[test]
fn launch_args_schema_matches_the_cli() {
    package::flags_match(&json("schema/launch_args.json"), &Args::command());
}

#[test]
fn the_default_in_schema_is_the_raw_one() {
    let path = dir().join("schema/in.raw.json");
    let code = in_schema(&Packet::raw());
    if std::env::var_os("FLWRS_UPDATE").is_some() {
        std::fs::write(&path, serde_json::to_string_pretty(&code).unwrap() + "\n").unwrap();
    }
    let declared = rules::parse_json(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(rules::diff(&declared, &code), Vec::<String>::new());
}

/// The transform's template is the same as the sink's.
#[test]
fn the_template_is_the_transforms() {
    let transform = dir().join("../serial_transform").join(TEMPLATE);
    assert_eq!(
        std::fs::read_to_string(transform).unwrap(),
        std::fs::read_to_string(dir().join(TEMPLATE)).unwrap()
    );
}

#[test]
fn the_template_is_a_valid_packet_schema() {
    let template = json(TEMPLATE);
    Packet::parse(&template).unwrap();
    let schema = jsonschema::validator_for(&json("schema/launch_args.json")).unwrap();
    let args = json!({"device": "/dev/ttyS1", "packet": template});
    let errors: Vec<String> = schema.iter_errors(&args).map(|e| e.to_string()).collect();
    assert!(errors.is_empty(), "{errors:?}");
}

/// The device example in the docs is one this plugin takes.
#[test]
fn the_docs_example_is_a_valid_packet_schema() {
    let example = json("../../docs/serial-examples/gy906-commands.json");
    Packet::parse(&example).unwrap();
    let schema = jsonschema::validator_for(&json("schema/launch_args.json")).unwrap();
    let args = json!({"device": "/dev/ttyS1", "packet": example});
    let errors: Vec<String> = schema.iter_errors(&args).map(|e| e.to_string()).collect();
    assert!(errors.is_empty(), "{errors:?}");
}

/// Launch args valid by the schema parse on the command line (and give
/// the same settings), and the schema refuses what the CLI would.
#[test]
fn launch_args_schema_agrees_with_the_cli() {
    use flwrs_plugin::package::{LaunchArgsStyle, launch_args_to_argv};
    let schema = jsonschema::validator_for(&json("schema/launch_args.json")).unwrap();
    let ok = json!({
        "device": "/dev/ttyUSB0", "baud": 115200, "data_bits": 7, "parity": "even",
        "stop_bits": 2, "flow_control": "hardware", "retry_on_restart": true
    });
    assert!(schema.is_valid(&ok));
    let mut argv = vec![
        "serial-sink".to_string(),
        "--id".into(),
        "n".into(),
        "--port".into(),
        "1".into(),
    ];
    argv.extend(launch_args_to_argv(LaunchArgsStyle::Flags, &ok).unwrap());
    let args = <Args as clap::Parser>::try_parse_from(argv).unwrap();
    let (settings, _, _) = args.settings().unwrap();
    assert_eq!(settings.line.baud, 115_200);
    assert!(args.commands.retry_on_restart);
    assert!(!settings.unsolicited_events);
    for bad in [
        json!({}),
        json!({"device": "/dev/x", "data_bits": 9}),
        json!({"device": "/dev/x", "stop_bits": 3}),
        json!({"device": "/dev/x", "parity": "mark"}),
        json!({"device": "/dev/x", "include_raw": true}),
        json!({"device": "/dev/x", "color": "red"}),
        json!({"device": "/dev/x", "packet": {"framing": {"type": "smoke"}}}),
    ] {
        assert!(!schema.is_valid(&bad), "{bad}");
    }
}

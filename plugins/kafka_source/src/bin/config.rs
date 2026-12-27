//! The Kafka source's configurator (manifest `configurator`): its settings
//! → the node's out schema; `--mode preflight`: the brokers answer and the
//! topics exist.

fn main() -> std::process::ExitCode {
    flwrs_plugin_kit::configurator::main_with_preflight(
        "flwrs-kafka-source-config",
        |args| flwrs_kafka_source::configure::configure(args, std::path::Path::new("config")),
        |args| flwrs_kafka_source::configure::preflight(args, std::path::Path::new("config")),
    )
}

//! The Kafka sink's configurator (manifest `configurator`): its settings →
//! the node's in schema; `--mode preflight`: the brokers answer and a fixed
//! topic exists.

fn main() -> std::process::ExitCode {
    flwrs_plugin_kit::configurator::main_with_preflight(
        "flwrs-kafka-sink-config",
        |args| flwrs_kafka_sink::configure::configure(args, std::path::Path::new("config")),
        |args| flwrs_kafka_sink::configure::preflight(args, std::path::Path::new("config")),
    )
}

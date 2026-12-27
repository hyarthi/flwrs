//! The NATS sink's configurator (manifest `configurator`): its settings →
//! the node's in schema; `--mode preflight`: the server answers, the stream
//! or bucket is there.

fn main() -> std::process::ExitCode {
    let dir = std::path::Path::new("config");
    flwrs_plugin_kit::configurator::main_with_preflight(
        "flwrs-nats-sink-config",
        |args| flwrs_nats_sink::configure::configure(args, dir),
        |args| flwrs_nats_sink::configure::preflight(args, dir),
    )
}

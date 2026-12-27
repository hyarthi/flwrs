//! The NATS source's configurator (manifest `configurator`): its settings →
//! the node's out schema; `--mode preflight`: the server answers, the
//! stream, consumer or bucket is there.

fn main() -> std::process::ExitCode {
    let dir = std::path::Path::new("config");
    flwrs_plugin_kit::configurator::main_with_preflight(
        "flwrs-nats-source-config",
        |args| flwrs_nats_source::configure::configure(args, dir),
        |args| flwrs_nats_source::configure::preflight(args, dir),
    )
}

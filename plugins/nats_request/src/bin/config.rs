//! The NATS request transform's configurator (manifest `configurator`): its
//! settings → the node's in and out schemas; `--mode preflight`: the server
//! answers.

fn main() -> std::process::ExitCode {
    let dir = std::path::Path::new("config");
    flwrs_plugin_kit::configurator::main_with_preflight(
        "flwrs-nats-request-config",
        |args| flwrs_nats_request::configure::configure(args, dir),
        |args| flwrs_nats_request::configure::preflight(args, dir),
    )
}

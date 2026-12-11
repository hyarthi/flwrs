//! The file sink's configurator (manifest `configurator`): its settings →
//! the node's in schema; `--mode preflight`: the root folder can be written, an object store
//! answers.

fn main() -> std::process::ExitCode {
    flwrs_plugin_kit::configurator::main_with_preflight(
        "flwrs-file-sink-config",
        |args| flwrs_file_sink::configure::configure(args, std::path::Path::new("config")),
        |args| flwrs_file_sink::configure::preflight(args, std::path::Path::new("config")),
    )
}

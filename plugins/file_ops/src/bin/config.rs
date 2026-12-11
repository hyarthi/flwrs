//! The file operations transform's configurator (manifest `configurator`):
//! its settings → the node's payload schemas and reserved location;
//! `--mode preflight`: the root folder is there, an object store answers.

fn main() -> std::process::ExitCode {
    flwrs_plugin_kit::configurator::main_with_preflight(
        "flwrs-file-ops-config",
        flwrs_file_ops::configure::configure,
        |args| flwrs_file_ops::configure::preflight(args, std::path::Path::new("config")),
    )
}

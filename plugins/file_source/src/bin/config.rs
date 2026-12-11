//! The file source's configurator (manifest `configurator`): its settings →
//! the node's out schema; `--mode preflight`: the root folder can be read, an object store
//! answers.

fn main() -> std::process::ExitCode {
    flwrs_plugin_kit::configurator::main_with_preflight(
        "flwrs-file-source-config",
        |args| flwrs_file_source::configure::configure(args, std::path::Path::new("config")),
        |args| flwrs_file_source::configure::preflight(args, std::path::Path::new("config")),
    )
}

//! The kv transform's configurator (manifest `configurator`): its settings →
//! the node's payload schemas; `--mode preflight`: the store can be reached.

fn main() -> std::process::ExitCode {
    flwrs_plugin_kit::configurator::main_with_preflight(
        "flwrs-kv-config",
        flwrs_kv::configure::configure,
        flwrs_kv::configure::preflight,
    )
}

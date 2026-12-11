//! The crypto transform's configurator (manifest `configurator`): its
//! settings → the node's payload schemas.

fn main() -> std::process::ExitCode {
    flwrs_plugin_kit::configurator::main("flwrs-crypto-config", flwrs_crypto::configure::configure)
}

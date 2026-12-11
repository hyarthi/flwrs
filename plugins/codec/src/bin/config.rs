//! The codec's configurator (manifest `configurator`): its settings → the
//! node's payload schemas.

fn main() -> std::process::ExitCode {
    flwrs_plugin_kit::configurator::main("flwrs-codec-config", |args| {
        flwrs_codec::configure::configure(args, std::path::Path::new("config"))
    })
}

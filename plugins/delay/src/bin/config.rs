//! The delay preset's configurator (manifest `configurator`, contract 1; see
//! `docs/plugin-spec.md`): the node's form → the accumulator's settings.

use std::process::ExitCode;

fn main() -> ExitCode {
    flwrs_plugin_kit::configurator::main("flwrs-delay-config", |args| {
        Ok((flwrs_delay::generate(args)?.values("delay")?, vec![]))
    })
}

//! The join preset's configurator (manifest `configurator`, contract 1; see
//! `docs/plugin-spec.md`): the node's form → the accumulator's settings.

use std::process::ExitCode;

fn main() -> ExitCode {
    flwrs_plugin_kit::configurator::main("flwrs-join-config", |args| {
        Ok((flwrs_join::generate(args)?.values("join")?, vec![]))
    })
}

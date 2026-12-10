//! The split preset's configurator (manifest `configurator`, contract 1; see
//! `docs/plugin-spec.md`): the node's form → the accumulator's settings.

use std::process::ExitCode;

fn main() -> ExitCode {
    flwrs_plugin_kit::configurator::main("flwrs-split-config", |args| {
        Ok((flwrs_split::generate(args)?.values("split")?, vec![]))
    })
}

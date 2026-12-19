//! The split preset's configurator (manifest `configurator`, contract 1; see
//! `docs/plugin-spec.md`): the node's form → the accumulator's settings; `--mode preflight`
//! (contract 2): the state database answers and has its schema.

use std::process::ExitCode;

fn main() -> ExitCode {
    flwrs_plugin_kit::configurator::main_with_preflight(
        "flwrs-split-config",
        |args| Ok((flwrs_split::generate(args)?.values("split")?, vec![])),
        // `--mode preflight`: the state database (backend database).
        |args| (flwrs_plugin_kit::state::node::preflight_args(args), vec![]),
    )
}

//! The delay preset's configurator (manifest `configurator`, contract 1; see
//! `docs/plugin-spec.md`): the node's form → the accumulator's settings; `--mode preflight`
//! (contract 2): the state database answers and has its schema.

use std::process::ExitCode;

fn main() -> ExitCode {
    flwrs_plugin_kit::configurator::main_with_preflight(
        "flwrs-delay-config",
        |args| Ok((flwrs_delay::generate(args)?.values("delay")?, vec![])),
        // `--mode preflight`: the state database (backend database).
        |args| (flwrs_plugin_kit::state::node::preflight_args(args), vec![]),
    )
}

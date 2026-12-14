//! The SQL transform's configurator (manifest `configurator`): the
//! statement described against the database → the node's payload schemas;
//! `--mode preflight`: the database answers and the statement still fits.

fn main() -> std::process::ExitCode {
    flwrs_plugin_kit::configurator::main_with_preflight(
        "flwrs-sql-transform-config",
        flwrs_sql_transform::configure::configure,
        flwrs_sql_transform::configure::preflight,
    )
}

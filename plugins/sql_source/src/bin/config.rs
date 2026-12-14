//! The SQL source's configurator (manifest `configurator`): the
//! query described against the database → the out schema;
//! `--mode preflight`: the database answers and the query still fits.

fn main() -> std::process::ExitCode {
    flwrs_plugin_kit::configurator::main_with_preflight(
        "flwrs-sql-source-config",
        flwrs_sql_source::configure::configure,
        flwrs_sql_source::configure::preflight,
    )
}

//! The SQL sink's configurator (manifest `configurator`): the
//! statement made from the settings and checked against the database;
//! `--mode preflight`: the database answers and the statement still fits.

fn main() -> std::process::ExitCode {
    flwrs_plugin_kit::configurator::main_with_preflight(
        "flwrs-sql-sink-config",
        flwrs_sql_sink::configure::configure,
        flwrs_sql_sink::configure::preflight,
    )
}

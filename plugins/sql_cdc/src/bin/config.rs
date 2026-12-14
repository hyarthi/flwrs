//! The SQL CDC source's configurator (manifest `configurator`): the
//! published tables described against the database → the out schema;
//! `--mode preflight`: the server can stream to the user and the tables
//! still fit.

fn main() -> std::process::ExitCode {
    flwrs_plugin_kit::configurator::main_with_preflight(
        "flwrs-sql-cdc-config",
        flwrs_sql_cdc::configure::configure,
        flwrs_sql_cdc::configure::preflight,
    )
}

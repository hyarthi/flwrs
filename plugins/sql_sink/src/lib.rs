//! The SQL sink: writes each event to a SQL database (PostgreSQL, the kit's
//! `sql`): as rows of a table (inserted, upserted or deleted), or by a
//! statement with `:name` parameters, in batches of one transaction. A
//! library for its two programs: the plugin (`main.rs`) and its
//! configurator (`bin/config.rs`: the statement made and checked against the
//! database; the pre-flight check).

pub mod configure;
pub mod engine;
pub mod plugin;
pub mod settings;

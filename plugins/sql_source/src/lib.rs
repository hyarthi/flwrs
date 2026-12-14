//! The SQL source: a SQL query's rows as events (PostgreSQL, the kit's
//! `sql`), run on a schedule, once, or on notifications (`LISTEN`): every
//! row, the rows past a cursor, or the rows that changed, with what the hub
//! confirmed kept across restarts. A library for its two programs: the
//! plugin (`main.rs`) and its configurator (`bin/config.rs`: the query
//! described → the out schema; the pre-flight check).

pub mod configure;
pub mod engine;
pub mod plugin;
pub mod settings;
pub mod state;

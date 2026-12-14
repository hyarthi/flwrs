//! The SQL transform: per event, one SQL statement (PostgreSQL, the kit's
//! `sql`) with `:name` parameters from the event; the rows it returns are
//! added to the event (the first row's columns, a list, an event per row, or
//! the count of rows changed). A library for its two programs: the plugin
//! (`main.rs`) and its configurator (`bin/config.rs`: the statement
//! described against the database → the payload schemas; the pre-flight
//! check).

pub mod configure;
pub mod engine;
pub mod plugin;
pub mod settings;

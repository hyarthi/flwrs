//! The SQL CDC source: a database's changes as events (PostgreSQL: logical
//! replication through a publication and a replication slot, the kit's
//! `sql-cdc`; MySQL / MariaDB: the binary log, the kit's `sql-mysql-cdc`):
//! rows inserted, updated and deleted, tables truncated, each handed on
//! once the hub confirmed it. A library for its two
//! programs: the plugin (`main.rs`) and its configurator (`bin/config.rs`:
//! the streamed tables described → the out schema; the pre-flight check).

pub mod configure;
pub mod engine;
pub mod plugin;
pub mod settings;

//! The file sink: writes what it receives to files on a location (local
//! files now; object stores, SFTP and FTP later), at paths made from each
//! event: one file per event, appended to one by one, or batches of records
//! (CSV, JSON, Parquet, Avro, …) rolled by count, size and age. A library
//! for its two programs: the plugin (`main.rs`) and its configurator
//! (`bin/config.rs`: the in schema, and the pre-flight check).

pub mod configure;
pub mod engine;
pub mod plugin;
pub mod settings;

//! The file source: reads files from a location (local files now; object
//! stores, SFTP and FTP later) when they appear (watched), on a schedule or
//! once, as metadata, content, lines (following files as they grow) or
//! records streamed from CSV, JSON, XML, Parquet, Avro and more. A library
//! for its two programs: the plugin (`main.rs`) and its configurator
//! (`bin/config.rs`: the out schema, and the pre-flight check).

pub mod configure;
pub mod engine;
pub mod plugin;
pub mod schema;
pub mod settings;
pub mod state;

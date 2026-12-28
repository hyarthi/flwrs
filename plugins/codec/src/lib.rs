//! The codec transform: decodes documents (JSON, YAML, MessagePack, CSV,
//! XML, spreadsheets, Parquet, Avro, Protobuf) into typed records and encodes values into documents. A library for
//! its two programs: the plugin (`main.rs`) and its configurator
//! (`bin/config.rs`, the node's payload schemas). Also the record streaming
//! the file plugins read and write files with ([`stream`]).

pub mod blobs;
pub mod configure;
pub mod engine;
pub mod formats;
pub mod plugin;
pub mod registry;
pub mod settings;
pub mod stream;

#[cfg(all(test, feature = "registry", feature = "avro", feature = "protobuf"))]
mod registry_tests;

//! The crypto transform: hashes, HMAC signatures (sign and verify),
//! authenticated encryption, compression and byte encodings on payload
//! fields. A library for its two programs: the plugin (`main.rs`) and its
//! configurator (`bin/config.rs`, the node's payload schemas).

pub mod blobs;
pub mod configure;
pub mod engine;
pub mod ops;
pub mod plugin;
pub mod settings;

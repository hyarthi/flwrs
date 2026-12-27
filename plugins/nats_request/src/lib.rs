//! The NATS request transform: a request per event (its data, encoded by a
//! codec if set), the reply as the output (its data decoded by a codec if
//! set, its headers), the event's chosen fields kept. A library for its two
//! programs: the plugin (`main.rs`) and its configurator (`bin/config.rs`:
//! the in and out schemas, and the pre-flight check).

pub mod configure;
pub mod engine;
pub mod plugin;
pub mod schema;
pub mod settings;

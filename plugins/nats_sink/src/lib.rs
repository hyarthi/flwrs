//! The NATS sink: each event published (core), published to JetStream
//! (deduplicated by its event id), written to a KV bucket or an object
//! store, sent as a reply to a request, or sent as a request whose reply
//! acknowledges it; data as bytes, text or encoded by a codec. A library for
//! its two programs: the plugin (`main.rs`) and its configurator
//! (`bin/config.rs`: the in schema, and the pre-flight check).

pub mod configure;
pub mod engine;
pub mod plugin;
pub mod schema;
pub mod settings;

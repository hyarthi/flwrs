//! The NATS source: core subscriptions (queue groups, requests' reply
//! subjects), JetStream consumers (acknowledged once the hub confirmed the
//! events), and KV bucket and object store changes, as events; data as
//! bytes, text or decoded by a codec. A library for its two programs: the
//! plugin (`main.rs`) and its configurator (`bin/config.rs`: the out schema,
//! and the pre-flight check).

pub mod checkpoint;
pub mod configure;
pub mod engine;
pub mod plugin;
pub mod schema;
pub mod settings;

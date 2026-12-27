//! The Kafka sink: each event becomes a record, written by the idempotent
//! producer or in transactions, and acknowledged once the brokers have it.

pub mod codec;
pub mod configure;
pub mod plugin;
pub mod producer;
pub mod schema;
pub mod settings;

//! The Kafka source: records of a consumer group, a share group or assigned
//! partitions become events; offsets are committed (share groups: records
//! acknowledged) once the hub has confirmed them.

pub mod codec;
pub mod configure;
pub mod inbox;
pub mod plugin;
pub mod reader;
pub mod schema;
pub mod settings;

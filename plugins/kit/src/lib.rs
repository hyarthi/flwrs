//! Shared code for flwrs' own plugins (unpublished). Feature `http`: the HTTP
//! server core ([`server`]) used by the HTTP and WebSocket sources and push
//! sinks, and the push sinks' broadcast core ([`broadcast`]). Feature
//! `json-schema` (part of `http`): JSON Schema → payload schemas and
//! validators ([`schema`]), for the sources' API documents and the codec
//! plugin. Feature `serial`: the
//! serial plugins' core ([`serial`]). Feature `schedule`: intervals and
//! cron patterns ([`schedule`]). Feature `storage`: files on a location
//! ([`storage`]). Feature `sql`: relational databases ([`sql`]). Always: a configurator's `main`
//! ([`configurator`]).

#[cfg(feature = "binary")]
pub mod binary;
#[cfg(feature = "http")]
pub mod broadcast;
pub mod configurator;
#[cfg(feature = "kafka")]
pub mod kafka;
#[cfg(feature = "kv")]
pub mod kv;
#[cfg(feature = "nats")]
pub mod nats;
#[cfg(feature = "schedule")]
pub mod schedule;
#[cfg(feature = "json-schema")]
pub mod schema;
#[cfg(feature = "serial")]
pub mod serial;
#[cfg(feature = "http")]
pub mod server;
#[cfg(feature = "sql")]
pub mod sql;
#[cfg(feature = "state")]
pub mod state;
#[cfg(feature = "storage")]
pub mod storage;

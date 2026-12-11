//! Shared code for flwrs' own plugins (unpublished). Feature `http`: the HTTP
//! server core ([`server`]) used by the HTTP and WebSocket sources and push
//! sinks, and the push sinks' broadcast core ([`broadcast`]). Feature
//! `json-schema` (part of `http`): JSON Schema → payload schemas and
//! validators ([`schema`]), for the sources' API documents and the codec
//! plugin. Feature `serial`: the
//! serial plugins' core ([`serial`]). Always: a configurator's `main`
//! ([`configurator`]).

#[cfg(feature = "http")]
pub mod broadcast;
pub mod configurator;
#[cfg(feature = "json-schema")]
pub mod schema;
#[cfg(feature = "http")]
pub mod server;
#[cfg(feature = "serial")]
pub mod serial;

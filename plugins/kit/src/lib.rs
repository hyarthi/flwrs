//! Shared code for flwrs' own plugins (unpublished). Feature `http`: the HTTP
//! server core ([`server`]) used by the HTTP and WebSocket sources and push
//! sinks, JSON Schema inside API documents ([`schema`]) for the sources, and
//! the push sinks' broadcast core ([`broadcast`]). Feature `serial`: the
//! serial plugins' core ([`serial`]).

#[cfg(feature = "http")]
pub mod broadcast;
#[cfg(feature = "http")]
pub mod schema;
#[cfg(feature = "http")]
pub mod server;
#[cfg(feature = "serial")]
pub mod serial;

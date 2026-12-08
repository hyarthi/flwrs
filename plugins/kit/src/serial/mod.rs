//! The serial plugins' core (feature `serial`): the serial source, sink and
//! transform share it.
//!
//! - [`port`]: a serial port in raw mode with its line settings.
//! - [`packet`]: the packet schema, a device's protocol: framing, the
//!   messages it sends, the commands it takes, their replies.
//! - [`framer`], [`decode`], [`encode`], [`checksum`]: cutting the stream into
//!   messages, decoding them, encoding commands.
//! - [`event`]: the payload schemas and events.
//! - [`link`]: the reader thread, exchanges (a command and its reply), the
//!   queue of messages nobody asked for, and redeliveries.
//! - [`script`] (feature `serial-lua`): Lua hooks for what the schema can't say.
//! - [`args`]: the settings all three share, on the command line.

pub mod args;
pub mod checksum;
pub mod commander;
pub mod configure;
pub mod decode;
pub mod encode;
pub mod event;
pub mod framer;
pub mod link;
pub mod package;
pub mod packet;
pub mod port;
#[cfg(feature = "serial-lua")]
pub mod script;

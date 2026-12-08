//! The serial source: reads a serial port, cuts the byte stream into
//! messages by a packet schema's framing, and optionally decodes them
//! (fields, or several message types; or a Lua script) into typed events.
//! The port, the packet schema and the link are the kit's (`serial`). The
//! binaries are the plugin (`main.rs`) and its configurator (`bin/config.rs`).

pub mod config;
pub mod plugin;

/// The settings the launch-args schema lists, in order.
pub const PARTS: &[flwrs_plugin_kit::serial::args::Part] = {
    use flwrs_plugin_kit::serial::args::Part::*;
    &[Port, Packet, Decode, Filter, Shape, Unsolicited, OutSchema]
};

/// The packet schema's template.
pub const TEMPLATE: &str = "templates/packet.json";

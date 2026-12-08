//! The serial sink: writes each event to a device on a serial port as a
//! command (raw bytes or text, or encoded by a packet schema or a Lua
//! script) and waits for its reply, as the packet schema says. The port, the
//! packet schema and the link are the kit's (`serial`). The binaries are the
//! plugin (`main.rs`) and its configurator (`bin/config.rs`).

pub mod config;
pub mod plugin;

/// The settings the launch-args schema lists, in order.
pub const PARTS: &[flwrs_plugin_kit::serial::args::Part] = {
    use flwrs_plugin_kit::serial::args::Part::*;
    &[Port, Packet, Decode, Encode, Commands, InSchema]
};

/// The packet schema's template.
pub const TEMPLATE: &str = "templates/packet.json";

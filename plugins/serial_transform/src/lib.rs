//! The serial transform: talks to a device on a serial port both ways. Each
//! event is a command (raw bytes or text, or encoded by a packet schema or a
//! Lua script); the device's replies to it are its outputs, decoded as the
//! serial source decodes messages. Messages nobody asked for become events
//! of their own (new traces). The port, the packet schema and the link are
//! the kit's (`serial`). The binaries are the plugin (`main.rs`) and its
//! configurator (`bin/config.rs`).

pub mod config;
pub mod plugin;

/// The settings the launch-args schema lists, in order.
pub const PARTS: &[flwrs_plugin_kit::serial::args::Part] = {
    use flwrs_plugin_kit::serial::args::Part::*;
    &[
        Port,
        Packet,
        Decode,
        Filter,
        Encode,
        Shape,
        Unsolicited,
        Commands,
        InSchema,
        OutSchema,
    ]
};

/// The packet schema's template.
pub const TEMPLATE: &str = "templates/packet.json";

/// `reply_to` for a raw command (one without command types).
pub const RAW_COMMAND: &str = "raw";

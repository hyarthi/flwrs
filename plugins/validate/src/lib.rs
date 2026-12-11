//! The validate transform: checks each event against a JSON Schema and
//! drops, refuses or annotates the ones that fail. A library for its two
//! programs: the plugin (`main.rs`) and its configurator (`bin/config.rs`,
//! the node's payload schemas).

pub mod configure;
pub mod engine;
pub mod plugin;
pub mod settings;

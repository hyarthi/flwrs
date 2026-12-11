//! The file operations transform: per event, steps on a location (the kit's
//! `storage`: local files or an object store): read, stat, list, write,
//! delete, copy, move, at paths made from the event, with the results added
//! to it. A library for its two programs: the plugin (`main.rs`) and its
//! configurator (`bin/config.rs`: the payload schemas, the reserved location,
//! and the pre-flight check).

pub mod configure;
pub mod engine;
pub mod plugin;
pub mod settings;

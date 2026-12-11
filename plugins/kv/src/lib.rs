//! The kv transform: per event, steps on a key-value store (SQLite or
//! Redis, the kit's `kv`): get, set, delete, incr, exists, applied
//! atomically and exactly once (the event's id is the idempotency key), with
//! the results added to the event. A library for its two programs: the
//! plugin (`main.rs`) and its configurator (`bin/config.rs`: the out schema,
//! and the pre-flight check).

pub mod configure;
pub mod engine;
pub mod key;
pub mod plugin;
pub mod settings;

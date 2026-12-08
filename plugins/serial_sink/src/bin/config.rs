//! The serial sink's configurator (manifest `configurator`, contract 1; see
//! `docs/plugin-spec.md`): derives the node's `in_schema` from its packet
//! schema and encode script.

use flwrs_plugin_kit::serial::configure::{self, schema_value};
use flwrs_plugin_kit::serial::event::in_schema;
use serde_json::Map;
use std::process::ExitCode;

fn main() -> ExitCode {
    configure::main("flwrs-serial-sink-config", |args| {
        let s = configure::read(args)?;
        if s.scripts.filter.is_some() {
            return Err(vec!["filter: the sink sends no events".into()]);
        }
        let mut values = Map::new();
        values.insert("in_schema".into(), schema_value(&in_schema(&s.packet)));
        Ok((values, s.warnings))
    })
}

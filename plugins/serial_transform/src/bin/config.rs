//! The serial transform's configurator (manifest `configurator`, contract 1;
//! see `docs/plugin-spec.md`): derives the node's `in_schema` and
//! `out_schema` from its packet schema, scripts, `include_raw` and
//! `on_decode_error`.

use flwrs_plugin_kit::serial::configure::{self, schema_value};
use flwrs_plugin_kit::serial::event::{Shape, in_schema, out_schema};
use serde_json::Map;
use std::process::ExitCode;

fn main() -> ExitCode {
    configure::main("flwrs-serial-transform-config", |args| {
        let s = configure::read(args)?;
        let shape = Shape {
            include_raw: s.include_raw,
            on_decode_error: s.on_decode_error,
            reply_to: true,
        };
        let mut values = Map::new();
        values.insert("in_schema".into(), schema_value(&in_schema(&s.packet)));
        values.insert(
            "out_schema".into(),
            schema_value(&out_schema(&s.packet, shape)),
        );
        Ok((values, s.warnings))
    })
}

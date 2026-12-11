//! The serial source's configurator (manifest `configurator`, contract 1; see
//! `docs/plugin-spec.md`): derives the node's `out_schema` from its packet
//! schema, decode script, `include_raw` and `on_decode_error`.

use flwrs_plugin_kit::serial::configure::{self, schema_value};
use flwrs_plugin_kit::serial::event::{Shape, out_schema};
use flwrs_plugin_kit::serial::packet::Commands;
use serde_json::Map;
use std::process::ExitCode;

fn main() -> ExitCode {
    configure::main("flwrs-serial-source-config", |args| {
        let s = configure::read(args)?;
        let mut errors = Vec::new();
        if s.scripts.encode.is_some() {
            errors.push("encode: the source writes no commands".to_string());
        }
        if matches!(s.packet.commands, Commands::Types(_)) {
            errors.push(
                "packet.commands: the source writes no commands (init and poll write bytes)".into(),
            );
        }
        if !errors.is_empty() {
            return Err(errors);
        }
        let shape = Shape {
            include_raw: s.include_raw,
            on_decode_error: s.on_decode_error,
            reply_to: false,
        };
        let mut values = Map::new();
        values.insert(
            "out_schema".into(),
            schema_value(&out_schema(&s.packet, shape)),
        );
        Ok((values, s.warnings))
    })
}

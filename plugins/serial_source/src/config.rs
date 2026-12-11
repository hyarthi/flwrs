//! The command line (see `schema/launch_args.json`): the bootstrap arguments
//! and the serial source's own; their checks report every problem.

use clap::Parser;
use flwrs_plugin::cli::Bootstrap;
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin_kit::serial::args::{
    EncodeArgs, FilterArgs, PacketArgs, PortArgs, Scripts, ShapeArgs, UnsolicitedArgs,
    check_configured,
};
use flwrs_plugin_kit::serial::event::out_schema;
use flwrs_plugin_kit::serial::link::Settings;
use flwrs_plugin_kit::serial::packet::Commands;
use std::path::PathBuf;
use std::sync::Arc;

/// flwrs source plugin: reads a serial port, cuts the stream into messages
/// and optionally decodes them by a packet schema.
///
/// `flwrs-serial-source out-schema [--packet <file>] [--decode <file>]
/// [--include-raw] [--on-decode-error <policy>]` prints the out schema those
/// settings give (for a remote node's out_schema).
#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[command(flatten)]
    pub bootstrap: Bootstrap,

    #[command(flatten)]
    pub port: PortArgs,

    #[command(flatten)]
    pub packet: PacketArgs,

    #[command(flatten)]
    pub filter: FilterArgs,

    #[command(flatten)]
    pub shape: ShapeArgs,

    #[command(flatten)]
    pub unsolicited: UnsolicitedArgs,

    /// JSON file: the node's out schema (set by the configurator from the packet schema)
    #[arg(long)]
    pub out_schema: Option<PathBuf>,
}

impl Args {
    /// The link's settings, the scripts and the out schema; every problem.
    pub fn settings(&self) -> Result<(Settings, Scripts, SchemaDefinition), Vec<String>> {
        let mut errors = Vec::new();
        let line = self.port.line(&mut errors);
        let (packet, scripts) = match self.packet.read_with(&self.filter, &EncodeArgs::default()) {
            Ok(p) => p,
            Err(e) => {
                errors.extend(e);
                return Err(errors);
            }
        };
        if matches!(packet.commands, Commands::Types(_)) {
            errors.push(
                "packet.commands: the source writes no commands (init and poll write bytes)".into(),
            );
        }
        let shape = self.shape.shape(false);
        let schema = out_schema(&packet, shape);
        check_configured(self.out_schema.as_ref(), "out-schema", &schema, &mut errors);
        if !errors.is_empty() {
            return Err(errors);
        }
        Ok((
            Settings {
                line,
                packet: Arc::new(packet),
                shape,
                min_interval: self.unsolicited.min_interval(),
                only_changes: self.unsolicited.only_changes,
                max_buffered: self.unsolicited.max_buffered as usize,
                unsolicited_events: true,
            },
            scripts,
            schema,
        ))
    }
}

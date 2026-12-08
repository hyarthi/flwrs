//! The command line (see `schema/launch_args.json`): the bootstrap arguments
//! and the serial transform's own; their checks report every problem.

use clap::Parser;
use flwrs_plugin::cli::Bootstrap;
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin_kit::serial::args::{
    CommandArgs, EncodeArgs, FilterArgs, PacketArgs, PortArgs, Scripts, ShapeArgs,
    UnsolicitedArgs, check_configured,
};
use flwrs_plugin_kit::serial::event::{in_schema, out_schema};
use flwrs_plugin_kit::serial::link::Settings;
use std::path::PathBuf;
use std::sync::Arc;

/// flwrs transform plugin: writes each event to a device on a serial port as
/// a command; the device's replies are the outputs.
///
/// `flwrs-serial-transform in-schema|out-schema [--packet <file>]
/// [--decode <file>] [--encode <file>] [--include-raw]
/// [--on-decode-error <policy>]` prints the schema those settings give (for a
/// remote node's in_schema and out_schema).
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
    pub encode: EncodeArgs,

    #[command(flatten)]
    pub shape: ShapeArgs,

    #[command(flatten)]
    pub unsolicited: UnsolicitedArgs,

    #[command(flatten)]
    pub commands: CommandArgs,

    /// JSON file: the node's in schema (set by the configurator from the packet schema)
    #[arg(long)]
    pub in_schema: Option<PathBuf>,

    /// JSON file: the node's out schema (set by the configurator from the packet schema)
    #[arg(long)]
    pub out_schema: Option<PathBuf>,
}

/// What the settings give.
pub struct Configured {
    pub link: Settings,
    pub scripts: Scripts,
    pub in_schema: SchemaDefinition,
    pub out_schema: SchemaDefinition,
}

impl Args {
    /// The link's settings, the scripts and the payload schemas; every problem.
    pub fn settings(&self) -> Result<Configured, Vec<String>> {
        let mut errors = Vec::new();
        let line = self.port.line(&mut errors);
        let (packet, scripts) = match self.packet.read_with(&self.filter, &self.encode) {
            Ok(p) => p,
            Err(e) => {
                errors.extend(e);
                return Err(errors);
            }
        };
        let shape = self.shape.shape(true);
        let ins = in_schema(&packet);
        let outs = out_schema(&packet, shape);
        check_configured(self.in_schema.as_ref(), "in-schema", &ins, &mut errors);
        check_configured(self.out_schema.as_ref(), "out-schema", &outs, &mut errors);
        if !errors.is_empty() {
            return Err(errors);
        }
        Ok(Configured {
            link: Settings {
                line,
                packet: Arc::new(packet),
                shape,
                min_interval: self.unsolicited.min_interval(),
                only_changes: self.unsolicited.only_changes,
                max_buffered: self.unsolicited.max_buffered as usize,
                unsolicited_events: true,
            },
            scripts,
            in_schema: ins,
            out_schema: outs,
        })
    }
}

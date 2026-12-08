//! The command line (see `schema/launch_args.json`): the bootstrap arguments
//! and the serial sink's own; their checks report every problem.

use clap::Parser;
use flwrs_plugin::cli::Bootstrap;
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin_kit::serial::args::{
    CommandArgs, EncodeArgs, FilterArgs, PacketArgs, PortArgs, Scripts, check_configured,
};
use flwrs_plugin_kit::serial::event::{Shape, in_schema};
use flwrs_plugin_kit::serial::link::Settings;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// flwrs sink plugin: writes commands to a device on a serial port and
/// waits for their replies.
///
/// `flwrs-serial-sink in-schema [--packet <file>] [--encode <file>]` prints
/// the in schema those settings give (for a remote node's in_schema).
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
    pub encode: EncodeArgs,

    #[command(flatten)]
    pub commands: CommandArgs,

    /// JSON file: the node's in schema (set by the configurator from the packet schema)
    #[arg(long)]
    pub in_schema: Option<PathBuf>,
}

impl Args {
    /// The link's settings, the scripts and the in schema; every problem.
    pub fn settings(&self) -> Result<(Settings, Scripts, SchemaDefinition), Vec<String>> {
        let mut errors = Vec::new();
        let line = self.port.line(&mut errors);
        let (packet, scripts) = match self.packet.read_with(&FilterArgs::default(), &self.encode) {
            Ok(p) => p,
            Err(e) => {
                errors.extend(e);
                return Err(errors);
            }
        };
        let schema = in_schema(&packet);
        check_configured(self.in_schema.as_ref(), "in-schema", &schema, &mut errors);
        if !errors.is_empty() {
            return Err(errors);
        }
        Ok((
            Settings {
                line,
                packet: Arc::new(packet),
                shape: Shape::default(),
                min_interval: Duration::ZERO,
                only_changes: false,
                max_buffered: 1,
                // Messages that aren't replies are counted and logged.
                unsolicited_events: false,
            },
            scripts,
            schema,
        ))
    }
}

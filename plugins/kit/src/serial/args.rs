//! The settings the serial plugins share: on the command line (clap structs
//! the plugins flatten) and in their launch-args schemas ([`launch_args_schema`]
//! builds each plugin's `schema/launch_args.json`; the plugins' package tests
//! keep the files equal to it).

use super::event::{OnDecodeError, Shape};
use super::packet::{Codec, Packet};
use super::port::{FlowControl, LineSettings, Parity};
use clap::Parser;
use flwrs_plugin::cli::{read_json, read_text};
use flwrs_plugin::schema::payload::SchemaDefinition;
use flwrs_plugin::schema::rules;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::time::Duration;

#[derive(clap::Args, Debug, Clone)]
pub struct PortArgs {
    /// The serial port: /dev/ttyUSB0, /dev/ttyS1, /dev/cu.usbserial-…, COM3
    #[arg(long)]
    pub device: String,

    /// Speed (bits per second): any the system and the port's driver take
    #[arg(long, default_value_t = 9600, value_parser = clap::value_parser!(u32).range(1..))]
    pub baud: u32,

    /// Bits per character
    #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u8).range(5..=8))]
    pub data_bits: u8,

    #[arg(long, value_enum, default_value = "none")]
    pub parity: Parity,

    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=2))]
    pub stop_bits: u8,

    #[arg(long, value_enum, default_value = "none")]
    pub flow_control: FlowControl,
}

impl PortArgs {
    pub fn line(&self, errors: &mut Vec<String>) -> LineSettings {
        if self.device.trim().is_empty() {
            errors.push("--device: the serial port's path".into());
        }
        LineSettings {
            path: self.device.clone(),
            baud: self.baud,
            data_bits: self.data_bits,
            parity: self.parity,
            stop_bits: self.stop_bits,
            flow_control: self.flow_control,
        }
    }
}

/// The packet schema and the scripts that stand in for parts of it: what
/// the payload schemas follow from.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct PacketArgs {
    /// JSON file: the packet schema (the device's protocol)
    #[arg(long)]
    pub packet: Option<PathBuf>,

    /// Lua file: decodes messages (builds with Lua)
    #[arg(long)]
    pub decode: Option<PathBuf>,
}

/// The filter script (the source and the transform: they send events of
/// messages nobody asked for).
#[derive(clap::Args, Debug, Clone, Default)]
pub struct FilterArgs {
    /// Lua file: filters events of messages nobody asked for (builds with Lua)
    #[arg(long)]
    pub filter: Option<PathBuf>,
}

/// The command encoder script (the sink and the transform).
#[derive(clap::Args, Debug, Clone, Default)]
pub struct EncodeArgs {
    /// Lua file: encodes commands (builds with Lua)
    #[arg(long)]
    pub encode: Option<PathBuf>,
}

/// The scripts' code, read.
#[derive(Debug, Clone, Default)]
pub struct Scripts {
    pub decode: Option<String>,
    pub filter: Option<String>,
    pub encode: Option<String>,
}

impl Scripts {
    pub fn any(&self) -> bool {
        self.decode.is_some() || self.filter.is_some() || self.encode.is_some()
    }

    /// The link's hooks: the decode and filter scripts, or the schema alone.
    pub fn hooks(&self) -> Result<Box<dyn super::link::Hooks>, String> {
        #[cfg(feature = "serial-lua")]
        if self.decode.is_some() || self.filter.is_some() {
            return Ok(Box::new(super::script::LuaHooks::new(
                self.decode.as_deref(),
                self.filter.as_deref(),
            )?));
        }
        if self.decode.is_some() || self.filter.is_some() {
            return Err("decode and filter scripts need a build with Lua".into());
        }
        Ok(Box::new(super::link::SchemaHooks))
    }
}

/// The hooks' parameters (see `script`).
pub const DECODE_PARAMS: [&str; 3] = ["bytes", "body", "state"];
pub const FILTER_PARAMS: [&str; 2] = ["event", "state"];
pub const ENCODE_PARAMS: [&str; 3] = ["command", "values", "state"];

/// Whether this build runs Lua hooks.
pub const LUA: bool = cfg!(feature = "serial-lua");

impl PacketArgs {
    /// The packet schema and the scripts; every problem.
    pub fn read(&self) -> Result<(Packet, Scripts), Vec<String>> {
        self.read_with(&FilterArgs::default(), &EncodeArgs::default())
    }

    /// With a filter and an encode script.
    pub fn read_with(
        &self,
        filter: &FilterArgs,
        encode: &EncodeArgs,
    ) -> Result<(Packet, Scripts), Vec<String>> {
        let mut errors = Vec::new();
        let mut text = |path: &Option<PathBuf>, flag: &str| {
            path.as_ref().and_then(|p| match read_text(p) {
                Ok(t) => Some(t),
                Err(e) => {
                    errors.push(format!("--{flag}: {e}"));
                    None
                }
            })
        };
        let scripts = Scripts {
            decode: text(&self.decode, "decode"),
            filter: text(&filter.filter, "filter"),
            encode: text(&encode.encode, "encode"),
        };
        if scripts.any() && !LUA {
            errors.push(
                "decode, filter and encode scripts need a build with Lua (cargo feature lua)"
                    .into(),
            );
        }
        #[cfg(feature = "serial-lua")]
        for (code, label, params) in [
            (&scripts.decode, "decode", &DECODE_PARAMS[..]),
            (&scripts.filter, "filter", &FILTER_PARAMS[..]),
            (&scripts.encode, "encode", &ENCODE_PARAMS[..]),
        ] {
            if let Some(code) = code
                && let Err(e) = super::script::check(label, code, params)
            {
                errors.push(format!("{label}: {e}"));
            }
        }
        let codec = Codec {
            lua_decode: scripts.decode.is_some(),
            lua_encode: scripts.encode.is_some(),
        };
        let packet = match &self.packet {
            None if codec != Codec::default() => {
                errors.push(
                    "decode and encode scripts need a packet schema: the fields they fill or read"
                        .into(),
                );
                None
            }
            None => Some(Packet::raw()),
            Some(path) => match read_json::<Value>(path) {
                Ok(value) => match Packet::parse_with(&value, codec) {
                    Ok(p) => Some(p),
                    Err(e) => {
                        errors.extend(e);
                        None
                    }
                },
                Err(e) => {
                    errors.push(format!("--packet: {e}"));
                    None
                }
            },
        };
        match packet {
            Some(p) if errors.is_empty() => Ok((p, scripts)),
            _ => Err(errors),
        }
    }
}

/// How events from the device look.
#[derive(clap::Args, Debug, Clone)]
pub struct ShapeArgs {
    /// Decoded events also carry the message's bytes (raw)
    #[arg(long)]
    pub include_raw: bool,

    /// A message the packet schema doesn't fit: sent with raw and
    /// decode_error, dropped, or logged as an error
    #[arg(long, value_enum, default_value = "raw")]
    pub on_decode_error: OnDecodeError,
}

impl ShapeArgs {
    pub fn shape(&self, reply_to: bool) -> Shape {
        Shape {
            include_raw: self.include_raw,
            on_decode_error: self.on_decode_error,
            reply_to,
        }
    }
}

/// Messages nobody asked for.
#[derive(clap::Args, Debug, Clone)]
pub struct UnsolicitedArgs {
    /// At most one event per message type in this many ms (0 = every message)
    #[arg(long, default_value_t = 0)]
    pub min_interval_ms: u64,

    /// Only messages whose values changed since their type's last event
    #[arg(long)]
    pub only_changes: bool,

    /// Events kept while the hub is slower than the port (then the oldest go)
    #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u64).range(1..=1_000_000))]
    pub max_buffered: u64,
}

impl UnsolicitedArgs {
    pub fn min_interval(&self) -> Duration {
        Duration::from_millis(self.min_interval_ms)
    }
}

/// Commands.
#[derive(clap::Args, Debug, Clone)]
pub struct CommandArgs {
    /// A command the hub delivers again after the plugin restarted or lost
    /// its connection is written again (it may have reached the device
    /// already); unless a command type says otherwise
    #[arg(long)]
    pub retry_on_restart: bool,
}

/// `--in-schema` / `--out-schema` given (set by the configurator): they must
/// be what the settings give, or the node was configured for other settings.
pub fn check_configured(
    path: Option<&PathBuf>,
    flag: &str,
    schema: &SchemaDefinition,
    errors: &mut Vec<String>,
) {
    let Some(path) = path else { return };
    let configured: Result<Value, String> = read_json(path);
    let same = configured
        .ok()
        .and_then(|c| rules::parse_json(&c.to_string()).ok())
        .is_some_and(|c| rules::diff(&c, schema).is_empty());
    if !same {
        errors.push(format!(
            "--{flag} doesn't match the packet schema and settings (run the node's configurator again)"
        ));
    }
}

/// The payload schemas' subcommand: `in-schema` / `out-schema` with the
/// settings they follow from.
#[derive(Parser, Debug)]
pub struct SchemaArgs {
    #[command(flatten)]
    pub packet: PacketArgs,

    #[command(flatten)]
    pub encode: EncodeArgs,

    #[command(flatten)]
    pub shape: ShapeArgs,
}

// ---------------------------------------------------------------------------
// The launch-args schema.

/// Settings a plugin has, in the order its schema lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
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
}

fn code(params: &[&str], signature: &str, file: &str, title: &str, description: &str) -> Value {
    json!({
        "title": title,
        "description": description,
        "type": "string",
        "minLength": 1,
        "contentMediaType": "text/x-lua",
        "x-flwrs-launch": {"via": "file", "file_name": file},
        "x-flwrs-code": {"language": "lua", "params": params, "signature": signature},
        "x-flwrs-widget": "code",
        "x-flwrs-group": "Scripts",
        "x-flwrs-advanced": true
    })
}

fn properties(part: Part, template: Option<&str>) -> Vec<(&'static str, Value)> {
    match part {
        Part::Port => vec![
            (
                "device",
                json!({
                    "type": "string", "minLength": 1, "title": "Port",
                    "description": "The serial port: /dev/ttyUSB0, /dev/ttyS1, /dev/cu.usbserial-…, COM3",
                    "x-flwrs-device": {"kind": "serial"}
                }),
            ),
            (
                "baud",
                json!({
                    "type": "integer", "minimum": 1, "maximum": u32::MAX, "default": 9600, "title": "Speed",
                    "description": "Bits per second: any the system and the port's driver take (opening the port fails otherwise)"
                }),
            ),
            (
                "data_bits",
                json!({"type": "integer", "minimum": 5, "maximum": 8, "default": 8, "title": "Data bits", "x-flwrs-group": "Line"}),
            ),
            (
                "parity",
                json!({"enum": ["none", "even", "odd"], "default": "none", "title": "Parity", "x-flwrs-group": "Line"}),
            ),
            (
                "stop_bits",
                json!({"type": "integer", "minimum": 1, "maximum": 2, "default": 1, "title": "Stop bits", "x-flwrs-group": "Line"}),
            ),
            (
                "flow_control",
                json!({
                    "enum": ["none", "hardware", "software"], "default": "none", "title": "Flow control",
                    "description": "hardware: RTS/CTS; software: XON/XOFF", "x-flwrs-group": "Line"
                }),
            ),
        ],
        Part::Packet => {
            let mut p = json!({
                "$ref": "#/$defs/packet",
                "title": "Packet schema",
                "description": "The device's protocol: how messages are cut out of the stream (framing), decoded (fields, or message types picked by their constant fields), the commands it takes and their replies. Left out: messages end at quiet gaps and are sent as bytes; commands are written as they come.",
                "x-flwrs-launch": {"via": "file", "file_name": "packet.json"}
            });
            if let Some(t) = template {
                p["x-flwrs-template"] = json!(t);
            }
            vec![("packet", p)]
        }
        Part::Decode => vec![(
            "decode",
            code(
                &DECODE_PARAMS,
                "fun(bytes: string, body: string, state: table): table|nil",
                "decode.lua",
                "Decode script",
                "Lua (builds with Lua): decodes a message instead of the packet schema. bytes: the whole message; body: without the framing's parts. Return a table of the fields the packet schema declares (with message types, plus message = the type's name), or nil to drop it. state lasts as long as the plugin.",
            ),
        )],
        Part::Filter => vec![(
            "filter",
            code(
                &FILTER_PARAMS,
                "fun(event: Out, state: table): boolean",
                "filter.lua",
                "Filter script",
                "Lua (builds with Lua): runs on each event of a message nobody asked for, before it's sent; return true to send it. state lasts as long as the plugin.",
            ),
        )],
        Part::Encode => vec![(
            "encode",
            code(
                &ENCODE_PARAMS,
                "fun(command: string, values: table, state: table): string",
                "encode.lua",
                "Encode script",
                "Lua (builds with Lua): writes a command's body instead of the packet schema (the command framing goes around it). command: the command type's name; values: its fields. Return the bytes as a string. state lasts as long as the plugin.",
            ),
        )],
        Part::Shape => vec![
            (
                "include_raw",
                json!({"type": "boolean", "default": false, "title": "Include raw bytes", "description": "Decoded events also carry the message's bytes (raw)"}),
            ),
            (
                "on_decode_error",
                json!({
                    "enum": ["raw", "drop", "error"], "default": "raw", "title": "When decoding fails",
                    "description": "raw: sent with raw and decode_error (its fields null); drop: counted and logged once a minute; error: logged as an error each time"
                }),
            ),
        ],
        Part::Unsolicited => vec![
            (
                "min_interval_ms",
                json!({"type": "integer", "minimum": 0, "default": 0, "title": "Minimum interval (ms)", "description": "At most one event per message type in this long (0 = every message)"}),
            ),
            (
                "only_changes",
                json!({"type": "boolean", "default": false, "title": "Only changes", "description": "Only messages whose values changed since their type's last event"}),
            ),
            (
                "max_buffered",
                json!({
                    "type": "integer", "minimum": 1, "maximum": 1_000_000, "default": 1000, "title": "Buffer",
                    "description": "Events kept while the hub is slower than the port; then the oldest go", "x-flwrs-advanced": true
                }),
            ),
        ],
        Part::Commands => vec![(
            "retry_on_restart",
            json!({
                "type": "boolean", "default": false, "title": "Retry on restart",
                "description": "A command the hub delivers again after the plugin restarted or lost its connection is written again. It may have reached the device already: leave it off for commands that mustn't run twice (a relative move). Command types can say otherwise (retry_on_restart). The plugin never guarantees a command reached the device."
            }),
        )],
        Part::InSchema => vec![(
            "in_schema",
            json!({
                "type": "object", "readOnly": true, "title": "In schema (derived)",
                "description": "Set by the plugin's configurator from the packet schema: the command events it takes.",
                "x-flwrs-launch": {"via": "file", "file_name": "in_schema.json"}, "x-flwrs-advanced": true
            }),
        )],
        Part::OutSchema => vec![(
            "out_schema",
            json!({
                "type": "object", "readOnly": true, "title": "Out schema (derived)",
                "description": "Set by the plugin's configurator from the packet schema, include_raw and on_decode_error.",
                "x-flwrs-launch": {"via": "file", "file_name": "out_schema.json"}, "x-flwrs-advanced": true
            }),
        )],
    }
}

/// A plugin's launch-args schema: its parts, in order.
pub fn launch_args_schema(title: &str, parts: &[Part], template: Option<&str>) -> Value {
    let mut props = Map::new();
    let mut order = 0;
    for part in parts {
        for (key, mut value) in properties(*part, template) {
            order += 1;
            value["x-flwrs-order"] = json!(order);
            props.insert(key.to_string(), value);
        }
    }
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": title,
        "type": "object",
        "additionalProperties": false,
        "required": ["device"],
        "properties": props,
        "$defs": packet_defs()
    })
}

/// The packet schema as JSON Schema.
pub fn packet_defs() -> Value {
    let hex = json!({
        "type": "string",
        "pattern": "^\\s*(0[xX])?[0-9A-Fa-f]{2}([\\s,:]*(0[xX])?[0-9A-Fa-f]{2})*\\s*$",
        "description": "Hex bytes: \"5A 5A\", \"5a5a\", \"0x5A,0x5A\""
    });
    let name = json!({"type": "string", "pattern": "^[A-Za-z_][A-Za-z0-9_]{0,63}$"});
    let mut types: Vec<String> = vec!["u1".into(), "s1".into()];
    for s in ["u", "s"] {
        for n in [2, 4, 8] {
            for e in ["le", "be"] {
                types.push(format!("{s}{n}{e}"));
            }
        }
    }
    for t in [
        "f4le", "f4be", "f8le", "f8be", "bytes", "str", "skip", "int", "uint", "float", "bool",
    ] {
        types.push(t.into());
    }
    let checksum = json!({
        "type": "object", "additionalProperties": false, "required": ["algorithm"],
        "properties": {
            "algorithm": {"enum": ["sum8", "twos8", "xor8", "crc8", "crc8_maxim", "crc16_modbus", "crc16_ccitt", "crc16_xmodem", "crc32"]},
            "include_sync": {"type": "boolean", "default": true, "description": "The sum covers the sync (start) bytes too"},
            "endian": {"enum": ["le", "be"]}
        }
    });
    let max_size = json!({"type": "integer", "minimum": 1, "maximum": 65536, "default": 4096});
    let frame_timeout = json!({"type": "integer", "minimum": 1, "maximum": 60000, "default": 1000});
    json!({
        "hex": hex,
        "name": name,
        "field": {
            "type": "object", "additionalProperties": false, "required": ["name", "type"],
            "description": "A value in a message or command. Binary framing: read from (or written to) the body (after the sync bytes, before the checksum), one after the other unless `at` says where. Lines: from the pattern's named group. Text commands: into the format's {placeholder}.",
            "properties": {
                "name": {"$ref": "#/$defs/name"},
                "type": {"enum": types, "description": "Binary: u1 s1 u2le … s8be (integers), f4le … f8be (floats), bytes, str, skip. Lines, text commands and scripts' fields: str, int, uint, float, bool (scripts: bytes too)."},
                "at": {"type": "integer", "minimum": 0, "description": "Byte offset in the body (binary)"},
                "size": {"oneOf": [{"type": "integer", "minimum": 1, "maximum": 65536}, {"type": "string", "minLength": 1}], "description": "bytes / str / skip: a number of bytes, \"rest\", or the name of an earlier integer field"},
                "mask": {"type": "integer", "minimum": 1},
                "shift": {"type": "integer", "minimum": 0, "maximum": 63},
                "septets": {"type": "boolean", "description": "Each byte holds 7 bits (MIDI, Pololu): u2le is a 14-bit value"},
                "scale": {"type": "number", "not": {"const": 0}},
                "add": {"type": "number"},
                "const": {"description": "The value this field has (messages: what picks the type)"},
                "default": {"description": "Commands: the value when the event leaves the field out"},
                "auto": {"const": "length", "description": "Commands: the framing's length field, filled in"},
                "enum": {"type": "object", "additionalProperties": {"type": "string"}, "description": "Integer values → names (the event carries the name)"},
                "emit": {"type": "boolean", "default": true},
                "trim": {"type": "boolean", "default": true},
                "group": {"$ref": "#/$defs/name", "description": "Lines: the pattern's group (default: the field's name)"},
                "description": {"type": "string"}
            }
        },
        "message": {
            "type": "object", "additionalProperties": false, "required": ["name"],
            "properties": {
                "name": {"$ref": "#/$defs/name"},
                "pattern": {"type": "string"},
                "fields": {"type": "array", "items": {"$ref": "#/$defs/field"}},
                "description": {"type": "string"}
            }
        },
        "reply": {
            "oneOf": [
                {"const": "none", "description": "Nothing to wait for"},
                {
                    "type": "object", "additionalProperties": false,
                    "properties": {
                        "expect": {"type": "array", "minItems": 1, "items": {"$ref": "#/$defs/name"}, "description": "Message types that end the exchange (default: any message)"},
                        "interim": {"type": "array", "items": {"$ref": "#/$defs/name"}, "description": "Message types that come first and don't end it (an acknowledgement)"},
                        "error": {"type": "array", "items": {"$ref": "#/$defs/name"}, "description": "Message types that end it as a failure"},
                        "match": {"type": "array", "items": {"$ref": "#/$defs/name"}, "description": "Fields a reply has with the command's values (an address, an id)"},
                        "timeout_ms": {"type": "integer", "minimum": 1, "maximum": 600000, "default": 1000},
                        "retries": {"type": "integer", "minimum": 0, "maximum": 10, "default": 0}
                    }
                }
            ]
        },
        "command": {
            "type": "object", "additionalProperties": false, "required": ["name"],
            "properties": {
                "name": {"$ref": "#/$defs/name"},
                "format": {"type": "string", "description": "Text commands: the text, with {field} or {field:[<>][0][width][.precision][dxXobfesc]} placeholders"},
                "fields": {"type": "array", "items": {"$ref": "#/$defs/field"}},
                "reply": {"$ref": "#/$defs/reply"},
                "retry_on_restart": {"type": "boolean", "description": "Overrides the node's retry_on_restart for this command"},
                "description": {"type": "string"}
            }
        },
        "framing": {"oneOf": [
            {"type": "object", "additionalProperties": false, "required": ["type"], "title": "Quiet gaps", "properties": {
                "type": {"const": "idle"},
                "gap_ms": {"type": "integer", "minimum": 1, "maximum": 10000, "default": 20},
                "max_size": max_size
            }},
            {"type": "object", "additionalProperties": false, "required": ["type"], "title": "Lines", "properties": {
                "type": {"const": "lines"},
                "delimiter": {"type": "string", "minLength": 1, "default": "\n"},
                "strip_cr": {"type": "boolean", "default": true},
                "skip_empty": {"type": "boolean", "default": true},
                "max_size": max_size
            }},
            {"type": "object", "additionalProperties": false, "required": ["type"], "title": "Binary", "properties": {
                "type": {"const": "binary"},
                "sync": {"$ref": "#/$defs/hex"},
                "size": {"type": "integer", "minimum": 1, "maximum": 65536},
                "length": {"type": "object", "additionalProperties": false, "required": ["at", "type"], "properties": {
                    "at": {"type": "integer", "minimum": 0},
                    "type": {"enum": ["u1", "u2le", "u2be", "u4le", "u4be"]},
                    "counts": {"enum": ["rest", "message"], "default": "rest"},
                    "extra": {"type": "integer"}
                }},
                "checksum": checksum,
                "end": {"$ref": "#/$defs/hex"},
                "max_size": max_size,
                "frame_timeout_ms": frame_timeout
            }},
            {"type": "object", "additionalProperties": false, "required": ["type", "end"], "title": "Start and end bytes", "properties": {
                "type": {"const": "delimited"},
                "start": {"$ref": "#/$defs/hex"},
                "end": {"$ref": "#/$defs/hex"},
                "checksum": checksum,
                "max_size": max_size,
                "frame_timeout_ms": frame_timeout
            }}
        ]},
        "packet": {
            "type": "object", "additionalProperties": false,
            "not": {"required": ["fields", "messages"]},
            "properties": {
                "description": {"type": "string"},
                "framing": {"$ref": "#/$defs/framing"},
                "command_framing": {"$ref": "#/$defs/framing", "description": "How commands are framed, when it differs from framing"},
                "pattern": {"type": "string", "description": "Lines: a regular expression with named groups"},
                "fields": {"type": "array", "items": {"$ref": "#/$defs/field"}},
                "messages": {"type": "array", "minItems": 1, "items": {"$ref": "#/$defs/message"}},
                "commands": {"type": "array", "minItems": 1, "items": {"$ref": "#/$defs/command"}},
                "reply": {"$ref": "#/$defs/reply", "description": "The reply to a command, unless the command says otherwise"},
                "echo": {"type": "boolean", "default": false, "description": "The device echoes what it's sent: the echo isn't a reply"},
                "min_gap_ms": {"type": "integer", "minimum": 0, "maximum": 60000, "default": 0, "description": "The least time between one command's exchange and the next"},
                "init": {"$ref": "#/$defs/hex", "description": "Bytes written once the port opens"},
                "poll": {"type": "object", "additionalProperties": false, "required": ["data", "every_ms"], "properties": {
                    "data": {"$ref": "#/$defs/hex"},
                    "every_ms": {"type": "integer", "minimum": 10}
                }, "description": "Bytes written at an interval (devices that answer requests)"}
            }
        }
    })
}

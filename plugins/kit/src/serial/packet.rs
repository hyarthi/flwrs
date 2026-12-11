//! The packet schema (the serial plugins' `packet` setting): a device's
//! protocol. How the byte stream is cut into messages (`framing`), how the
//! messages the device sends are decoded (`fields`, or `messages` for a device
//! that sends several types), the commands it takes (`commands`, framed by
//! `command_framing` or the same framing), and what a command's reply is
//! (`reply`). Parsed from JSON and checked as a whole: every problem is
//! reported, with its path.
//!
//! Positions: a binary message's fields are read from its **body**, the bytes
//! after the sync (start) bytes and before the checksum (and end bytes). A
//! field without `at` starts where the previous one ended. A length field's
//! `at` counts in the body too. Commands are written the same way round.

use super::checksum::{Algorithm, Endian};
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// Keys the plugins themselves put into an event from the device.
pub const RESERVED: [&str; 5] = ["receive_time", "raw", "decode_error", "message", "reply_to"];

/// Keys of a command event that aren't command types.
pub const COMMAND_RESERVED: [&str; 3] = ["command", "data", "text"];

/// The largest message any framing accepts.
pub const MAX_SIZE_LIMIT: usize = 65_536;

// ---------------------------------------------------------------------------
// The JSON shape.

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct PacketSpec {
    #[serde(default)]
    pub framing: FramingSpec,
    /// How commands are framed, when it differs from `framing`.
    pub command_framing: Option<FramingSpec>,
    /// Lines only: the pattern the fields are read from.
    pub pattern: Option<String>,
    pub fields: Option<Vec<FieldSpec>>,
    pub messages: Option<Vec<MessageSpec>>,
    pub commands: Option<Vec<CommandSpec>>,
    /// The reply to a command, unless the command says otherwise.
    pub reply: Option<ReplySetting>,
    /// The device echoes what it's sent: the echo isn't a reply.
    #[serde(default)]
    pub echo: bool,
    /// The least time between the end of one command's exchange and the next.
    #[serde(default)]
    pub min_gap_ms: u64,
    /// Bytes (hex) written once each time the port is opened.
    pub init: Option<String>,
    /// Bytes (hex) written at an interval: a request for devices that answer.
    pub poll: Option<PollSpec>,
    /// For people.
    pub description: Option<String>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FramingSpec {
    Idle(IdleSpec),
    Lines(LinesSpec),
    Binary(BinarySpec),
    Delimited(DelimitedSpec),
}

impl Default for FramingSpec {
    fn default() -> Self {
        Self::Idle(IdleSpec {
            gap_ms: default_gap(),
            max_size: default_max(),
        })
    }
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct IdleSpec {
    #[serde(default = "default_gap")]
    pub gap_ms: u64,
    #[serde(default = "default_max")]
    pub max_size: usize,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct LinesSpec {
    #[serde(default = "default_delimiter")]
    pub delimiter: String,
    #[serde(default = "yes")]
    pub strip_cr: bool,
    #[serde(default = "yes")]
    pub skip_empty: bool,
    #[serde(default = "default_max")]
    pub max_size: usize,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct BinarySpec {
    pub sync: Option<String>,
    pub size: Option<usize>,
    pub length: Option<LengthSpec>,
    pub checksum: Option<ChecksumSpec>,
    /// Bytes (hex) each message ends with, after the checksum.
    pub end: Option<String>,
    #[serde(default = "default_max")]
    pub max_size: usize,
    #[serde(default = "default_frame_timeout")]
    pub frame_timeout_ms: u64,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct DelimitedSpec {
    /// Bytes (hex) each message starts with.
    pub start: Option<String>,
    /// Bytes (hex) each message ends with; they don't occur inside one.
    pub end: String,
    pub checksum: Option<ChecksumSpec>,
    #[serde(default = "default_max")]
    pub max_size: usize,
    #[serde(default = "default_frame_timeout")]
    pub frame_timeout_ms: u64,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct LengthSpec {
    pub at: usize,
    #[serde(rename = "type")]
    pub field_type: String,
    #[serde(default)]
    pub counts: Counts,
    #[serde(default)]
    pub extra: i64,
}

#[derive(Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Counts {
    /// The value counts the bytes after the length field.
    #[default]
    Rest,
    /// The value counts the whole message, sync bytes and checksum included.
    Message,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct ChecksumSpec {
    pub algorithm: Algorithm,
    #[serde(default = "yes")]
    pub include_sync: bool,
    pub endian: Option<Endian>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct PollSpec {
    pub data: String,
    pub every_ms: u64,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct MessageSpec {
    pub name: String,
    pub pattern: Option<String>,
    #[serde(default)]
    pub fields: Vec<FieldSpec>,
    pub description: Option<String>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct CommandSpec {
    pub name: String,
    /// Text commands: the text, with `{field}` / `{field:spec}` placeholders.
    pub format: Option<String>,
    #[serde(default)]
    pub fields: Vec<FieldSpec>,
    pub reply: Option<ReplySetting>,
    /// Whether a command the hub delivers again, after the plugin restarted
    /// or lost its connection, is written again (it may have been already).
    pub retry_on_restart: Option<bool>,
    pub description: Option<String>,
}

#[derive(Deserialize, Debug)]
#[serde(untagged)]
pub enum ReplySetting {
    /// `"none"`: nothing to wait for.
    Word(String),
    Rule(ReplySpec),
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct ReplySpec {
    /// Message types that end the exchange (default: any message).
    pub expect: Option<Vec<String>>,
    /// Message types that come first and don't end it (an acknowledgement).
    #[serde(default)]
    pub interim: Vec<String>,
    /// Message types that end it as a failure.
    #[serde(default)]
    pub error: Vec<String>,
    /// Fields a reply has with the command's values (an address, an id).
    #[serde(default, rename = "match")]
    pub matching: Vec<String>,
    #[serde(default = "default_reply_timeout")]
    pub timeout_ms: u64,
    /// Writes again after a timeout.
    #[serde(default)]
    pub retries: u32,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct FieldSpec {
    pub name: String,
    #[serde(rename = "type")]
    pub field_type: String,
    pub at: Option<usize>,
    pub size: Option<SizeSpec>,
    pub mask: Option<u64>,
    pub shift: Option<u32>,
    /// Each byte holds 7 bits (MIDI, Pololu): `u2le` is a 14-bit value.
    pub septets: Option<bool>,
    pub scale: Option<f64>,
    pub add: Option<f64>,
    #[serde(rename = "const")]
    pub constant: Option<Value>,
    /// Commands: the value when the event leaves the field out.
    pub default: Option<Value>,
    /// Commands: `"length"`, the framing's length, filled in.
    pub auto: Option<String>,
    #[serde(rename = "enum")]
    pub names: Option<BTreeMap<String, String>>,
    pub emit: Option<bool>,
    pub trim: Option<bool>,
    pub group: Option<String>,
    pub description: Option<String>,
}

#[derive(Deserialize, Debug)]
#[serde(untagged)]
pub enum SizeSpec {
    Bytes(usize),
    /// `"rest"`, or the name of an earlier integer field holding the size.
    Named(String),
}

fn default_gap() -> u64 {
    20
}
fn default_max() -> usize {
    4096
}
fn default_delimiter() -> String {
    "\n".into()
}
fn default_frame_timeout() -> u64 {
    1000
}
fn default_reply_timeout() -> u64 {
    1000
}
fn yes() -> bool {
    true
}

// ---------------------------------------------------------------------------
// The checked model.

/// Which parts a Lua script does instead of the schema.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Codec {
    /// The script decodes messages: their fields only declare names and types.
    pub lua_decode: bool,
    /// The script encodes commands' bodies: their fields only declare names
    /// and types.
    pub lua_encode: bool,
}

#[derive(Debug, Clone)]
pub struct Packet {
    pub framing: Framing,
    pub command_framing: Framing,
    pub layout: Layout,
    pub commands: Commands,
    /// The reply to a raw command (and the commands' default).
    pub reply: Reply,
    pub echo: bool,
    pub min_gap: Duration,
    pub init: Vec<u8>,
    pub poll: Option<(Vec<u8>, Duration)>,
    pub codec: Codec,
}

#[derive(Debug, Clone)]
pub enum Framing {
    /// A message ends when the line has been quiet for `gap`.
    Idle {
        gap: Duration,
        max_size: usize,
    },
    Lines {
        delimiter: Vec<u8>,
        strip_cr: bool,
        skip_empty: bool,
        max_size: usize,
    },
    Binary(Binary),
    Delimited(Delimited),
}

#[derive(Debug, Clone)]
pub struct Binary {
    pub sync: Vec<u8>,
    pub size: MessageSize,
    pub checksum: Option<Checksum>,
    pub end: Vec<u8>,
    pub max_size: usize,
    /// A partial message is dropped after this long without bytes.
    pub frame_timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct Delimited {
    pub start: Vec<u8>,
    pub end: Vec<u8>,
    pub checksum: Option<Checksum>,
    pub max_size: usize,
    pub frame_timeout: Duration,
}

#[derive(Debug, Clone)]
pub enum MessageSize {
    Fixed(usize),
    Length {
        /// From the start of the message (sync bytes included).
        offset: usize,
        int: IntType,
        counts: Counts,
        extra: i64,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct Checksum {
    pub algorithm: Algorithm,
    pub include_sync: bool,
    pub endian: Endian,
}

#[derive(Debug, Clone)]
pub enum Layout {
    /// No decoding: each message's bytes (or text).
    Raw,
    /// One message type: its fields are the event's.
    Single(Message),
    /// Several types: the first whose constants (and pattern) match.
    Messages(Vec<Message>),
}

#[derive(Debug, Clone)]
pub struct Message {
    pub name: String,
    pub pattern: Option<Regex>,
    pub fields: Vec<Field>,
    pub description: Option<String>,
}

#[derive(Debug, Clone)]
pub enum Commands {
    /// No command types: events carry the bytes (`data`) or text (`text`).
    Raw,
    Types(Vec<Command>),
}

#[derive(Debug, Clone)]
pub struct Command {
    pub name: String,
    pub format: Option<Format>,
    pub fields: Vec<Field>,
    pub reply: Reply,
    pub retry_on_restart: Option<bool>,
    pub description: Option<String>,
}

#[derive(Debug, Clone)]
pub enum Reply {
    None,
    Wait(ReplyRule),
}

#[derive(Debug, Clone)]
pub struct ReplyRule {
    /// `None`: any message ends it.
    pub expect: Option<Vec<String>>,
    pub interim: Vec<String>,
    pub error: Vec<String>,
    pub matching: Vec<String>,
    pub timeout: Duration,
    pub retries: u32,
}

#[derive(Debug, Clone)]
pub struct Field {
    pub name: String,
    pub wire_type: WireType,
    pub at: Option<usize>,
    pub size: Size,
    pub mask: Option<u64>,
    pub shift: u32,
    pub septets: bool,
    pub scale: Option<f64>,
    pub add: Option<f64>,
    pub constant: Option<Const>,
    pub default: Option<Const>,
    /// The framing's length is written here (commands).
    pub auto_length: bool,
    pub names: Option<BTreeMap<i128, String>>,
    pub emit: bool,
    pub trim: bool,
    /// Lines: the pattern's group the value comes from.
    pub group: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntType {
    pub bytes: usize,
    pub signed: bool,
    pub little: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireType {
    Int(IntType),
    Float { bytes: usize, little: bool },
    Bytes,
    Str,
    Skip,
    TextStr,
    TextInt,
    TextUint,
    TextFloat,
    TextBool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Size {
    /// The type's own (numbers), or none (text).
    Natural,
    Fixed(usize),
    /// To the end of the body.
    Rest,
    /// The value of the earlier field at this index.
    From(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Const {
    Int(i128),
    Float(f64),
    Bytes(Vec<u8>),
    Str(String),
    Bool(bool),
}

/// A text command's `format`: literal text and placeholders.
#[derive(Debug, Clone, PartialEq)]
pub struct Format(pub Vec<Piece>);

#[derive(Debug, Clone, PartialEq)]
pub enum Piece {
    Text(String),
    Value { field: String, spec: Spec },
}

/// `{name:spec}`: `[0][width][.precision][type]`, type one of `d x X o b f
/// e s c`; `<` or `>` before the width aligns (right by default for
/// numbers, left for text).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Spec {
    pub zero: bool,
    pub left: Option<bool>,
    pub width: usize,
    pub precision: Option<usize>,
    pub conversion: Option<char>,
}

impl WireType {
    pub fn is_text(self) -> bool {
        matches!(
            self,
            Self::TextStr | Self::TextInt | Self::TextUint | Self::TextFloat | Self::TextBool
        )
    }

    pub fn is_integer(self) -> bool {
        matches!(self, Self::Int(_) | Self::TextInt | Self::TextUint)
    }

    fn is_number(self) -> bool {
        self.is_integer() || matches!(self, Self::Float { .. } | Self::TextFloat)
    }
}

impl Field {
    /// Whether this field's constant picks the message (messages mode).
    pub fn selects(&self) -> bool {
        self.constant.is_some()
    }

    /// Whether a command event carries this field.
    pub fn from_event(&self) -> bool {
        self.constant.is_none() && !self.auto_length && self.wire_type != WireType::Skip
    }
}

impl Command {
    /// The fields an event of this type carries.
    pub fn event_fields(&self) -> impl Iterator<Item = &Field> {
        self.fields.iter().filter(|f| f.from_event())
    }
}

/// An integer type name: `u1`, `s1`, `u2le` … `s8be`.
pub fn int_type(name: &str) -> Option<IntType> {
    let signed = match name.as_bytes().first() {
        Some(b'u') => false,
        Some(b's') => true,
        _ => return None,
    };
    let rest = &name[1..];
    let (digits, order) = rest.split_at(
        rest.find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len()),
    );
    let bytes: usize = digits.parse().ok()?;
    let little = match (bytes, order) {
        (1, "") => true,
        (2 | 4 | 8, "le") => true,
        (2 | 4 | 8, "be") => false,
        _ => return None,
    };
    Some(IntType {
        bytes,
        signed,
        little,
    })
}

/// Which field types a place takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TypeSet {
    /// Binary messages and commands.
    Binary,
    /// Lines and text commands.
    Text,
    /// Fields a Lua script fills or reads: value types only.
    Lua,
}

fn wire_type_of(name: &str, types: TypeSet) -> Option<WireType> {
    match types {
        TypeSet::Binary => binary_type(name),
        TypeSet::Text => text_type(name),
        TypeSet::Lua => text_type(name).or((name == "bytes").then_some(WireType::Bytes)),
    }
}

fn binary_type(name: &str) -> Option<WireType> {
    if let Some(int) = int_type(name) {
        return Some(WireType::Int(int));
    }
    Some(match name {
        "f4le" => WireType::Float {
            bytes: 4,
            little: true,
        },
        "f4be" => WireType::Float {
            bytes: 4,
            little: false,
        },
        "f8le" => WireType::Float {
            bytes: 8,
            little: true,
        },
        "f8be" => WireType::Float {
            bytes: 8,
            little: false,
        },
        "bytes" => WireType::Bytes,
        "str" => WireType::Str,
        "skip" => WireType::Skip,
        _ => return None,
    })
}

fn text_type(name: &str) -> Option<WireType> {
    Some(match name {
        "str" => WireType::TextStr,
        "int" => WireType::TextInt,
        "uint" => WireType::TextUint,
        "float" => WireType::TextFloat,
        "bool" => WireType::TextBool,
        _ => return None,
    })
}

/// Hex bytes: `"5A 5A"`, `"5a5a"`, `"0x5A,0x5A"`.
pub fn parse_hex(text: &str) -> Result<Vec<u8>, String> {
    let digits: String = text
        .replace("0x", "")
        .replace("0X", "")
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ',' && *c != ':')
        .collect();
    if digits.is_empty() || !digits.len().is_multiple_of(2) {
        return Err(format!("{text:?} isn't hex bytes (e.g. \"5A 5A\")"));
    }
    (0..digits.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&digits[i..i + 2], 16)
                .map_err(|_| format!("{text:?} isn't hex bytes (e.g. \"5A 5A\")"))
        })
        .collect()
}

/// Bytes as hex for messages: `5A 5A 45`, cut after 32.
pub fn hex(bytes: &[u8]) -> String {
    let shown: Vec<String> = bytes.iter().take(32).map(|b| format!("{b:02X}")).collect();
    let more = if bytes.len() > 32 { " …" } else { "" };
    format!("{}{more}", shown.join(" "))
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.len() <= 64
}

// ---------------------------------------------------------------------------
// Checking.

impl Packet {
    /// No packet schema: messages cut by quiet gaps, not decoded; commands
    /// written as they come.
    pub fn raw() -> Self {
        Self::check(PacketSpec::default(), Codec::default()).expect("the default packet is valid")
    }

    /// Parses and checks a packet schema (JSON); every problem, with its path.
    pub fn parse(value: &Value) -> Result<Self, Vec<String>> {
        Self::parse_with(value, Codec::default())
    }

    /// Parses and checks a packet schema whose decoding or encoding a script does.
    pub fn parse_with(value: &Value, codec: Codec) -> Result<Self, Vec<String>> {
        let spec: PacketSpec =
            serde_json::from_value(value.clone()).map_err(|e| vec![format!("packet: {e}")])?;
        Self::check(spec, codec)
    }

    pub fn check(spec: PacketSpec, codec: Codec) -> Result<Self, Vec<String>> {
        let mut errors = Vec::new();
        let framing = check_framing(spec.framing.clone(), "packet.framing", &mut errors);
        let command_framing = match spec.command_framing {
            None => framing.clone(),
            Some(f) => check_framing(f, "packet.command_framing", &mut errors),
        };
        let lines = matches!(framing, Some(Framing::Lines { .. }));
        let types = if codec.lua_decode {
            TypeSet::Lua
        } else if lines {
            TypeSet::Text
        } else {
            TypeSet::Binary
        };

        let layout = match (spec.fields, spec.messages) {
            (Some(_), Some(_)) => {
                errors.push("packet: give fields or messages, not both".into());
                None
            }
            (None, None) => {
                if spec.pattern.is_some() {
                    errors.push("packet.pattern: only with fields (lines framing)".into());
                }
                if codec.lua_decode {
                    errors.push(
                        "packet: a decode script needs fields or messages: the fields it fills"
                            .into(),
                    );
                }
                Some(Layout::Raw)
            }
            (Some(fields), None) => {
                let message = MessageSpec {
                    name: String::new(),
                    pattern: spec.pattern,
                    fields,
                    description: None,
                };
                check_message(message, "packet", types, false, &mut errors).map(Layout::Single)
            }
            (None, Some(messages)) => {
                if spec.pattern.is_some() {
                    errors.push(
                        "packet.pattern: with messages, each message has its own pattern".into(),
                    );
                }
                check_messages(messages, types, &mut errors)
            }
        };

        let reply = match spec.reply {
            None => Some(Reply::None),
            Some(r) => check_reply(r, "packet.reply", layout.as_ref(), &mut errors),
        };
        let commands = match (spec.commands, &command_framing) {
            (None, _) => {
                if codec.lua_encode {
                    errors.push(
                        "packet: an encode script needs commands: the fields it reads".into(),
                    );
                }
                Some(Commands::Raw)
            }
            (Some(list), Some(cf)) => check_commands(
                list,
                cf,
                reply.as_ref().unwrap_or(&Reply::None),
                layout.as_ref(),
                codec.lua_encode,
                &mut errors,
            ),
            _ => None,
        };

        let init = match spec.init {
            None => Vec::new(),
            Some(hex) => parse_hex(&hex).unwrap_or_else(|e| {
                errors.push(format!("packet.init: {e}"));
                Vec::new()
            }),
        };
        let poll = match spec.poll {
            None => None,
            Some(p) => {
                if p.every_ms < 10 {
                    errors.push("packet.poll.every_ms: at least 10".into());
                }
                match parse_hex(&p.data) {
                    Ok(data) => Some((data, Duration::from_millis(p.every_ms))),
                    Err(e) => {
                        errors.push(format!("packet.poll.data: {e}"));
                        None
                    }
                }
            }
        };
        if spec.min_gap_ms > 60_000 {
            errors.push("packet.min_gap_ms: at most 60000".into());
        }
        match (framing, command_framing, layout, commands, reply) {
            (Some(framing), Some(command_framing), Some(layout), Some(commands), Some(reply))
                if errors.is_empty() =>
            {
                Ok(Self {
                    framing,
                    command_framing,
                    layout,
                    commands,
                    reply,
                    echo: spec.echo,
                    min_gap: Duration::from_millis(spec.min_gap_ms),
                    init,
                    poll,
                    codec,
                })
            }
            _ => Err(errors),
        }
    }

    /// The text framing (lines): events carry `text` instead of `data` when raw.
    pub fn is_text(&self) -> bool {
        matches!(self.framing, Framing::Lines { .. })
    }

    /// Whether raw commands are text by default (lines command framing).
    pub fn commands_are_text(&self) -> bool {
        matches!(self.command_framing, Framing::Lines { .. })
    }

    pub fn command(&self, name: &str) -> Option<&Command> {
        match &self.commands {
            Commands::Raw => None,
            Commands::Types(list) => list.iter().find(|c| c.name == name),
        }
    }

    /// The message types (one, unnamed, for single-message schemas).
    pub fn messages(&self) -> &[Message] {
        match &self.layout {
            Layout::Raw => &[],
            Layout::Single(m) => std::slice::from_ref(m),
            Layout::Messages(list) => list,
        }
    }
}

fn check_max(max: usize, path: &str, errors: &mut Vec<String>) {
    if !(1..=MAX_SIZE_LIMIT).contains(&max) {
        errors.push(format!("{path}.max_size: 1 to {MAX_SIZE_LIMIT}"));
    }
}

fn check_timeout(ms: u64, path: &str, errors: &mut Vec<String>) {
    if !(1..=60_000).contains(&ms) {
        errors.push(format!("{path}.frame_timeout_ms: 1 to 60000"));
    }
}

fn hex_or_empty(hex: Option<&String>, path: &str, errors: &mut Vec<String>) -> Vec<u8> {
    match hex {
        None => Vec::new(),
        Some(hex) => parse_hex(hex).unwrap_or_else(|e| {
            errors.push(format!("{path}: {e}"));
            Vec::new()
        }),
    }
}

fn checksum_of(spec: Option<ChecksumSpec>) -> Option<Checksum> {
    spec.map(|c| Checksum {
        algorithm: c.algorithm,
        include_sync: c.include_sync,
        endian: c.endian.unwrap_or(c.algorithm.default_endian()),
    })
}

fn check_framing(spec: FramingSpec, path: &str, errors: &mut Vec<String>) -> Option<Framing> {
    let before = errors.len();
    let framing = match spec {
        FramingSpec::Idle(s) => {
            if !(1..=10_000).contains(&s.gap_ms) {
                errors.push(format!("{path}.gap_ms: 1 to 10000"));
            }
            check_max(s.max_size, path, errors);
            Framing::Idle {
                gap: Duration::from_millis(s.gap_ms),
                max_size: s.max_size,
            }
        }
        FramingSpec::Lines(s) => {
            if s.delimiter.is_empty() {
                errors.push(format!("{path}.delimiter: can't be empty"));
            }
            check_max(s.max_size, path, errors);
            Framing::Lines {
                delimiter: s.delimiter.into_bytes(),
                strip_cr: s.strip_cr,
                skip_empty: s.skip_empty,
                max_size: s.max_size,
            }
        }
        FramingSpec::Binary(s) => check_binary(s, path, errors)?,
        FramingSpec::Delimited(s) => {
            check_max(s.max_size, path, errors);
            check_timeout(s.frame_timeout_ms, path, errors);
            let start = hex_or_empty(s.start.as_ref(), &format!("{path}.start"), errors);
            let end = hex_or_empty(Some(&s.end), &format!("{path}.end"), errors);
            let checksum = checksum_of(s.checksum);
            if checksum.is_some_and(|c| !c.include_sync) && start.is_empty() {
                errors.push(format!(
                    "{path}.checksum.include_sync: there are no start bytes"
                ));
            }
            Framing::Delimited(Delimited {
                start,
                end,
                checksum,
                max_size: s.max_size,
                frame_timeout: Duration::from_millis(s.frame_timeout_ms),
            })
        }
    };
    (errors.len() == before).then_some(framing)
}

fn check_binary(s: BinarySpec, path: &str, errors: &mut Vec<String>) -> Option<Framing> {
    check_max(s.max_size, path, errors);
    check_timeout(s.frame_timeout_ms, path, errors);
    let sync = hex_or_empty(s.sync.as_ref(), &format!("{path}.sync"), errors);
    let end = hex_or_empty(s.end.as_ref(), &format!("{path}.end"), errors);
    let checksum = checksum_of(s.checksum);
    let overhead = sync.len() + checksum.map_or(0, |c| c.algorithm.size()) + end.len();
    let size = match (s.size, s.length) {
        (Some(_), Some(_)) => {
            errors.push(format!("{path}: give size or length, not both"));
            return None;
        }
        (None, None) => {
            errors.push(format!(
                "{path}: binary messages need a size (fixed) or a length field"
            ));
            return None;
        }
        (Some(size), None) => {
            if size <= overhead || size > s.max_size {
                errors.push(format!(
                    "{path}.size: more than the sync bytes, checksum and end bytes ({overhead}), at most max_size ({})",
                    s.max_size
                ));
            }
            MessageSize::Fixed(size)
        }
        (None, Some(length)) => match int_type(&length.field_type) {
            Some(int) if !int.signed && int.bytes <= 4 => MessageSize::Length {
                offset: sync.len() + length.at,
                int,
                counts: length.counts,
                extra: length.extra,
            },
            _ => {
                errors.push(format!(
                    "{path}.length.type: {:?} isn't an unsigned integer of 1, 2 or 4 bytes (u1, u2le, u2be, u4le, u4be)",
                    length.field_type
                ));
                return None;
            }
        },
    };
    if checksum.is_some_and(|c| !c.include_sync) && sync.is_empty() {
        errors.push(format!(
            "{path}.checksum.include_sync: there are no sync bytes"
        ));
    }
    Some(Framing::Binary(Binary {
        sync,
        size,
        checksum,
        end,
        max_size: s.max_size,
        frame_timeout: Duration::from_millis(s.frame_timeout_ms),
    }))
}

fn check_messages(
    messages: Vec<MessageSpec>,
    types: TypeSet,
    errors: &mut Vec<String>,
) -> Option<Layout> {
    if messages.is_empty() {
        errors.push("packet.messages: at least one".into());
        return None;
    }
    let mut names = BTreeSet::new();
    let mut checked = Vec::new();
    let mut catch_all: Option<String> = None;
    for (i, message) in messages.into_iter().enumerate() {
        let path = format!("packet.messages[{i}]");
        if let Some(earlier) = &catch_all {
            errors.push(format!(
                "{path}: never reached, since {earlier:?} before it matches every message (it has no constant)"
            ));
        }
        if !valid_name(&message.name) || RESERVED.contains(&message.name.as_str()) {
            errors.push(format!(
                "{path}.name: {:?} must be a name (letters, digits, _) and not one of {RESERVED:?}",
                message.name
            ));
        } else if !names.insert(message.name.clone()) {
            errors.push(format!("{path}.name: {:?} twice", message.name));
        }
        if let Some(m) = check_message(message, &path, types, true, errors) {
            if types == TypeSet::Binary
                && !m.fields.iter().any(Field::selects)
                && catch_all.is_none()
            {
                catch_all = Some(m.name.clone());
            }
            checked.push(m);
        }
    }
    Some(Layout::Messages(checked))
}

fn check_message(
    spec: MessageSpec,
    path: &str,
    types: TypeSet,
    named: bool,
    errors: &mut Vec<String>,
) -> Option<Message> {
    let before = errors.len();
    let pattern = match (&spec.pattern, types) {
        (Some(p), TypeSet::Text) => match Regex::new(p) {
            Ok(re) => Some(re),
            Err(e) => {
                errors.push(format!("{path}.pattern: {e}"));
                None
            }
        },
        (None, TypeSet::Text) => {
            errors.push(format!(
                "{path}.pattern: text lines are decoded by a pattern with named groups"
            ));
            None
        }
        (Some(_), TypeSet::Lua) => {
            errors.push(format!(
                "{path}.pattern: the decode script picks the message type"
            ));
            None
        }
        (Some(_), TypeSet::Binary) => {
            errors.push(format!("{path}.pattern: only with lines framing"));
            None
        }
        (None, _) => None,
    };
    let reserved: &[&str] = if named { &[] } else { &RESERVED };
    let fields = check_fields(
        spec.fields,
        path,
        types,
        false,
        reserved,
        pattern.as_ref(),
        errors,
    );
    (errors.len() == before).then(|| Message {
        name: spec.name,
        pattern,
        fields: fields.unwrap_or_default(),
        description: spec.description,
    })
}

fn check_fields(
    specs: Vec<FieldSpec>,
    path: &str,
    types: TypeSet,
    command: bool,
    reserved: &[&str],
    pattern: Option<&Regex>,
    errors: &mut Vec<String>,
) -> Option<Vec<Field>> {
    let before = errors.len();
    let mut fields: Vec<Field> = Vec::new();
    let mut names = BTreeSet::new();
    let count = specs.len();
    for (i, f) in specs.into_iter().enumerate() {
        let fpath = format!("{path}.fields[{i}]");
        if !valid_name(&f.name) {
            errors.push(format!(
                "{fpath}.name: {:?} must be a name (letters, digits, _)",
                f.name
            ));
        } else if reserved.contains(&f.name.as_str()) {
            errors.push(format!(
                "{fpath}.name: {:?} is the plugin's own (one of {reserved:?})",
                f.name
            ));
        } else if !names.insert(f.name.clone()) {
            errors.push(format!("{fpath}.name: {:?} twice", f.name));
        }
        let ctx = FieldContext {
            path: &fpath,
            types,
            command,
            last: i + 1 == count,
        };
        if let Some(field) = check_field(f, &ctx, &fields, errors) {
            if let Some(re) = pattern
                && !re.capture_names().flatten().any(|n| n == field.group)
            {
                errors.push(format!(
                    "{fpath}: the pattern has no group named {:?}",
                    field.group
                ));
            }
            fields.push(field);
        }
    }
    (errors.len() == before).then_some(fields)
}

struct FieldContext<'a> {
    path: &'a str,
    types: TypeSet,
    /// A command's field (written) rather than a message's (read).
    command: bool,
    last: bool,
}

fn check_field(
    f: FieldSpec,
    ctx: &FieldContext,
    earlier: &[Field],
    errors: &mut Vec<String>,
) -> Option<Field> {
    let path = ctx.path;
    let before = errors.len();
    let Some(wire_type) = wire_type_of(&f.field_type, ctx.types) else {
        errors.push(match ctx.types {
            TypeSet::Text => format!(
                "{path}.type: {:?}: a line's or text command's fields are str, int, uint, float or bool",
                f.field_type
            ),
            TypeSet::Lua => format!(
                "{path}.type: {:?}: a script's fields are str, int, uint, float, bool or bytes",
                f.field_type
            ),
            TypeSet::Binary => format!(
                "{path}.type: {:?}: u1, s1, u2le … s8be, f4le … f8be, bytes, str or skip",
                f.field_type
            ),
        });
        return None;
    };
    let lua = ctx.types == TypeSet::Lua;
    let binary = ctx.types == TypeSet::Binary;
    let only = |cond: bool, what: &str, allowed: &str, errors: &mut Vec<String>| {
        if cond {
            errors.push(format!("{path}.{what}: only for {allowed}"));
        }
    };
    only(!binary && f.at.is_some(), "at", "binary fields", errors);
    only(
        (ctx.types != TypeSet::Text || ctx.command) && f.group.is_some(),
        "group",
        "a line's fields (the pattern's group)",
        errors,
    );
    only(
        !matches!(wire_type, WireType::Int(_)) && (f.mask.is_some() || f.shift.is_some()),
        "mask",
        "binary integers",
        errors,
    );
    only(
        !matches!(wire_type, WireType::Int(_)) && f.septets.is_some(),
        "septets",
        "binary integers",
        errors,
    );
    only(
        (lua || !wire_type.is_number()) && (f.scale.is_some() || f.add.is_some()),
        "scale",
        "numbers the schema reads or writes",
        errors,
    );
    only(
        (lua || !wire_type.is_integer()) && f.names.is_some(),
        "enum",
        "integers the schema reads or writes",
        errors,
    );
    only(
        !matches!(wire_type, WireType::Str | WireType::TextStr) && f.trim.is_some(),
        "trim",
        "strings",
        errors,
    );
    only(
        !ctx.command && (f.default.is_some() || f.auto.is_some()),
        "default",
        "commands' fields",
        errors,
    );
    only(
        ctx.command && f.emit.is_some(),
        "emit",
        "messages' fields (a command's fields are in the event unless const or auto)",
        errors,
    );
    only(
        lua && f.constant.is_some(),
        "const",
        "fields the schema reads or writes",
        errors,
    );
    if f.names.is_some() && (f.scale.is_some() || f.add.is_some()) {
        errors.push(format!("{path}.enum: not with scale or add"));
    }
    if wire_type == WireType::Skip && (f.constant.is_some() || f.emit == Some(true)) {
        errors.push(format!("{path}: skipped bytes have no value"));
    }
    if f.scale.is_some_and(|s| !s.is_finite() || s == 0.0) {
        errors.push(format!("{path}.scale: a finite number other than 0"));
    }
    if f.add.is_some_and(|a| !a.is_finite()) {
        errors.push(format!("{path}.add: a finite number"));
    }
    let septets = f.septets.unwrap_or(false);
    if let WireType::Int(int) = wire_type {
        let bits = int.bytes * if septets { 7 } else { 8 };
        if f.shift.is_some_and(|s| s as usize >= bits) {
            errors.push(format!("{path}.shift: below the type's {bits} bits"));
        }
    }
    let auto_length = match f.auto.as_deref() {
        None => false,
        Some("length") if matches!(wire_type, WireType::Int(_)) && !lua => true,
        Some(other) => {
            errors.push(format!(
                "{path}.auto: {other:?}: \"length\" (a binary integer), the framing's length"
            ));
            false
        }
    };
    if auto_length && (f.constant.is_some() || f.default.is_some()) {
        errors.push(format!("{path}.auto: not with const or default"));
    }

    let size = match (&f.size, wire_type) {
        _ if lua => {
            if f.size.is_some() {
                errors.push(format!(
                    "{path}.size: only for fields the schema reads or writes"
                ));
            }
            Size::Natural
        }
        (None, WireType::Bytes | WireType::Str | WireType::Skip) => {
            errors.push(format!(
                "{path}.size: {} needs a size: bytes, \"rest\", or an earlier field's name",
                f.field_type
            ));
            Size::Natural
        }
        (None, _) => Size::Natural,
        (Some(_), k) if !matches!(k, WireType::Bytes | WireType::Str | WireType::Skip) => {
            errors.push(format!("{path}.size: only for bytes, str and skip"));
            Size::Natural
        }
        (Some(SizeSpec::Bytes(0)), _) => {
            errors.push(format!("{path}.size: at least 1"));
            Size::Natural
        }
        (Some(SizeSpec::Bytes(n)), _) => Size::Fixed(*n),
        (Some(SizeSpec::Named(rest)), _) if rest == "rest" => {
            if ctx.command && wire_type == WireType::Skip {
                errors.push(format!("{path}.size: skipped bytes written need a number"));
            } else if !ctx.last && f.at.is_none() {
                errors.push(format!(
                    "{path}.size: \"rest\" reads to the end: only the last field, or with at"
                ));
            }
            Size::Rest
        }
        (Some(SizeSpec::Named(name)), _) => {
            match earlier
                .iter()
                .position(|e| &e.name == name && matches!(e.wire_type, WireType::Int(_)))
            {
                Some(i) => Size::From(i),
                None => {
                    errors.push(format!(
                        "{path}.size: {name:?} isn't \"rest\" or an earlier integer field"
                    ));
                    Size::Natural
                }
            }
        }
    };

    let mut value_of = |v: &Option<Value>, what: &str| match v {
        None => None,
        Some(v) => match check_const(v, wire_type) {
            Ok(c) => Some(c),
            Err(e) => {
                errors.push(format!("{path}.{what}: {e}"));
                None
            }
        },
    };
    let constant = value_of(&f.constant, "const");
    let default = value_of(&f.default, "default");
    let names = match &f.names {
        None => None,
        Some(map) => {
            let mut out = BTreeMap::new();
            let mut seen = BTreeSet::new();
            for (k, v) in map {
                match k.trim().parse::<i128>() {
                    Ok(n) => {
                        if ctx.command && !seen.insert(v.clone()) {
                            errors.push(format!(
                                "{path}.enum: the name {v:?} twice (a command needs one value per name)"
                            ));
                        }
                        out.insert(n, v.clone());
                    }
                    Err(_) => errors.push(format!("{path}.enum: the key {k:?} isn't an integer")),
                }
            }
            Some(out)
        }
    };
    (errors.len() == before).then(|| Field {
        group: f.group.clone().unwrap_or_else(|| f.name.clone()),
        name: f.name,
        wire_type,
        at: f.at,
        size,
        mask: f.mask,
        shift: f.shift.unwrap_or(0),
        septets,
        scale: f.scale,
        add: f.add,
        constant,
        default,
        auto_length,
        names,
        emit: f.emit.unwrap_or(wire_type != WireType::Skip),
        trim: f.trim.unwrap_or(true),
        description: f.description,
    })
}

fn check_const(v: &Value, wire_type: WireType) -> Result<Const, String> {
    match wire_type {
        WireType::Int(_) | WireType::TextInt | WireType::TextUint => v
            .as_i64()
            .map(i128::from)
            .or_else(|| v.as_u64().map(i128::from))
            .map(Const::Int)
            .ok_or_else(|| "an integer".into()),
        WireType::Float { .. } | WireType::TextFloat => v
            .as_f64()
            .map(Const::Float)
            .ok_or_else(|| "a number".into()),
        WireType::Bytes => v
            .as_str()
            .ok_or_else(|| "hex bytes".to_string())
            .and_then(parse_hex)
            .map(Const::Bytes),
        WireType::Str | WireType::TextStr => v
            .as_str()
            .map(|s| Const::Str(s.into()))
            .ok_or_else(|| "a string".into()),
        WireType::TextBool => v
            .as_bool()
            .map(Const::Bool)
            .ok_or_else(|| "true or false".into()),
        WireType::Skip => Err("skipped bytes have no value".into()),
    }
}

fn check_reply(
    setting: ReplySetting,
    path: &str,
    layout: Option<&Layout>,
    errors: &mut Vec<String>,
) -> Option<Reply> {
    let spec = match setting {
        ReplySetting::Word(w) if w == "none" => return Some(Reply::None),
        ReplySetting::Word(w) => {
            errors.push(format!("{path}: {w:?}: \"none\", or a reply rule"));
            return None;
        }
        ReplySetting::Rule(spec) => spec,
    };
    let before = errors.len();
    if !(1..=600_000).contains(&spec.timeout_ms) {
        errors.push(format!("{path}.timeout_ms: 1 to 600000"));
    }
    if spec.retries > 10 {
        errors.push(format!("{path}.retries: at most 10"));
    }
    let types: Option<Vec<&str>> = match layout {
        Some(Layout::Messages(list)) => Some(list.iter().map(|m| m.name.as_str()).collect()),
        _ => None,
    };
    let lists = [
        ("expect", spec.expect.as_deref().unwrap_or(&[])),
        ("interim", &spec.interim[..]),
        ("error", &spec.error[..]),
    ];
    let mut seen = BTreeSet::new();
    for (key, names) in lists {
        for name in names {
            match &types {
                None => errors.push(format!(
                    "{path}.{key}: names message types: the packet schema has none (any message is the reply)"
                )),
                Some(types) if !types.contains(&name.as_str()) => {
                    errors.push(format!("{path}.{key}: no message type {name:?}"))
                }
                Some(_) => {
                    if !seen.insert(name.clone()) {
                        errors.push(format!("{path}.{key}: {name:?} is in two lists"));
                    }
                }
            }
        }
    }
    if spec.expect.as_ref().is_some_and(Vec::is_empty) {
        errors.push(format!(
            "{path}.expect: at least one type (leave it out for any message)"
        ));
    }
    if !spec.matching.is_empty() && matches!(layout, Some(Layout::Raw) | None) {
        errors.push(format!(
            "{path}.match: needs decoded messages (fields or messages)"
        ));
    }
    (errors.len() == before).then(|| {
        Reply::Wait(ReplyRule {
            expect: spec.expect,
            interim: spec.interim,
            error: spec.error,
            matching: spec.matching,
            timeout: Duration::from_millis(spec.timeout_ms),
            retries: spec.retries,
        })
    })
}

fn check_commands(
    specs: Vec<CommandSpec>,
    framing: &Framing,
    default_reply: &Reply,
    layout: Option<&Layout>,
    lua: bool,
    errors: &mut Vec<String>,
) -> Option<Commands> {
    if specs.is_empty() {
        errors.push("packet.commands: at least one (or leave it out for raw commands)".into());
        return None;
    }
    let before = errors.len();
    let mut names = BTreeSet::new();
    let mut out = Vec::new();
    for (i, spec) in specs.into_iter().enumerate() {
        let path = format!("packet.commands[{i}]");
        if !valid_name(&spec.name) || COMMAND_RESERVED.contains(&spec.name.as_str()) {
            errors.push(format!(
                "{path}.name: {:?} must be a name (letters, digits, _) and not one of {COMMAND_RESERVED:?}",
                spec.name
            ));
        } else if !names.insert(spec.name.clone()) {
            errors.push(format!("{path}.name: {:?} twice", spec.name));
        }
        let text = spec.format.is_some();
        if lua && text {
            errors.push(format!(
                "{path}.format: the encode script writes the command"
            ));
        }
        let types = if lua {
            TypeSet::Lua
        } else if text {
            TypeSet::Text
        } else {
            TypeSet::Binary
        };
        let Some(fields) = check_fields(spec.fields, &path, types, true, &[], None, errors) else {
            continue;
        };
        let format = match &spec.format {
            None => None,
            Some(f) => match parse_format(f) {
                Ok(format) => {
                    check_format_fields(&format, &fields, &path, errors);
                    Some(format)
                }
                Err(e) => {
                    errors.push(format!("{path}.format: {e}"));
                    None
                }
            },
        };
        if !text && !lua {
            check_command_layout(&fields, framing, &path, errors);
        }
        let reply = match spec.reply {
            None => Some(default_reply.clone()),
            Some(r) => check_reply(r, &format!("{path}.reply"), layout, errors),
        };
        if let Some(Reply::Wait(rule)) = &reply {
            for name in &rule.matching {
                if !fields.iter().any(|f| &f.name == name) {
                    errors.push(format!(
                        "{path}.reply.match: the command has no field {name:?}"
                    ));
                }
            }
        }
        if let Some(reply) = reply {
            out.push(Command {
                name: spec.name,
                format,
                fields,
                reply,
                retry_on_restart: spec.retry_on_restart,
                description: spec.description,
            });
        }
    }
    (errors.len() == before).then_some(Commands::Types(out))
}

/// A binary command's fields against its framing: the length's place.
fn check_command_layout(fields: &[Field], framing: &Framing, path: &str, errors: &mut Vec<String>) {
    let length = match framing {
        Framing::Binary(Binary {
            sync,
            size: MessageSize::Length { offset, int, .. },
            ..
        }) => Some((offset - sync.len(), int.bytes)),
        _ => None,
    };
    let autos: Vec<&Field> = fields.iter().filter(|f| f.auto_length).collect();
    match (length, autos.as_slice()) {
        (None, []) => {}
        (None, _) => errors.push(format!(
            "{path}: auto length needs a framing with a length field"
        )),
        (Some(_), []) => errors.push(format!(
            "{path}.fields: the framing has a length field: give the field at its place auto: \"length\""
        )),
        (Some((at, bytes)), [f]) => {
            let place = field_offset(fields, &f.name);
            if place != Some(at) || !matches!(f.wire_type, WireType::Int(t) if t.bytes == bytes) {
                errors.push(format!(
                    "{path}.fields: {:?} (auto length) must be a {bytes}-byte integer at the length's place ({at} in the body)",
                    f.name
                ));
            }
        }
        (Some(_), _) => errors.push(format!("{path}.fields: one auto length")),
    }
}

/// Where a field starts in the body, when that's known without values.
fn field_offset(fields: &[Field], name: &str) -> Option<usize> {
    let mut pos = 0usize;
    for f in fields {
        let start = f.at.unwrap_or(pos);
        if f.name == name {
            return Some(start);
        }
        let size = match (f.wire_type, &f.size) {
            (WireType::Int(t), _) => t.bytes,
            (WireType::Float { bytes, .. }, _) => bytes,
            (_, Size::Fixed(n)) => *n,
            _ => return None,
        };
        pos = start + size;
    }
    None
}

fn parse_format(text: &str) -> Result<Format, String> {
    let mut pieces = Vec::new();
    let mut literal = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                literal.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                literal.push('}');
            }
            '}' => return Err("a lone } (write }} for the character)".into()),
            '{' => {
                let mut inner = String::new();
                loop {
                    match chars.next() {
                        Some('}') => break,
                        Some(c) => inner.push(c),
                        None => return Err("a { without its }".into()),
                    }
                }
                if !literal.is_empty() {
                    pieces.push(Piece::Text(std::mem::take(&mut literal)));
                }
                let (field, spec) = match inner.split_once(':') {
                    None => (inner.as_str(), ""),
                    Some((f, s)) => (f, s),
                };
                let field = field.trim();
                if !valid_name(field) {
                    return Err(format!("{{{inner}}}: a field's name, then :spec if any"));
                }
                pieces.push(Piece::Value {
                    field: field.to_string(),
                    spec: parse_spec(spec).map_err(|e| format!("{{{inner}}}: {e}"))?,
                });
            }
            c => literal.push(c),
        }
    }
    if !literal.is_empty() {
        pieces.push(Piece::Text(literal));
    }
    Ok(Format(pieces))
}

fn parse_spec(text: &str) -> Result<Spec, String> {
    let mut spec = Spec::default();
    let mut rest = text;
    if let Some(r) = rest.strip_prefix('<') {
        spec.left = Some(true);
        rest = r;
    } else if let Some(r) = rest.strip_prefix('>') {
        spec.left = Some(false);
        rest = r;
    }
    if let Some(r) = rest.strip_prefix('0') {
        spec.zero = true;
        rest = r;
    }
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if digits > 0 {
        spec.width = rest[..digits].parse().map_err(|_| "a bad width")?;
        if spec.width > 256 {
            return Err("a width up to 256".into());
        }
    }
    rest = &rest[digits..];
    if let Some(r) = rest.strip_prefix('.') {
        let digits = r.find(|c: char| !c.is_ascii_digit()).unwrap_or(r.len());
        if digits == 0 {
            return Err("digits after the .".into());
        }
        spec.precision = Some(r[..digits].parse().map_err(|_| "a bad precision")?);
        rest = &r[digits..];
    }
    let mut chars = rest.chars();
    match (chars.next(), chars.next()) {
        (None, _) => {}
        (Some(c), None) if "dxXobfesc".contains(c) => spec.conversion = Some(c),
        _ => {
            return Err(format!(
                "{text:?} isn't [<>][0][width][.precision][dxXobfesc]"
            ));
        }
    }
    Ok(spec)
}

fn check_format_fields(format: &Format, fields: &[Field], path: &str, errors: &mut Vec<String>) {
    let mut used = BTreeSet::new();
    for piece in &format.0 {
        let Piece::Value { field, spec } = piece else {
            continue;
        };
        used.insert(field.as_str());
        let Some(f) = fields.iter().find(|f| &f.name == field) else {
            errors.push(format!("{path}.format: no field {field:?}"));
            continue;
        };
        let ok = match spec.conversion {
            None => true,
            Some('d' | 'x' | 'X' | 'o' | 'b' | 'c') => {
                f.wire_type.is_integer() || f.wire_type == WireType::TextBool
            }
            Some('f' | 'e') => matches!(
                f.wire_type,
                WireType::TextFloat | WireType::TextInt | WireType::TextUint
            ),
            Some(_) => true,
        };
        if !ok {
            errors.push(format!(
                "{path}.format: {{{field}:…}} doesn't fit a {} field",
                type_name(f.wire_type)
            ));
        }
    }
    for f in fields {
        if !used.contains(f.name.as_str()) {
            errors.push(format!("{path}.fields: {:?} isn't in the format", f.name));
        }
    }
}

fn type_name(wire_type: WireType) -> &'static str {
    match wire_type {
        WireType::TextStr => "str",
        WireType::TextInt => "int",
        WireType::TextUint => "uint",
        WireType::TextFloat => "float",
        WireType::TextBool => "bool",
        _ => "binary",
    }
}

#[cfg(test)]
pub(crate) mod tests;

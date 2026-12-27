//! The events' fields, by mode, and the codec around the data: the out
//! schema the configurator writes and the plugin checks at its start.

use crate::settings::{Mode, Settings};
use flwrs_codec::settings::Form as CodecForm;
use flwrs_plugin::schema::payload::{
    FieldDefinition, SchemaDefinition, field_type::Enum as FieldType,
};
use flwrs_plugin_kit::nats::codec::{self, Place};
use flwrs_plugin_kit::nats::values::{field, headers_field, map_of};
use std::path::Path;

/// The field holding the message's data.
pub const DATA: &str = "data";

/// Every field but the data, by mode.
pub fn metadata_fields(mode: &Mode) -> Vec<FieldDefinition> {
    use FieldType::*;
    let f = field;
    match mode {
        Mode::Core { .. } => vec![
            f("subject", String),
            f("reply", String),
            headers_field("headers"),
            f("receive_time", Datetime),
        ],
        Mode::JetStream(_) => vec![
            f("subject", String),
            headers_field("headers"),
            f("stream", String),
            f("consumer", String),
            f("stream_sequence", U64),
            f("consumer_sequence", U64),
            f("delivered", I64),
            f("pending", U64),
            f("timestamp", Datetime),
            f("receive_time", Datetime),
        ],
        Mode::Kv { .. } => vec![
            f("bucket", String),
            f("key", String),
            f("revision", U64),
            f("operation", String),
            f("timestamp", Datetime),
            f("receive_time", Datetime),
        ],
        Mode::Object { .. } => vec![
            f("bucket", String),
            f("name", String),
            f("description", String),
            f("size", U64),
            f("chunks", U64),
            f("digest", String),
            f("modified", Datetime),
            f("deleted", Bool),
            map_of("metadata", f("", String)),
            headers_field("headers"),
            f("revision", U64),
            f("timestamp", Datetime),
            f("receive_time", Datetime),
        ],
    }
}

/// The fields before the codec: the metadata and the data as it arrives.
pub fn message_fields(settings: &Settings) -> Vec<FieldDefinition> {
    let mut fields = metadata_fields(&settings.mode);
    if settings.mode.has_data() {
        let t = match settings.as_text {
            true => FieldType::String,
            false => FieldType::Bytes,
        };
        fields.push(field(DATA, t));
    }
    fields
}

/// The codec's settings, checked (uploads in `dir`), if the node has one.
pub fn codec_settings(
    settings: &Settings,
    dir: &Path,
) -> Result<Option<flwrs_codec::settings::Settings>, Vec<String>> {
    let Some(c) = &settings.codec else {
        return Ok(None);
    };
    let keep = metadata_fields(&settings.mode);
    let json = codec::form(
        c,
        &settings.uploads,
        Place {
            mode: "decode",
            field: DATA,
            keep: &keep,
            schemas: None,
        },
    )?;
    let checked = CodecForm::parse(&json)?.check_in(dir);
    checked
        .map(Some)
        .map_err(|e| e.into_iter().map(|p| format!("codec: {p}")).collect())
}

/// The node's out schema for its settings (uploads in `dir`), and warnings.
pub fn out_schema(
    settings: &Settings,
    dir: &Path,
) -> Result<(SchemaDefinition, Vec<String>), Vec<String>> {
    let mut warnings = vec![];
    match codec_settings(settings, dir)? {
        None => Ok((
            SchemaDefinition {
                fields: message_fields(settings),
            },
            warnings,
        )),
        Some(c) => {
            let (_, out) =
                flwrs_codec::configure::schemas(&c, dir, &mut warnings).map_err(|e| {
                    e.into_iter()
                        .map(|p| format!("codec: {p}"))
                        .collect::<Vec<_>>()
                })?;
            Ok((out, warnings))
        }
    }
}

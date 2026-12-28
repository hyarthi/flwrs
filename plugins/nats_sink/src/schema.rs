//! The events' fields, by mode, and the codec around the data: the in schema
//! the configurator writes and the plugin checks at its start.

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

/// Every field but the data, by mode (each optional).
pub fn metadata_fields(mode: Mode) -> Vec<FieldDefinition> {
    use FieldType::*;
    let f = field;
    match mode {
        Mode::Publish | Mode::Request => vec![f("subject", String), headers_field("headers")],
        Mode::Jetstream => vec![
            f("subject", String),
            headers_field("headers"),
            f("msg_id", String),
            f("expected_last_sequence", U64),
        ],
        Mode::Kv => vec![f("key", String), f("operation", String), f("revision", U64)],
        Mode::Object => vec![
            f("name", String),
            f("description", String),
            map_of("metadata", f("", String)),
            headers_field("headers"),
        ],
        Mode::Reply => vec![f("reply", String), headers_field("headers")],
    }
}

/// The fields after the codec (or without one): the metadata and the data
/// as it's sent.
pub fn message_fields(settings: &Settings) -> Vec<FieldDefinition> {
    let mut fields = metadata_fields(settings.mode);
    let t = match settings.as_text {
        true => FieldType::String,
        false => settings.binary_as.field_type(),
    };
    fields.push(field(DATA, t));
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
    let keep = metadata_fields(settings.mode);
    let json = codec::form(
        c,
        &settings.uploads,
        Place {
            mode: "encode",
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

/// The node's in schema for its settings (uploads in `dir`), the codec's
/// output (what's sent; `None` without a codec), and warnings.
#[allow(clippy::type_complexity)]
pub fn schemas(
    settings: &Settings,
    dir: &Path,
) -> Result<(SchemaDefinition, Option<SchemaDefinition>, Vec<String>), Vec<String>> {
    let mut warnings = vec![];
    match codec_settings(settings, dir)? {
        None => Ok((
            SchemaDefinition {
                fields: message_fields(settings),
            },
            None,
            warnings,
        )),
        Some(c) => {
            let (input, out) =
                flwrs_codec::configure::schemas(&c, dir, &mut warnings).map_err(|e| {
                    e.into_iter()
                        .map(|p| format!("codec: {p}"))
                        .collect::<Vec<_>>()
                })?;
            Ok((input, Some(out), warnings))
        }
    }
}

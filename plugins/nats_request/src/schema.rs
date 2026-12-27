//! The events' fields both ways, and the codecs around the data: the in and
//! out schemas the configurator writes and the plugin checks at its start.

use crate::settings::{OnError, Settings};
use flwrs_codec::settings::{Form as CodecForm, Settings as CodecSettings};
use flwrs_plugin::schema::payload::{
    FieldDefinition, SchemaDefinition, field_type::Enum as FieldType,
};
use flwrs_plugin_kit::nats::codec::{self, Place};
use flwrs_plugin_kit::nats::values::{field, headers_field};
use std::path::Path;

/// The field holding the data, both ways.
pub const DATA: &str = "data";

fn data_type(settings: &Settings) -> FieldType {
    match settings.as_text {
        true => FieldType::String,
        false => FieldType::Bytes,
    }
}

/// The request's fields but its data: the kept ones, `subject`, `headers`.
pub fn request_metadata(settings: &Settings) -> Vec<FieldDefinition> {
    let mut fields = settings.keep.clone();
    fields.push(field("subject", FieldType::String));
    fields.push(headers_field("headers"));
    fields
}

/// The reply's fields but its data: the kept ones, `subject`, the reply's
/// `headers`, `receive_time`.
pub fn reply_metadata(settings: &Settings) -> Vec<FieldDefinition> {
    let mut fields = request_metadata(settings);
    fields.push(field("receive_time", FieldType::Datetime));
    fields
}

/// A message's fields: the metadata and the data as it's sent or received.
pub fn with_data(mut fields: Vec<FieldDefinition>, settings: &Settings) -> SchemaDefinition {
    fields.push(field(DATA, data_type(settings)));
    SchemaDefinition { fields }
}

fn codec_settings(
    settings: &Settings,
    codec: Option<&serde_json::Value>,
    mode: &str,
    keep: &[FieldDefinition],
    dir: &Path,
) -> Result<Option<CodecSettings>, Vec<String>> {
    let Some(c) = codec else { return Ok(None) };
    let what = match mode {
        "encode" => "request_codec",
        _ => "codec",
    };
    let json = codec::form(
        c,
        &settings.uploads,
        Place {
            mode,
            field: DATA,
            keep,
            schemas: None,
        },
    )
    .map_err(|e| {
        e.into_iter()
            .map(|p| p.replacen("codec", what, 1))
            .collect::<Vec<_>>()
    })?;
    CodecForm::parse(&json)
        .and_then(|f| f.check_in(dir))
        .map(Some)
        .map_err(|e| e.into_iter().map(|p| format!("{what}: {p}")).collect())
}

/// The request codec's settings (encoding the event's data), if set.
pub fn request_codec(
    settings: &Settings,
    dir: &Path,
) -> Result<Option<CodecSettings>, Vec<String>> {
    codec_settings(
        settings,
        settings.request_codec.as_ref(),
        "encode",
        &request_metadata(settings),
        dir,
    )
}

/// The reply codec's settings (decoding the reply's data), if set.
pub fn reply_codec(settings: &Settings, dir: &Path) -> Result<Option<CodecSettings>, Vec<String>> {
    codec_settings(
        settings,
        settings.codec.as_ref(),
        "decode",
        &reply_metadata(settings),
        dir,
    )
}

/// The node's schemas for its settings (uploads in `dir`).
pub struct Schemas {
    /// The events in.
    pub input: SchemaDefinition,
    /// The request as sent (after the request codec).
    pub request: SchemaDefinition,
    /// The reply as received (before the reply codec).
    pub reply: SchemaDefinition,
    /// The reply after the reply codec (the out schema but the error field).
    pub decoded: SchemaDefinition,
    /// The events out.
    pub out: SchemaDefinition,
    pub warnings: Vec<String>,
}

pub fn schemas(settings: &Settings, dir: &Path) -> Result<Schemas, Vec<String>> {
    let mut warnings = vec![];
    let mut problems = vec![];
    let mut request = with_data(request_metadata(settings), settings);
    let reply = with_data(reply_metadata(settings), settings);
    let input = match request_codec(settings, dir) {
        Ok(None) => request.clone(),
        Ok(Some(c)) => match flwrs_codec::configure::schemas(&c, dir, &mut warnings) {
            Ok((input, encoded)) => {
                request = encoded;
                input
            }
            Err(e) => {
                problems.extend(e.into_iter().map(|p| format!("request_codec: {p}")));
                request.clone()
            }
        },
        Err(e) => {
            problems.extend(e);
            request.clone()
        }
    };
    let mut out = match reply_codec(settings, dir) {
        Ok(None) => reply.clone(),
        Ok(Some(c)) => match flwrs_codec::configure::schemas(&c, dir, &mut warnings) {
            Ok((_, out)) => out,
            Err(e) => {
                problems.extend(e.into_iter().map(|p| format!("codec: {p}")));
                reply.clone()
            }
        },
        Err(e) => {
            problems.extend(e);
            reply.clone()
        }
    };
    let decoded = out.clone();
    if settings.on_error == OnError::Emit {
        if out.fields.iter().any(|f| f.key == settings.error_field) {
            problems.push(format!(
                "error_field: the output already has a field {}",
                settings.error_field
            ));
        }
        out.fields
            .push(field(&settings.error_field, FieldType::String));
    }
    match problems.is_empty() {
        true => Ok(Schemas {
            input,
            request,
            reply,
            decoded,
            out,
            warnings,
        }),
        false => Err(problems),
    }
}

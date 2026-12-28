//! The out schema: what every event carries (the file, the run), plus the
//! read mode's fields.

use crate::settings::{OnError, Read, Settings};
use flwrs_plugin::schema::payload::{
    FieldDefinition, SchemaDefinition, field_type::Enum as FieldType,
};

pub fn field(key: &str, t: FieldType, description: &str) -> FieldDefinition {
    FieldDefinition {
        key: key.into(),
        r#type: t as i32,
        description: description.into(),
        ..Default::default()
    }
}

/// The node's out schema; `record`: the records' fields (read records).
pub fn out_schema(settings: &Settings, record: Option<Vec<FieldDefinition>>) -> SchemaDefinition {
    use FieldType as T;
    let mut fields = vec![
        field(
            "event_type",
            T::String,
            "file, line, record, error or run_end",
        ),
        field("path", T::String, "The file's path below the root"),
        field("name", T::String, "The file's name"),
        field("size", T::U64, "The file's size in bytes"),
        field(
            "modify_time",
            T::Datetime,
            "When the file was last modified",
        ),
        field("run_id", T::String, "The run that read it (a ULID)"),
        field("run_time", T::Datetime, "When the run started"),
        field("index", T::U64, "The file's place in the run (from 0)"),
        field("count", T::U64, "How many files the run reads"),
    ];
    match &settings.read {
        Read::Metadata => {}
        Read::Content {
            as_text, binary_as, ..
        } => fields.push(field(
            "content",
            if *as_text {
                T::String
            } else {
                binary_as.field_type()
            },
            "The file's content",
        )),
        Read::Lines { .. } => {
            fields.push(field("line", T::String, "One line, without its line break"));
            fields.push(field("line_number", T::U64, "The line's number (from 1)"));
        }
        Read::Records { .. } => {
            fields.push(FieldDefinition {
                object_fields: record.unwrap_or_default(),
                ..field("record", T::Object, "One record of the file")
            });
            fields.push(field(
                "record_index",
                T::U64,
                "The record's place in the file (from 0)",
            ));
        }
    }
    if settings.on_error == OnError::Emit {
        fields.push(field(
            "error",
            T::String,
            "Why a file or record couldn't be read",
        ));
    }
    SchemaDefinition { fields }
}
